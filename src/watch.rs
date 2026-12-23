//! Native file-change watching, backed by the `notify` crate.
//!
//! Since 0.9.9 the watch implementation uses the OS event source on
//! every platform: inotify on Linux, FSEvents on macOS, and
//! `ReadDirectoryChangesW` on Windows. Polling-based change detection
//! (used through 0.9.8) is gone, along with the Windows mtime
//! granularity issue that forced three watch tests to be `#[ignore]`d
//! on that platform.
//!
//! The public surface is unchanged: [`MemoryMappedFile::watch`] takes
//! a callback and returns a [`WatchHandle`]; dropping the handle
//! stops the watcher and joins its dispatcher thread, so no callback
//! runs after the drop returns. The
//! [`ChangeEvent`] / [`ChangeKind`] shape stays the same as 0.9.8 so
//! existing callers continue to compile and behave identically at
//! the API level.

use crate::errors::{MmapIoError, Result};
use crate::mmap::MemoryMappedFile;
use notify::event::EventKind as NotifyKind;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

/// Message delivered to the dispatcher thread.
enum Msg {
    /// An event (or error) from the `notify` backend.
    Event(notify::Result<Event>),
    /// Sent by `WatchHandle::drop`: exit the dispatch loop.
    Shutdown,
}

/// Type of change detected in a watched file.
///
/// Mapped from the underlying `notify` event family. The crate
/// intentionally exposes a small, stable set rather than `notify`'s
/// finer-grained taxonomy: callers asking "did this file change?"
/// generally want a coalesced verdict, not a stream of low-level
/// inotify masks. Use the optional `offset` / `len` on
/// [`ChangeEvent`] when finer information is available from the
/// backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// File content was modified (write, truncate, extend).
    Modified,
    /// File metadata changed (permissions, ownership, timestamps). Not
    /// reported on Windows, where the backend does not say what changed
    /// and every change is `Modified`.
    Metadata,
    /// The file was removed, renamed away from the watched path, or
    /// replaced there by another file (a rename over it). The watch ends
    /// with this event.
    Removed,
}

/// Event describing a change to a watched memory-mapped file.
///
/// `offset` and `len` are populated when the underlying backend
/// reports a sub-region change (most native backends do not; expect
/// `None` for both on every supported platform today). The fields
/// exist on the struct so future backends can fill them in without
/// changing the public shape.
#[derive(Debug, Clone)]
pub struct ChangeEvent {
    /// Offset where the change occurred, if the backend can report it.
    pub offset: Option<u64>,
    /// Length of the changed region, if the backend can report it.
    pub len: Option<u64>,
    /// Type of change.
    pub kind: ChangeKind,
}

/// Handle for a live file watch.
///
/// Dropping the handle:
///   1. Drops the underlying `notify::RecommendedWatcher`, which
///      tears down the OS-level event subscription.
///   2. Sends a shutdown message to the dispatcher thread.
///   3. Joins the dispatcher thread. If a callback is running, the
///      drop waits for it to return; afterwards no further callback
///      runs. Dropping the handle from inside its own callback does
///      not deadlock: the join is skipped and the thread exits when
///      the callback returns.
pub struct WatchHandle {
    /// Held to keep the OS subscription alive. Dropped first.
    watcher: Option<RecommendedWatcher>,
    /// Used by `Drop` to tell the dispatcher to exit, independent of
    /// when the backend releases its own sender.
    shutdown: mpsc::Sender<Msg>,
    /// Set by `Drop`: the dispatcher calls no callback after it, not even
    /// for events queued ahead of the shutdown message.
    stop: Arc<AtomicBool>,
    /// Dispatcher thread join handle.
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        // Stop the OS subscription first so no new events are queued
        // behind the shutdown message.
        self.watcher.take();
        self.stop.store(true, Ordering::Release);
        // Fails only if the dispatcher already exited (it stops after
        // a `Removed` event); nothing to do then.
        let _ = self.shutdown.send(Msg::Shutdown);
        if let Some(handle) = self.thread.take() {
            if handle.thread().id() != thread::current().id() {
                // `Err` only means the user callback panicked.
                let _ = handle.join();
            }
        }
    }
}

