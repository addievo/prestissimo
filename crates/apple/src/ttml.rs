//! A small, forgiving TTML reader for Apple Music lyrics.
//!
//! Apple serves lyrics as TTML: `<p begin=".." end="..">` per line, optionally with word-timed
//! `<span begin=".." end="..">` children (`itunes:timing="Word"`), or `<p>` without times for
//! unsynced lyrics (`itunes:timing="None"`). Only `<p>` elements produce lines, so the
//! `<head>` metadata (agents, songwriters, translations) is ignored. Malformed input never
//! panics: an unterminated tag ends the parse and whatever was read so far is returned.

use crate::models::LyricLine;

/// Parses a TTML document into lines in document order. Lines without any text are dropped.
pub fn parse_ttml(ttml: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    let mut cur: Option<LineBuf> = None;
    let mut pos = 0;
    while pos < ttml.len() {
        let Some(rel) = ttml[pos..].find('<') else {
            if let Some(c) = cur.as_mut() {
                c.push_text(&ttml[pos..]);
            }
            break;
        };
        let lt = pos + rel;
        if let Some(c) = cur.as_mut() {
            c.push_text(&ttml[pos..lt]);
        }
        let rest = &ttml[lt..];
        if rest.starts_with("<!--") {
            pos = skip_past(ttml, lt + 4, "-->");
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            let start = lt + 9;
            let end = ttml[start..].find("]]>").map_or(ttml.len(), |i| start + i);
            if let Some(c) = cur.as_mut() {
                for ch in ttml[start..end].chars() {
                    c.push_char(ch);
                }
            }
            pos = (end + 3).min(ttml.len());
            continue;
        }
        if rest.starts_with("<?") || rest.starts_with("<!") {
            pos = skip_past(ttml, lt + 2, ">");
            continue;
        }
        let Some(gt) = tag_end(ttml, lt + 1) else { break };
        pos = gt + 1;
        let tag = &ttml[lt + 1..gt];
        let (closing, tag) = match tag.strip_prefix('/') {
            Some(t) => (true, t),
            None => (false, tag),
        };
        let self_closing = tag.ends_with('/');
        let tag = tag.trim_end_matches('/');
        let name_end = tag.find(|c: char| c.is_ascii_whitespace()).unwrap_or(tag.len());
        let name = local(&tag[..name_end]);
        let attrs = &tag[name_end..];
        if name.eq_ignore_ascii_case("p") {
            if let Some(c) = cur.take() {
                c.finish(&mut lines);
            }
            if !closing {
                let line = LineBuf::open(attrs);
                if self_closing {
                    line.finish(&mut lines);
                } else {
                    cur = Some(line);
                }
            }
        } else if let Some(c) = cur.as_mut() {
            if name.eq_ignore_ascii_case("span") && !closing {
                c.span(attrs);
            } else if name.eq_ignore_ascii_case("br") {
                c.push_char(' ');
            }
        }
    }
    if let Some(c) = cur.take() {
        c.finish(&mut lines);
    }
    lines
}

/// The index just past the next `pat` at or after `from`, or the end of the input.
fn skip_past(s: &str, from: usize, pat: &str) -> usize {
    match s.get(from..).and_then(|t| t.find(pat)) {
        Some(i) => from + i + pat.len(),
        None => s.len(),
    }
}

/// The index of the `>` closing a tag that starts at `from`, ignoring `>` inside quoted values.
fn tag_end(s: &str, from: usize) -> Option<usize> {
    let mut quote = 0u8;
    for (i, &b) in s.as_bytes().get(from..)?.iter().enumerate() {
        match b {
            b'"' | b'\'' if quote == 0 => quote = b,
            q if q == quote && quote != 0 => quote = 0,
            b'>' if quote == 0 => return Some(from + i),
            _ => {}
        }
    }
    None
}

/// The local part of a possibly prefixed XML name (`tt:p` -> `p`).
fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// The value of attribute `want` (by local name) in a tag's attribute text.
fn attr<'a>(mut s: &'a str, want: &str) -> Option<&'a str> {
    loop {
        let eq = s.find('=')?;
        let name = s[..eq].split_ascii_whitespace().next_back().unwrap_or("");
        let after = s[eq + 1..].trim_start();
        let (value, rest) = match after.as_bytes().first() {
            Some(&q @ (b'"' | b'\'')) => {
                let close = after[1..].find(q as char)?;
                (&after[1..1 + close], &after[close + 2..])
            }
            Some(_) => {
                let end = after.find(|c: char| c.is_ascii_whitespace()).unwrap_or(after.len());
                (&after[..end], &after[end..])
            }
            None => return None,
        };
        if local(name) == want {
            return Some(value);
        }
        s = rest;
    }
}

