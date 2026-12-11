//! Fetching every page of a paginated endpoint, up to [`MAX_WORKERS`] pages at a time.

use crate::wire::Page;
use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;
use std::thread::Scope;

/// Upper bound on concurrent page requests (and threads) for one collection.
pub(crate) const MAX_WORKERS: usize = 4;

/// A `meta.total` above this is not trusted for planning (Apple caps a library at about 100,000
/// songs); such a collection is read by following `next` links instead.
pub(crate) const MAX_PLANNED_TOTAL: usize = 200_000;

/// A page to fetch: (offset, requested speculatively before page 0 was known).
type Job = (usize, bool);
/// A page result as it arrives from a worker: (offset, speculative, page).
type Arrival<T> = (usize, bool, Result<Page<T>>);

/// Collects all items, in server order.
///
/// Page 0 is read on the calling thread. When it reports `meta.total` and links a next page,
/// the remaining offsets are known up front and fetched by at most [`MAX_WORKERS`] threads;
/// pages are reassembled in order. A planned page that comes back empty, or short and without
/// a `next` link, ends the collection early (it shrank, or its total was wrong). Without a
/// total, or if the collection grew while it was being read, the `next` links are followed one
/// by one. Only an empty page (no resources at all) or a missing `next` link ends that walk:
/// a page whose every item was skipped in mapping (music videos) does not.
///
/// `guess` is a stride to speculate on: offsets `guess`, `2 * guess` and `3 * guess` are
/// requested while page 0 is still loading, which saves a round trip when the guess holds.
/// Pages the plan does not need are discarded.
///
/// `progress(read, total)` runs on the calling thread after every page; `read` counts resources
/// before mapping, so it ends at `total`. If the reported total turns out wrong, a last call
/// reports the real count as the total.
pub(crate) fn collect_pages<T: Send>(
    fetch: &(dyn Fn(usize) -> Result<Page<T>> + Sync),
    guess: Option<usize>,
    progress: &mut dyn FnMut(usize, Option<usize>),
) -> Result<Vec<T>> {
    let stop = AtomicBool::new(false);
    let (jobs, queue) = mpsc::channel::<Job>();
    let queue = Mutex::new(queue);
    let (results, arrivals) = mpsc::channel::<Arrival<T>>();
    std::thread::scope(|scope| {
        let pool = Pool { scope, fetch, stop: &stop, queue: &queue, jobs: Some(jobs), results: Some(results), workers: 0 };
        // Dropping the pool on any return lets every worker exit; the scope then joins them.
        collect(pool, &arrivals, guess, progress)
    })
}