impl WatchHandle {
    /// Returns `true` while the dispatcher thread is running. It
    /// returns `false` once the thread has exited, which happens
    /// after a `Removed` event (the watch cannot see the path any
    /// more).
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.thread.as_ref().is_some_and(|h| !h.is_finished())
    }
}

/// Map a `notify::EventKind` into our coarser-grained
/// [`ChangeKind`]. Designed to be exhaustive over `notify` 6.x
/// without requiring callers to depend on the `notify` type
/// hierarchy directly.
fn map_notify_kind(kind: &NotifyKind) -> Option<ChangeKind> {
    use notify::event::{ModifyKind, RemoveKind};
    match kind {
        NotifyKind::Create(_) => {
            // Recreated at the watched path. Treat as a modify so
            // callers re-read; pure creation events on a watched
            // file generally indicate replacement.
            Some(ChangeKind::Modified)
        }
        NotifyKind::Modify(ModifyKind::Data(_)) => Some(ChangeKind::Modified),
        NotifyKind::Modify(ModifyKind::Metadata(_)) => Some(ChangeKind::Metadata),
        NotifyKind::Modify(ModifyKind::Name(_)) => {
            // A rename event on the watched path effectively
            // removes the file from that path.
            Some(ChangeKind::Removed)
        }
        // Other Modify subtypes (Any / Other) signal "something
        // changed but we cannot say what"; surface as Modified so
        // callers retry.
        NotifyKind::Modify(_) => Some(ChangeKind::Modified),
        NotifyKind::Remove(RemoveKind::File | RemoveKind::Any) => Some(ChangeKind::Removed),
        NotifyKind::Remove(_) => Some(ChangeKind::Removed),
        // Access events (open, close, read) are not interesting for
        // a "file content changed" watcher; suppress.
        NotifyKind::Access(_) => None,
        // Any / Other are catchalls; surface as Modified to be
        // conservative (better to wake the caller than to miss a
        // real change).
        NotifyKind::Any | NotifyKind::Other => Some(ChangeKind::Modified),
    }
}

/// Whether `path` still names the file it named when the watch started.
/// inotify follows the inode, and reports it as deleted only once nothing
/// refers to it any more. The mapping does, so when a mapped file is
/// removed or replaced, the only event is the metadata change of its link
/// count.
#[cfg(unix)]
struct WatchedFile {
    id: Option<(u64, u64)>,
}

#[cfg(unix)]
impl WatchedFile {
    fn id(path: &Path) -> std::io::Result<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path)?;
        Ok((meta.dev(), meta.ino()))
    }

    fn new(path: &Path) -> Self {
        Self {
            id: Self::id(path).ok(),
        }
    }

    fn is_gone_from(&self, path: &Path) -> bool {
        match Self::id(path) {
            Ok(now) => self.id.is_some_and(|id| id != now),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    }
}

/// Elsewhere removals are reported by path.
#[cfg(not(unix))]
struct WatchedFile;

#[cfg(not(unix))]
impl WatchedFile {
    fn new(_: &Path) -> Self {
        Self
    }

    fn is_gone_from(&self, _: &Path) -> bool {
        false
    }
}