struct LineBuf {
    begin: Option<u32>,
    end: Option<u32>,
    /// Earliest `begin` and latest `end` of the word spans, for a `<p>` that has no times.
    span_begin: Option<u32>,
    span_end: Option<u32>,
    text: String,
    space: bool,
}

impl LineBuf {
    fn open(attrs: &str) -> LineBuf {
        let begin = attr(attrs, "begin").and_then(parse_time);
        let end = attr(attrs, "end").and_then(parse_time).or_else(|| {
            let dur = attr(attrs, "dur").and_then(parse_time)?;
            begin?.checked_add(dur)
        });
        LineBuf { begin, end, span_begin: None, span_end: None, text: String::new(), space: false }
    }

    fn span(&mut self, attrs: &str) {
        if let Some(b) = attr(attrs, "begin").and_then(parse_time) {
            self.span_begin = Some(self.span_begin.map_or(b, |x| x.min(b)));
        }
        if let Some(e) = attr(attrs, "end").and_then(parse_time) {
            self.span_end = Some(self.span_end.map_or(e, |x| x.max(e)));
        }
    }

    /// Appends character data, decoding entities and collapsing whitespace runs to one space.
    fn push_text(&mut self, raw: &str) {
        let mut it = raw.char_indices();
        while let Some((i, c)) = it.next() {
            if c == '&' {
                if let Some((ch, len)) = entity(&raw[i + 1..]) {
                    self.push_char(ch);
                    // Entities are ASCII, so `len` bytes are `len` chars.
                    for _ in 0..len {
                        it.next();
                    }
                    continue;
                }
            }
            self.push_char(c);
        }
    }

    fn push_char(&mut self, c: char) {
        if c.is_whitespace() {
            self.space = !self.text.is_empty();
        } else {
            if self.space {
                self.text.push(' ');
                self.space = false;
            }
            self.text.push(c);
        }
    }

    fn finish(self, lines: &mut Vec<LyricLine>) {
        if self.text.is_empty() {
            return;
        }
        let start_ms = self.begin.or(self.span_begin);
        let end_ms = self.end.or(self.span_end);
        lines.push(LyricLine { start_ms, end_ms, text: self.text });
    }
}

/// Decodes the entity at the start of `s` (just after `&`): the char and the bytes consumed,
/// including the `;`. Unknown or malformed entities return None and are kept literally.
fn entity(s: &str) -> Option<(char, usize)> {
    let semi = s.as_bytes().iter().take(12).position(|&b| b == b';')?;
    let name = &s[..semi];
    let ch = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        _ => {
            let num = name.strip_prefix('#')?;
            let code = match num.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => num.parse().ok()?,
            };
            char::from_u32(code)?
        }
    };
    if !name.is_ascii() {
        return None;
    }
    Some((ch, semi + 1))
}

/// A TTML time expression in milliseconds: `"62.345"`, `"62.345s"`, `"1:02.345"`,
/// `"00:01:02.345"`, `"1500ms"`, `"1.5m"`, `"0.5h"`. None for anything else.
pub(crate) fn parse_time(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let ms = if let Some(v) = s.strip_suffix("ms") {
        scaled(v, 1)?
    } else if let Some(v) = s.strip_suffix('s') {
        scaled(v, 1000)?
    } else if let Some(v) = s.strip_suffix('m') {
        scaled(v, 60_000)?
    } else if let Some(v) = s.strip_suffix('h') {
        scaled(v, 3_600_000)?
    } else {
        let mut parts = s.rsplit(':');
        let secs = scaled(parts.next()?, 1000)?;
        let mut total = secs;
        let mut unit = 60_000u64;
        for p in parts {
            if unit > 3_600_000 || p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || p.len() > 9 {
                return None;
            }
            total = total.checked_add(p.parse::<u64>().ok()?.checked_mul(unit)?)?;
            unit *= 60;
        }
        total
    };
    u32::try_from(ms).ok()
}

/// `"12.3456"` times `unit` milliseconds, without floating point (sub-millisecond digits are
/// truncated).
fn scaled(v: &str, unit: u64) -> Option<u64> {
    let (int, frac) = v.split_once('.').unwrap_or((v, ""));
    if (int.is_empty() && frac.is_empty())
        || int.len() > 9
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole = if int.is_empty() { 0 } else { int.parse::<u64>().ok()? };
    // Fraction as a value in 1e-6 units, enough precision for any unit down to 1 ms.
    let mut micro = 0u64;
    for (i, d) in frac.bytes().take(6).enumerate() {
        micro += (d - b'0') as u64 * 10u64.pow(5 - i as u32);
    }
    whole.checked_mul(unit)?.checked_add(micro * unit / 1_000_000)
}
