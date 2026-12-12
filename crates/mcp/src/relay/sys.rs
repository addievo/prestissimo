//! What prestissimo-relay asks of Windows, through plain Win32 calls (this crate has no Windows
//! bindings): who may read a file, one prestissimo-relay per user, and word when relay.json changes.

/// Whether an SDDL access list (`D:` part) lets exactly one account do everything, with nothing
/// inherited, and `is_me` says that account is the current user (the same rule as
/// `prestissimo_tui::setup::owner_only`, which writes the files this checks). Windows writes some accounts
/// as an alias instead of a SID (`LA` for the built-in Administrator), so `is_me` gets the
/// trustee as written.
pub fn owner_only(sddl: &str, is_me: &dyn Fn(&str) -> bool) -> bool {
    let Some(rest) = sddl.strip_prefix("D:") else { return false };
    let (flags, aces) = rest.split_at(rest.find('(').unwrap_or(rest.len()));
    let Some(trustee) = aces.strip_prefix("(A;;FA;;;").and_then(|a| a.strip_suffix(')')) else { return false };
    flags.contains('P') && !trustee.is_empty() && !trustee.contains(['(', ')', ';']) && is_me(trustee)
}

/// The name of prestissimo-relay's single-instance mutex for the current user:
/// `Local\prestissimo-relay-<SID>` (`prestissimo connect claude-web --remove` waits on the same name).
pub fn instance_name() -> String {
    let who = user_sid().unwrap_or_else(|_| {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
        user.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect()
    });
    format!("Local\\prestissimo-relay-{who}")
}

#[cfg(windows)]
pub use windows_impl::*;