/// `path` with its last component spelled as the directory has it.
///
/// Windows opens a file by any upper or lower case spelling of its name
/// and by its short (8.3) name, but reports changes under the name in the
/// directory, and `notify` drops every event whose name is not exactly
/// the watched one.
#[cfg(windows)]
fn watchable_path(path: &Path) -> PathBuf {
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    /// `WIN32_FIND_DATAW` (minwinbase.h). The three `FILETIME`s are two
    /// `DWORD`s each.
    #[repr(C)]
    struct FindData {
        attributes: u32,
        times: [u32; 6],
        size: [u32; 2],
        reserved: [u32; 2],
        file_name: [u16; 260],
        alternate_name: [u16; 14],
    }

    extern "system" {
        fn FindFirstFileW(name: *const u16, data: *mut FindData) -> *mut c_void;
        fn FindClose(find: *mut c_void) -> i32;
    }

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return path.to_path_buf();
    }
    wide.push(0);
    let mut data = FindData {
        attributes: 0,
        times: [0; 6],
        size: [0; 2],
        reserved: [0; 2],
        file_name: [0; 260],
        alternate_name: [0; 14],
    };
    // SAFETY: `wide` is a NUL-terminated UTF-16 string and `data` a
    // writable `WIN32_FIND_DATAW`; both live for the call, which only
    // writes `data`. An existing file's name holds no wildcard, so the
    // search matches that one file.
    // Reference: https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-findfirstfilew
    let find = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    // INVALID_HANDLE_VALUE is -1.
    if find as isize == -1 {
        return path.to_path_buf();
    }
    // SAFETY: `find` is the open search handle returned above, closed
    // once.
    unsafe { FindClose(find) };
    let len = data.file_name.iter().position(|&c| c == 0).unwrap_or(0);
    if len == 0 {
        return path.to_path_buf();
    }
    path.with_file_name(OsString::from_wide(&data.file_name[..len]))
}

#[cfg(not(windows))]
fn watchable_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