fn collect<'scope, T: Send + 'scope>(
    mut pool: Pool<'scope, '_, T>,
    arrivals: &Receiver<Arrival<T>>,
    guess: Option<usize>,
    progress: &mut dyn FnMut(usize, Option<usize>),
) -> Result<Vec<T>> {
    let guess = guess.filter(|&g| g > 0);
    if let Some(g) = guess {
        for i in 1..MAX_WORKERS {
            pool.push(i * g, true);
        }
        pool.grow(MAX_WORKERS - 1);
    }

    let first = (pool.fetch)(0)?;
    let total = first.total;
    let mut read = first.raw;
    let mut reported = total;
    progress(read, total);
    let mut out = first.items;
    let mut next = first.next.filter(|&n| n > 0);

    match (total.filter(|&t| t <= MAX_PLANNED_TOTAL), next) {
        (Some(total), Some(stride)) if total > stride => {
            // Pages 1..=n start at offsets stride, 2 * stride, ... below total.
            let n = (total - 1) / stride;
            let planned = |offset: usize| offset % stride == 0 && (1..=n).contains(&(offset / stride));
            // Speculative pages are used only when the guess was the stride: then they are pages
            // 1 to 3 and the queue stays in page order, so every page before one that ends the
            // collection has been handed to a worker (and is fetched) by the time that page
            // arrives. On any other stride they are ignored, even where an offset lines up.
            let use_speculative = guess == Some(stride);
            let first_unrequested = if use_speculative { MAX_WORKERS } else { 1 };
            for i in first_unrequested..=n {
                pool.push(i * stride, false);
            }
            pool.grow(n);
            pool.seal();

            let mut slots: Vec<Option<Vec<T>>> = (0..n).map(|_| None).collect();
            let mut end = n;
            let mut last_next = None;
            let mut failed: Option<(usize, anyhow::Error)> = None;
            // Ends once every worker has exited and dropped its sender.
            for (offset, speculative, page) in arrivals.iter() {
                if !planned(offset) || (speculative && !use_speculative) {
                    continue;
                }
                let i = offset / stride;
                if i > end {
                    continue;
                }
                match page {
                    Ok(p) => {
                        read += p.raw;
                        reported = Some(total.max(read));
                        progress(read, reported);
                        if p.raw == 0 || (p.next.is_none() && p.raw < stride) {
                            // The collection ends here: later pages are empty or not needed.
                            end = i;
                            pool.stop();
                        }
                        if i == n {
                            last_next = p.next;
                        }
                        slots[i - 1] = Some(p.items);
                    }
                    Err(e) => {
                        pool.stop();
                        if failed.as_ref().is_none_or(|(at, _)| i < *at) {
                            failed = Some((i, e));
                        }
                    }
                }
            }
            if let Some((at, e)) = failed {
                if at <= end {
                    return Err(e);
                }
            }
            let kept = &mut slots[..end];
            out.reserve(kept.iter().flatten().map(Vec::len).sum());
            for (i, items) in kept.iter_mut().enumerate() {
                let items = items.take().ok_or_else(|| anyhow!("page at offset {} was never fetched", (i + 1) * stride))?;
                out.extend(items);
            }
            next = if end < n { None } else { last_next.filter(|&o| o > n * stride) };
        }
        // Nothing to plan: speculative pages, if any, are not needed.
        _ => pool.stop(),
    }

    // Sequential tail: no total reported, or items were added while we read.
    while let Some(offset) = next {
        let p = (pool.fetch)(offset)?;
        if p.raw == 0 {
            break;
        }
        read += p.raw;
        reported = total.map(|t| t.max(read));
        progress(read, reported);
        out.extend(p.items);
        next = p.next.filter(|&o| o > offset);
    }
    if total.is_some() && reported != Some(read) {
        progress(read, Some(read));
    }
    Ok(out)
}

/// Worker threads taking page offsets from a queue, for one collection.
struct Pool<'scope, 'env: 'scope, T> {
    scope: &'scope Scope<'scope, 'env>,
    fetch: &'env (dyn Fn(usize) -> Result<Page<T>> + Sync),
    stop: &'env AtomicBool,
    queue: &'env Mutex<Receiver<Job>>,
    jobs: Option<Sender<Job>>,
    results: Option<Sender<Arrival<T>>>,
    workers: usize,
}

impl<'scope, 'env, T: Send + 'scope> Pool<'scope, 'env, T> {
    fn push(&self, offset: usize, speculative: bool) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send((offset, speculative));
        }
    }

    /// Runs the queued offsets on up to `want` threads (never more than [`MAX_WORKERS`]).
    fn grow(&mut self, want: usize) {
        let Some(results) = &self.results else { return };
        while self.workers < want.min(MAX_WORKERS) {
            let (fetch, stop, queue, results) = (self.fetch, self.stop, self.queue, results.clone());
            self.scope.spawn(move || {
                // Every planned offset taken from the queue is fetched and reported, so pages are
                // never lost; `stop` only keeps a worker from taking another one. A speculative
                // offset taken after `stop` is dropped: those are queued first, so `stop` is only
                // ever set before they are taken when they are not needed.
                while !stop.load(Ordering::Relaxed) {
                    // The lock is held only while this worker waits for its next offset.
                    let Ok(Ok((offset, speculative))) = queue.lock().map(|q| q.recv()) else { break };
                    if speculative && stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if results.send((offset, speculative, fetch(offset))).is_err() {
                        break;
                    }
                }
            });
            self.workers += 1;
        }
    }

    /// No more offsets: workers exit once the queue is empty, and the result channel closes
    /// once they all have.
    fn seal(&mut self) {
        self.jobs = None;
        self.results = None;
    }

    /// Workers take no further offsets (requests already in flight still finish).
    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl<T> Drop for Pool<'_, '_, T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