#[cfg(windows)]
mod windows_impl {
    use std::ffi::{c_void, OsStr};
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    type Handle = *mut c_void;

    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const SecurityAttributes,
            disposition: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
        fn CreateMutexW(attributes: *const SecurityAttributes, initial_owner: i32, name: *const u16) -> Handle;
        fn GetLastError() -> u32;
        fn ReadDirectoryChangesW(
            directory: Handle,
            buffer: *mut c_void,
            length: u32,
            watch_subtree: i32,
            filter: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
            completion: *mut c_void,
        ) -> i32;
        fn CancelSynchronousIo(thread: Handle) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(token: Handle, class: u32, info: *mut c_void, length: u32, returned: *mut u32) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
        fn ConvertStringSidToSidW(text: *const u16, sid: *mut *mut c_void) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor: *mut c_void,
            revision: u32,
            info: u32,
            text: *mut *mut u16,
            length: *mut u32,
        ) -> i32;
        fn GetFileSecurityW(name: *const u16, info: u32, descriptor: *mut c_void, length: u32, needed: *mut u32) -> i32;
    }

    const GENERIC_WRITE: u32 = 0x4000_0000;
    const CREATE_NEW: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x1;
    const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x8;
    const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x10;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER: u32 = 1;
    const SDDL_REVISION_1: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x4;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_ALREADY_EXISTS: u32 = 183;

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    /// Copies a LocalAlloc'd, NUL-terminated UTF-16 string and frees it.
    ///
    /// # Safety
    /// `p` is such a string, owned by the caller.
    unsafe fn take_wide(p: *mut u16) -> String {
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        LocalFree(p.cast());
        s
    }

    /// The current user's SID as text (S-1-5-21-...).
    pub fn user_sid() -> io::Result<String> {
        // SAFETY: out pointers to locals; the token handle and the SID string are released here.
        unsafe {
            let mut token: Handle = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut needed = 0u32;
            GetTokenInformation(token, TOKEN_USER, std::ptr::null_mut(), 0, &mut needed);
            // u64 cells: TOKEN_USER holds pointers and must be aligned for them.
            let mut buf = vec![0u64; (needed as usize).div_ceil(8).max(4)];
            let ok = GetTokenInformation(token, TOKEN_USER, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut needed);
            let err = io::Error::last_os_error();
            CloseHandle(token);
            if ok == 0 {
                return Err(err);
            }
            // TOKEN_USER starts with SID_AND_ATTRIBUTES, whose first field is the SID pointer.
            let sid = *(buf.as_ptr() as *const *mut c_void);
            let mut text: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(sid, &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(take_wide(text))
        }
    }

    /// The access list `prestissimo connect` gives relay.json: the current user, full control, and nobody
    /// else; nothing inherited from the folder (P).
    pub fn owner_only_sddl() -> io::Result<String> {
        Ok(format!("D:P(A;;FA;;;{})", user_sid()?))
    }

    /// Creates a new file (an error if it exists) with the access list `sddl` from the moment it
    /// exists.
    pub fn create_with_sddl(path: &Path, sddl: &str) -> io::Result<File> {
        let sddl = wide(OsStr::new(sddl));
        let name = wide(path.as_os_str());
        // SAFETY: NUL-terminated strings and a descriptor that outlive the calls; the descriptor
        // is freed here and the handle is owned by the returned File.
        unsafe {
            let mut sd: *mut c_void = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
                return Err(io::Error::last_os_error());
            }
            let sa = SecurityAttributes { length: std::mem::size_of::<SecurityAttributes>() as u32, descriptor: sd, inherit: 0 };
            let h = CreateFileW(name.as_ptr(), GENERIC_WRITE, 0, &sa, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut());
            let err = io::Error::last_os_error();
            LocalFree(sd);
            if h as isize == -1 {
                return Err(err);
            }
            Ok(File::from_raw_handle(h))
        }
    }

    /// Creates a new file that only the current user can open, from the moment it exists.
    pub fn create_owner_only(path: &Path) -> io::Result<File> {
        create_with_sddl(path, &owner_only_sddl()?)
    }

    /// A file's access list as SDDL, for example `D:P(A;;FA;;;S-1-5-21-...)`.
    pub fn dacl_sddl(path: &Path) -> io::Result<String> {
        let name = wide(path.as_os_str());
        // SAFETY: out pointers to locals and a buffer of the size asked for; the string is freed.
        unsafe {
            let mut needed = 0u32;
            GetFileSecurityW(name.as_ptr(), DACL_SECURITY_INFORMATION, std::ptr::null_mut(), 0, &mut needed);
            if needed == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            if GetFileSecurityW(name.as_ptr(), DACL_SECURITY_INFORMATION, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut needed) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut text: *mut u16 = std::ptr::null_mut();
            if ConvertSecurityDescriptorToStringSecurityDescriptorW(
                buf.as_mut_ptr().cast(),
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(take_wide(text))
        }
    }

    /// A SID written in SDDL (S-1-... text or an alias such as `LA`), in S-1-... form.
    fn canonical_sid(text: &str) -> io::Result<String> {
        let name = wide(OsStr::new(text));
        // SAFETY: a NUL-terminated string and out pointers to locals; both allocations are freed.
        unsafe {
            let mut sid: *mut c_void = std::ptr::null_mut();
            if ConvertStringSidToSidW(name.as_ptr(), &mut sid) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut out: *mut u16 = std::ptr::null_mut();
            let ok = ConvertSidToStringSidW(sid, &mut out);
            let err = io::Error::last_os_error();
            LocalFree(sid);
            if ok == 0 {
                return Err(err);
            }
            Ok(take_wide(out))
        }
    }

    /// Whether only the current user can open the file.
    pub fn is_owner_only(path: &Path) -> io::Result<bool> {
        let me = user_sid()?;
        let sddl = dacl_sddl(path)?;
        Ok(super::owner_only(&sddl, &|trustee| trustee == me || canonical_sid(trustee).is_ok_and(|s| s == me)))
    }

    /// Held for as long as this prestissimo-relay runs; the mutex goes with the process.
    pub struct SingleInstance(Handle);

    // SAFETY: a mutex handle may be closed from any thread.
    unsafe impl Send for SingleInstance {}

    impl Drop for SingleInstance {
        fn drop(&mut self) {
            // SAFETY: our handle, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// The named mutex `name`, unless another process has it already (Ok(None)). This thread
    /// owns it until it ends, so a process waiting on it (`prestissimo connect claude-web --remove`)
    /// wakes when prestissimo-relay exits, without polling.
    pub fn single_instance(name: &str) -> io::Result<Option<SingleInstance>> {
        let wide_name = wide(OsStr::new(name));
        // SAFETY: a NUL-terminated name; the handle is owned by the returned guard.
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 1, wide_name.as_ptr());
            let err = GetLastError();
            if h.is_null() {
                // A mutex of that name made by another account: not ours to share, so not ours to run.
                return if err == ERROR_ACCESS_DENIED { Ok(None) } else { Err(io::Error::from_raw_os_error(err as i32)) };
            }
            if err == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return Ok(None);
            }
            Ok(Some(SingleInstance(h)))
        }
    }

    /// Calls back (from its own thread) whenever a file named `name` in a folder is created,
    /// replaced, renamed, removed or written, or when the folder can no longer be watched (it was
    /// removed). It waits in ReadDirectoryChangesW: no polling, no CPU while nothing changes.
    pub struct Watcher {
        thread: Option<JoinHandle<()>>,
        stop: Arc<AtomicBool>,
    }

    pub fn watch(dir: &Path, name: &str, notify: impl Fn() + Send + 'static) -> io::Result<Watcher> {
        let path = wide(dir.as_os_str());
        // SAFETY: a NUL-terminated path; the handle is moved to the thread, which closes it. Every
        // sharing mode is allowed, so the folder can still be renamed or deleted.
        let h = unsafe {
            CreateFileW(path.as_ptr(), FILE_LIST_DIRECTORY, FILE_SHARE_ALL, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, std::ptr::null_mut())
        };
        if h as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        let handle = h as usize;
        let name: Vec<u16> = name.encode_utf16().collect();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::Builder::new().name("relay.json watch".into()).spawn(move || {
            let h = handle as Handle;
            // u32 cells: FILE_NOTIFY_INFORMATION records are DWORD aligned.
            let mut buf = vec![0u32; 4096];
            while !stopping.load(Ordering::SeqCst) {
                let mut returned = 0u32;
                // SAFETY: a valid directory handle and a buffer of the size given, both ours.
                let ok = unsafe {
                    ReadDirectoryChangesW(
                        h,
                        buf.as_mut_ptr().cast(),
                        (buf.len() * 4) as u32,
                        0,
                        FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE,
                        &mut returned,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                if ok == 0 {
                    // The folder is gone (or cannot be watched): the file is as good as gone.
                    notify();
                    break;
                }
                // Zero bytes: more changed than fit, so it may have been the file.
                if returned == 0 || names_in(&buf, returned as usize).any(|n| eq_ignore_case(&n, &name)) {
                    notify();
                }
            }
            // SAFETY: our handle, closed once.
            unsafe { CloseHandle(h) };
        })?;
        Ok(Watcher { thread: Some(thread), stop })
    }

    /// The file names in a buffer of FILE_NOTIFY_INFORMATION records.
    fn names_in(buf: &[u32], len: usize) -> impl Iterator<Item = Vec<u16>> + '_ {
        let bytes = len.min(buf.len() * 4);
        let mut offset = Some(0usize);
        std::iter::from_fn(move || {
            let at = offset?;
            if at + 12 > bytes {
                offset = None;
                return None;
            }
            let word = |i: usize| buf[(at + i) / 4];
            let (next, name_len) = (word(0) as usize, word(8) as usize);
            let start = at + 12;
            let end = (start + name_len).min(bytes);
            let name: Vec<u16> = (start..end)
                .step_by(2)
                .map(|b| {
                    let w = buf[b / 4];
                    if b % 4 == 0 { (w & 0xffff) as u16 } else { (w >> 16) as u16 }
                })
                .collect();
            offset = if next == 0 { None } else { Some(at + next) };
            Some(name)
        })
    }

    fn eq_ignore_case(a: &[u16], b: &[u16]) -> bool {
        let lower = |c: u16| if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else { c };
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| lower(*x) == lower(*y))
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let Some(thread) = self.thread.take() else { return };
            // The thread waits inside ReadDirectoryChangesW: cancel that wait. It may be just
            // about to call it, so try again until it has ended (bounded).
            let deadline = Instant::now() + Duration::from_secs(2);
            while !thread.is_finished() && Instant::now() < deadline {
                // SAFETY: the thread's own handle, valid while the JoinHandle lives.
                unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
                std::thread::sleep(Duration::from_millis(5));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn names_are_read_from_notify_records() {
            // Two records: "a.txt" then "relay.json".
            let mut bytes: Vec<u8> = Vec::new();
            let rec = |next: u32, name: &str| {
                let n: Vec<u16> = name.encode_utf16().collect();
                let mut r = Vec::new();
                r.extend(next.to_le_bytes());
                r.extend(1u32.to_le_bytes());
                r.extend(((n.len() * 2) as u32).to_le_bytes());
                for c in n {
                    r.extend(c.to_le_bytes());
                }
                while r.len() % 4 != 0 {
                    r.push(0);
                }
                r
            };
            let first = rec(0, "a.txt");
            let next = first.len() as u32;
            bytes.extend(rec(next, "a.txt"));
            bytes.extend(rec(0, "relay.json"));
            let words: Vec<u32> = bytes.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
            let names: Vec<String> = names_in(&words, bytes.len()).map(|n| String::from_utf16_lossy(&n)).collect();
            assert_eq!(names, ["a.txt", "relay.json"]);
            assert!(eq_ignore_case(&"RELAY.json".encode_utf16().collect::<Vec<_>>(), &"relay.json".encode_utf16().collect::<Vec<_>>()));
            // A truncated buffer ends the walk instead of reading past it.
            assert_eq!(names_in(&words, 8).count(), 0);
        }

        #[test]
        fn one_instance_per_name() {
            let name = format!("Local\\prestissimo-relay-test-{}-{:?}", std::process::id(), std::thread::current().id());
            let first = single_instance(&name).unwrap().expect("the first one runs");
            assert!(single_instance(&name).unwrap().is_none(), "a second one does not");
            drop(first);
            assert!(single_instance(&name).unwrap().is_some(), "once the first is gone, another may run");
        }

        #[test]
        fn owner_only_files_are_told_from_shared_ones() {
            let dir = std::env::temp_dir().join(format!("prestissimo-relay-sys-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let mine = dir.join("mine.json");
            drop(create_owner_only(&mine).unwrap());
            assert!(is_owner_only(&mine).unwrap());
            let shared = dir.join("shared.json");
            drop(create_with_sddl(&shared, &format!("D:P(A;;FA;;;{})(A;;FR;;;BU)", user_sid().unwrap())).unwrap());
            assert!(!is_owner_only(&shared).unwrap(), "Users can read it");
            let inherited = dir.join("plain.json");
            std::fs::write(&inherited, "{}").unwrap();
            assert!(!is_owner_only(&inherited).unwrap(), "a plain file takes its folder's access list");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn the_watch_wakes_for_its_file_only_and_ends_when_dropped() {
            use std::sync::mpsc;
            let dir = std::env::temp_dir().join(format!("prestissimo-relay-watch-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let (tx, rx) = mpsc::channel();
            let watcher = watch(&dir, "relay.json", move || {
                let _ = tx.send(Instant::now());
            })
            .unwrap();
            std::fs::write(dir.join("other.txt"), "x").unwrap();
            assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "another file wakes nothing");
            let t = Instant::now();
            std::fs::write(dir.join("Relay.JSON"), "{}").unwrap();
            let woke = rx.recv_timeout(Duration::from_secs(2)).expect("creating it wakes the watch");
            assert!(woke - t < Duration::from_secs(1));
            while rx.recv_timeout(Duration::from_millis(100)).is_ok() {}
            std::fs::remove_file(dir.join("Relay.JSON")).unwrap();
            rx.recv_timeout(Duration::from_secs(2)).expect("removing it wakes the watch");
            let t = Instant::now();
            drop(watcher);
            assert!(t.elapsed() < Duration::from_secs(1), "dropping the watch ends its thread at once");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(not(windows))]
pub use other_impl::*;

#[cfg(not(windows))]
mod other_impl {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    pub fn user_sid() -> io::Result<String> {
        Ok(std::env::var("USER").unwrap_or_else(|_| "user".into()))
    }

    pub fn create_owner_only(path: &Path) -> io::Result<File> {
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
    }

    pub fn is_owner_only(path: &Path) -> io::Result<bool> {
        Ok(std::fs::metadata(path)?.permissions().mode() & 0o077 == 0)
    }

    pub struct SingleInstance;

    /// Without named mutexes: always the only one.
    pub fn single_instance(_name: &str) -> io::Result<Option<SingleInstance>> {
        Ok(Some(SingleInstance))
    }

    pub struct Watcher;

    /// Without a watch, relay.json is read again on each reconnect.
    pub fn watch(_dir: &Path, _name: &str, _notify: impl Fn() + Send + 'static) -> io::Result<Watcher> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no folder watch on this system"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_access_list_for_the_user_alone_counts_as_owner_only() {
        let me = |t: &str| t == "S-1-5-21-1-2-3-1001";
        assert!(owner_only("D:P(A;;FA;;;S-1-5-21-1-2-3-1001)", &me));
        assert!(!owner_only("D:(A;;FA;;;S-1-5-21-1-2-3-1001)", &me), "inherited ACEs may follow");
        assert!(!owner_only("D:P(A;;FA;;;S-1-5-21-1-2-3-1001)(A;;FR;;;WD)", &me), "Everyone can read");
        assert!(!owner_only("D:P(A;;FA;;;SY)", &me));
        assert!(!owner_only("D:NO_ACCESS_CONTROL", &me));
        assert!(!owner_only("", &me));
        assert!(instance_name().starts_with("Local\\prestissimo-relay-"));
    }
}