impl MemoryMappedFile {
    /// Watch the backing file for changes using the OS-native event
    /// source.
    ///
    /// The callback is invoked once per detected change on a
    /// dedicated dispatcher thread. Drop the returned [`WatchHandle`]
    /// to stop the watch and release the OS subscription.
    ///
    /// The watch is on [`path()`](Self::path), resolved when this is
    /// called. For a mapping made with [`from_file`](Self::from_file) that
    /// is the path the caller passed there, so pass the file's real path
    /// if you want to watch it.
    ///
    /// When the file is removed or replaced at that path, the callback
    /// gets [`ChangeKind::Removed`] and the watch ends; the mapping still
    /// shows the old file. To follow the path, open it again and watch the
    /// new mapping.
    ///
    /// Since 1.1.0 the callback may be `FnMut`: it runs only on the
    /// dispatcher thread, one call at a time, so it can keep mutable
    /// state (a counter, a debounce timestamp, a buffer) without a lock.
    /// Every `Fn` closure is also `FnMut`, so existing callers compile
    /// unchanged.
    ///
    /// # Platform behavior
    ///
    /// | Platform | Backend                       | Typical latency  |
    /// |----------|-------------------------------|------------------|
    /// | Linux    | `inotify`                     | <1 ms            |
    /// | macOS    | FSEvents                      | <50 ms (coalesced) |
    /// | Windows  | `ReadDirectoryChangesW`       | <10 ms           |
    ///
    /// Event coalescing differs by platform: FSEvents on macOS
    /// batches events at ~50 ms granularity by design; inotify and
    /// `ReadDirectoryChangesW` deliver events as the kernel sees
    /// them. Callers that need to debounce should do so on top of
    /// the callback (e.g. wait 100 ms after the last event before
    /// reacting).
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::WatchFailed`] if the underlying
    /// `notify` watcher cannot subscribe to the path (e.g. the path
    /// is deleted between the watch call and the kernel
    /// registration, the OS hits its per-process watch limit, or
    /// `inotify_init` fails on a kernel that lacks inotify
    /// support).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use mmap_io::{MemoryMappedFile, watch::ChangeEvent};
    /// use std::sync::Arc;
    /// use std::sync::atomic::{AtomicBool, Ordering};
    ///
    /// let mmap = MemoryMappedFile::open_ro("data.bin")?;
    /// let changed = Arc::new(AtomicBool::new(false));
    /// let flag = Arc::clone(&changed);
    ///
    /// let _handle = mmap.watch(move |event: ChangeEvent| {
    ///     println!("File changed: {:?}", event.kind);
    ///     flag.store(true, Ordering::SeqCst);
    /// })?;
    /// // ...handle dropped at end of scope stops the watch.
    /// # Ok::<(), mmap_io::MmapIoError>(())
    /// ```
    ///
    /// An `FnMut` callback keeping its own state (since 1.1.0):
    ///
    /// ```
    /// use std::sync::mpsc;
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let dir = tempfile::tempdir()?;
    /// let mmap = MemoryMappedFile::create_rw(dir.path().join("w.bin"), 64)?;
    /// let (tx, rx) = mpsc::channel();
    /// let mut seen = 0u64; // plain mutable state, no Arc or atomic
    /// let handle = mmap.watch(move |event| {
    ///     seen += 1;
    ///     let _ = tx.send((seen, event.kind));
    /// })?;
    /// drop(handle); // stops the watch; no callback runs afterwards
    /// drop(rx);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[cfg(feature = "watch")]
    pub fn watch<F>(&self, callback: F) -> Result<WatchHandle>
    where
        F: FnMut(ChangeEvent) + Send + 'static,
    {
        let path = watchable_path(self.path());
        // Before the subscription, so a file replaced in between is
        // reported as gone rather than missed.
        let watched = WatchedFile::new(&path);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let (tx, rx) = mpsc::channel::<Msg>();
        let event_tx = tx.clone();

        // `notify::recommended_watcher` picks the best backend for
        // the platform: inotify on Linux, FSEvents on macOS,
        // ReadDirectoryChangesW on Windows.
        let mut watcher: RecommendedWatcher =
            notify::recommended_watcher(move |res: notify::Result<Event>| {
                // The send fails only if the dispatcher has exited
                // (handle dropped, or the path was removed). Ignoring
                // the error in that case is correct.
                let _ = event_tx.send(Msg::Event(res));
            })
            .map_err(|e| MmapIoError::WatchFailed(format!("watcher init failed: {e}")))?;

        // Register the path. `NonRecursive` because we watch a
        // single file; passing a directory would silently widen the
        // scope.
        watcher
            .watch(&path, RecursiveMode::NonRecursive)
            .map_err(|e| MmapIoError::WatchFailed(format!("watch({:?}) failed: {e}", path)))?;

        // Dispatcher thread: drain the channel and translate each
        // event into a `ChangeEvent` for the user callback. Exits on
        // `Msg::Shutdown` (sent by `WatchHandle::Drop`), after a
        // `Removed` event, or if every sender is gone.
        let thread = thread::Builder::new()
            .name(format!("mmap-io-watch:{}", path.display()))
            .spawn(move || {
                // Only this thread ever calls the callback, so `FnMut`
                // is enough.
                let mut callback = callback;
                while let Ok(msg) = rx.recv() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let res = match msg {
                        Msg::Shutdown => break,
                        Msg::Event(res) => res,
                    };
                    let event = match res {
                        Ok(ev) => ev,
                        // notify reports errors via the same channel
                        // (e.g. inotify queue overflow). Surface as a
                        // Modified event so the caller refreshes;
                        // there's no Error variant on ChangeKind in
                        // the 0.9.x surface.
                        Err(_) => {
                            callback(ChangeEvent {
                                offset: None,
                                len: None,
                                kind: ChangeKind::Modified,
                            });
                            continue;
                        }
                    };
                    if let Some(mut kind) = map_notify_kind(&event.kind) {
                        if kind == ChangeKind::Metadata && watched.is_gone_from(&path) {
                            kind = ChangeKind::Removed;
                        }
                        callback(ChangeEvent {
                            offset: None,
                            len: None,
                            kind,
                        });
                        // Removed events terminate the watch from
                        // the caller's perspective; the OS-level
                        // subscription may still be alive on the
                        // platform's terms, but our watcher cannot
                        // see anything past this on the same path.
                        if matches!(kind, ChangeKind::Removed) {
                            break;
                        }
                    }
                }
            })
            .map_err(|e| MmapIoError::WatchFailed(format!("watch thread spawn failed: {e}")))?;

        Ok(WatchHandle {
            watcher: Some(watcher),
            shutdown: tx,
            stop,
            thread: Some(thread),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create_mmap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A path in a fresh private temp dir; the dir is removed when
    /// the returned `TempDir` drops.
    fn tmp_path(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(name);
        (dir, path)
    }

    /// Spin until `pred()` returns true or `timeout` elapses. Returns
    /// `true` on success, `false` on timeout. Use a short pause
    /// between checks so we don't burn CPU.
    fn wait_until<F: Fn() -> bool>(timeout: Duration, pred: F) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        pred()
    }

    /// Modify the file via the std::fs API. This is what reliably
    /// triggers native FS watchers (inotify / FSEvents /
    /// ReadDirectoryChangesW) across all three platforms. mmap-side
    /// writes go through the page cache and only become visible to
    /// the FS watcher when the OS decides to write them back, which
    /// is platform-dependent timing. The actual user-facing scenario
    /// for `watch` is "another process modified the file": this
    /// helper simulates that intra-process via a separate file
    /// handle.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "watch")]
    fn test_watch_accepts_fnmut_with_owned_state() {
        let (_dir, path) = tmp_path("watch_fnmut");
        let _ = fs::remove_file(&path);
        let mmap = create_mmap(&path, 64).expect("create");
        let (tx, rx) = mpsc::channel();
        // Mutable state owned by the closure: only valid with FnMut.
        let mut history: Vec<ChangeKind> = Vec::new();
        let handle = mmap
            .watch(move |event| {
                history.push(event.kind);
                let _ = tx.send(history.len());
            })
            .expect("watch");
        touch_file_externally(&path, b"one");
        let first = rx.recv_timeout(Duration::from_secs(10));
        assert!(matches!(first, Ok(1)), "first event: {first:?}");
        touch_file_externally(&path, b"two");
        // Counts keep growing: the state persists across calls.
        let mut last = 1;
        while let Ok(n) = rx.recv_timeout(Duration::from_millis(500)) {
            assert_eq!(n, last + 1);
            last = n;
        }
        assert!(last >= 2, "expected at least two events, got {last}");
        drop(handle);
        drop(mmap);
        let _ = fs::remove_file(&path);
    }

    fn touch_file_externally(path: &std::path::Path, payload: &[u8]) {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("reopen for external write");
        f.write_all(payload).expect("external write");
        f.sync_all().expect("external sync");
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "watch")]
    fn test_watch_file_changes() {
        let (_dir, path) = tmp_path("watch_changes");
        let _ = fs::remove_file(&path);

        let mmap = create_mmap(&path, 1024).expect("create");
        mmap.update_region(0, b"initial").expect("write");
        mmap.flush().expect("flush");

        let changed = Arc::new(AtomicBool::new(false));
        let event_count = Arc::new(AtomicUsize::new(0));

        let _handle = {
            let changed = Arc::clone(&changed);
            let counter = Arc::clone(&event_count);
            mmap.watch(move |_event| {
                changed.store(true, Ordering::SeqCst);
                counter.fetch_add(1, Ordering::SeqCst);
            })
            .expect("watch")
        };

        // Give the OS watcher a moment to register.
        thread::sleep(Duration::from_millis(200));

        // External modification (the real-world scenario for a
        // file watcher: a separate process is updating the file).
        touch_file_externally(&path, b"modified-externally");

        // Native backends are fast (<10 ms typical on Linux/Windows,
        // <50 ms on macOS due to FSEvents coalescing). 3 seconds is
        // a generous safety margin for slow CI.
        let detected = wait_until(Duration::from_secs(3), || changed.load(Ordering::SeqCst));

        assert!(
            detected,
            "watcher must detect the external modify within the deadline; observed {} events",
            event_count.load(Ordering::SeqCst)
        );

        drop(mmap);
        let _ = fs::remove_file(&path);
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "watch")]
    fn test_multiple_watchers() {
        let (_dir, path) = tmp_path("multi_watch");
        let _ = fs::remove_file(&path);

        let mmap = create_mmap(&path, 1024).expect("create");

        let count1 = Arc::new(AtomicUsize::new(0));
        let count2 = Arc::new(AtomicUsize::new(0));

        let _h1 = {
            let counter = Arc::clone(&count1);
            mmap.watch(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            })
            .expect("watch 1")
        };
        let _h2 = {
            let counter = Arc::clone(&count2);
            mmap.watch(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            })
            .expect("watch 2")
        };

        thread::sleep(Duration::from_millis(200));

        // One external modification, two watchers; both must see it.
        touch_file_externally(&path, b"change");

        let both_saw = wait_until(Duration::from_secs(3), || {
            count1.load(Ordering::SeqCst) > 0 && count2.load(Ordering::SeqCst) > 0
        });

        assert!(
            both_saw,
            "both watchers must detect the change; saw count1={}, count2={}",
            count1.load(Ordering::SeqCst),
            count2.load(Ordering::SeqCst)
        );

        drop(mmap);
        let _ = fs::remove_file(&path);
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "watch")]
    fn test_watch_handle_drop_stops_watching() {
        let (_dir, path) = tmp_path("watch_drop");
        let _ = fs::remove_file(&path);

        let mmap = create_mmap(&path, 1024).expect("create");

        let count = Arc::new(AtomicUsize::new(0));
        let handle = {
            let counter = Arc::clone(&count);
            mmap.watch(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            })
            .expect("watch")
        };

        thread::sleep(Duration::from_millis(100));
        assert!(handle.is_active(), "watch thread should be alive");

        // Drop the handle; the watch subscription should tear down.
        drop(handle);

        // After drop, subsequent changes must NOT increment the
        // counter. Give the OS a moment, then write and check.
        thread::sleep(Duration::from_millis(100));
        let baseline = count.load(Ordering::SeqCst);
        mmap.update_region(0, b"after-drop").expect("write");
        mmap.flush().expect("flush");
        thread::sleep(Duration::from_millis(300));

        assert_eq!(
            count.load(Ordering::SeqCst),
            baseline,
            "no events should fire after handle drop"
        );

        drop(mmap);
        let _ = fs::remove_file(&path);
    }
}

#[cfg(test)]
mod kind_mapping_tests {
    //! `map_notify_kind` over every `notify` event kind. Pure, so it
    //! also runs under Miri.

    use super::{map_notify_kind, ChangeKind};
    use notify::event::{
        AccessKind, AccessMode, CreateKind, DataChange, EventKind, MetadataKind, ModifyKind,
        RemoveKind, RenameMode,
    };

    #[test]
    fn every_event_kind_maps_as_documented() {
        let m = Some(ChangeKind::Modified);
        let meta = Some(ChangeKind::Metadata);
        let r = Some(ChangeKind::Removed);
        let cases = [
            (EventKind::Any, m),
            (EventKind::Other, m),
            (EventKind::Create(CreateKind::Any), m),
            (EventKind::Create(CreateKind::File), m),
            (EventKind::Create(CreateKind::Folder), m),
            (EventKind::Create(CreateKind::Other), m),
            (EventKind::Modify(ModifyKind::Any), m),
            (EventKind::Modify(ModifyKind::Other), m),
            (EventKind::Modify(ModifyKind::Data(DataChange::Any)), m),
            (EventKind::Modify(ModifyKind::Data(DataChange::Size)), m),
            (EventKind::Modify(ModifyKind::Data(DataChange::Content)), m),
            (EventKind::Modify(ModifyKind::Data(DataChange::Other)), m),
            (
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
                meta,
            ),
            (
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
                meta,
            ),
            (
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Permissions)),
                meta,
            ),
            (
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Other)),
                meta,
            ),
            (EventKind::Modify(ModifyKind::Name(RenameMode::Any)), r),
            (EventKind::Modify(ModifyKind::Name(RenameMode::From)), r),
            (EventKind::Modify(ModifyKind::Name(RenameMode::To)), r),
            (EventKind::Modify(ModifyKind::Name(RenameMode::Both)), r),
            (EventKind::Modify(ModifyKind::Name(RenameMode::Other)), r),
            (EventKind::Remove(RemoveKind::Any), r),
            (EventKind::Remove(RemoveKind::File), r),
            (EventKind::Remove(RemoveKind::Folder), r),
            (EventKind::Remove(RemoveKind::Other), r),
            (EventKind::Access(AccessKind::Any), None),
            (EventKind::Access(AccessKind::Read), None),
            (EventKind::Access(AccessKind::Open(AccessMode::Any)), None),
            (
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                None,
            ),
            (EventKind::Access(AccessKind::Other), None),
        ];
        for (kind, want) in cases {
            assert_eq!(map_notify_kind(&kind), want, "{kind:?}");
        }
    }
}
