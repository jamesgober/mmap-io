//! The public API, on real files.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use mmap_io_commit::{create, open, CommitFile, Error, Options};

fn journal(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".commit-journal");
    p.into()
}

/// Copies both files while they are open: what a killed process leaves.
fn copy_as_after_a_crash(path: &Path, to: &Path) {
    // The data file as if no page had been written back.
    let len = std::fs::metadata(path).unwrap().len();
    std::fs::write(to, vec![0; len as usize]).unwrap();
    std::fs::copy(journal(path), journal(to)).unwrap();
}

#[test]
fn commits_are_there_after_opening_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let file = create(&path, 10_000).unwrap();
    let answer = file
        .commit(|tx| {
            tx.write_at(0, b"head")?;
            tx.write_at(9_996, b"tail")?;
            Ok(42)
        })
        .unwrap();
    assert_eq!(answer, 42);
    file.close().unwrap();

    // Closed: the data file has everything and the journal is not needed.
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!((&bytes[..4], &bytes[9_996..]), (&b"head"[..], &b"tail"[..]));
    std::fs::remove_file(journal(&path)).unwrap();
    let file = open(&path).unwrap();
    assert_eq!(&file.read(9_996, 4).unwrap()[..], b"tail");
}

#[test]
fn opening_applies_the_journal_when_the_data_file_missed_everything() {
    let dir = tempfile::tempdir().unwrap();
    let (path, copy) = (dir.path().join("a"), dir.path().join("b"));
    let file = create(&path, 1 << 16).unwrap();
    for i in 0..50u64 {
        file.commit(|tx| {
            tx.write_at(i * 8, &i.to_le_bytes())?;
            tx.write_at(40_000 + i * 8, &i.to_le_bytes())
        })
        .unwrap();
    }
    copy_as_after_a_crash(&path, &copy);
    let restored = open(&copy).unwrap();
    assert_eq!(
        restored.read(0, 1 << 16).unwrap()[..],
        file.read(0, 1 << 16).unwrap()[..]
    );
}

#[test]
fn a_failed_or_panicking_closure_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let file = create(dir.path().join("a"), 4096).unwrap();
    let result: Result<(), _> = file.commit(|tx| {
        tx.write_at(0, b"no")?;
        tx.write_at(4095, b"past the end")
    });
    assert!(matches!(
        result,
        Err(Error::OutOfBounds {
            offset: 4095,
            len: 12,
            total: 4096
        })
    ));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        file.commit(|tx| {
            tx.write_at(0, b"no").unwrap();
            if true {
                panic!("in the closure");
            }
            Ok(())
        })
    }));
    assert!(panicked.is_err());
    assert_eq!(&file.read(0, 2).unwrap()[..], [0, 0]);
    // And the file still takes commits.
    file.commit(|tx| tx.write_at(0, b"yes")).unwrap();
    assert_eq!(&file.read(0, 3).unwrap()[..], b"yes");
}

#[test]
fn a_transaction_reads_its_own_writes() {
    let dir = tempfile::tempdir().unwrap();
    let file = create(dir.path().join("a"), 4096).unwrap();
    file.commit(|tx| tx.write_at(0, b"0123456789")).unwrap();
    file.commit(|tx| {
        tx.write_at(2, b"abc")?;
        tx.write_at(4, b"XY")?;
        let mut all = [0; 10];
        tx.read_into(0, &mut all)?;
        assert_eq!(&all, b"01abXY6789");
        let mut part = [0; 2];
        tx.read_into(3, &mut part)?;
        assert_eq!(&part, b"bX");
        assert!(tx.read_into(u64::MAX, &mut part).is_err());
        // Others do not see them yet.
        assert_eq!(&file.read(0, 10)?[..], b"0123456789");
        Ok(())
    })
    .unwrap();
    assert_eq!(&file.read(0, 10).unwrap()[..], b"01abXY6789");
}

#[test]
fn only_one_handle_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let first = create(&path, 4096).unwrap();
    first.commit(|tx| tx.write_at(0, b"kept")).unwrap();
    assert!(matches!(open(&path), Err(Error::InUse)));
    first.commit(|tx| tx.write_at(4, b"too")).unwrap();
    drop(first);
    assert_eq!(&open(&path).unwrap().read(0, 7).unwrap()[..], b"kepttoo");
}

#[test]
fn calls_that_would_wait_for_themselves_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let file = create(dir.path().join("a"), 4096).unwrap();
    let other = create(dir.path().join("b"), 4096).unwrap();
    let dead = |r: Result<(), Error>| assert!(matches!(r, Err(Error::WouldDeadlock)), "{r:?}");

    let view = file.read(0, 8).unwrap();
    dead(file.commit(|tx| tx.write_at(0, b"x")));
    dead(file.grow_to(8192));
    dead(file.checkpoint());
    // A view of one file does not stop commits to another.
    other.commit(|tx| tx.write_at(0, &view)).unwrap();
    drop(view);

    dead(file.commit(|_| file.commit(|tx| tx.write_at(0, b"x"))));
    // A view that leaves the closure.
    let kept = file.commit(|tx| {
        tx.write_at(0, b"x")?;
        file.read(0, 1)
    });
    assert!(matches!(kept, Err(Error::WouldDeadlock)));
    drop(kept);
    assert_eq!(&file.read(0, 1).unwrap()[..], [0]);
    file.commit(|tx| tx.write_at(0, b"x")).unwrap();
}

#[test]
fn growing_keeps_old_and_new_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (path, copy) = (dir.path().join("a"), dir.path().join("b"));
    let file = create(&path, 100).unwrap();
    file.commit(|tx| tx.write_at(96, b"last")).unwrap();
    file.grow_to(100_000).unwrap();
    file.grow_to(50).unwrap(); // shorter: nothing happens
    assert_eq!(file.len(), 100_000);
    assert_eq!(&file.read(96, 6).unwrap()[..], b"last\0\0");
    file.commit(|tx| tx.write_at(99_990, b"new")).unwrap();
    copy_as_after_a_crash(&path, &copy);
    let restored = open(&copy).unwrap();
    assert_eq!(&restored.read(99_990, 3).unwrap()[..], b"new");
    drop(restored);

    // The journal of a longer file does not touch a shorter one.
    copy_as_after_a_crash(&path, &copy);
    std::fs::write(&copy, b"short").unwrap();
    assert!(matches!(
        open(&copy),
        Err(Error::WrongDataFile {
            expected: 100_000,
            found: 5
        })
    ));
    assert_eq!(std::fs::read(&copy).unwrap(), b"short");
}

#[test]
fn create_never_replaces_anything() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let exists = |r: Result<CommitFile, Error>| match r {
        Err(Error::Io(e)) => assert_eq!(e.kind(), ErrorKind::AlreadyExists),
        other => panic!("{other:?}"),
    };
    std::fs::write(&path, b"mine").unwrap();
    exists(create(&path, 4096));
    assert_eq!(std::fs::read(&path).unwrap(), b"mine");
    std::fs::remove_file(&path).unwrap();
    std::fs::write(journal(&path), b"left over").unwrap();
    exists(create(&path, 4096));
    assert!(!path.exists());
    assert_eq!(std::fs::read(journal(&path)).unwrap(), b"left over");

    let path = dir.path().join("b");
    assert!(create(&path, 0).is_err());
    assert!(!path.exists());
    assert!(open(&path).is_err());
    std::fs::write(&path, b"").unwrap();
    assert!(open(&path).is_err());
    assert!(!journal(&path).exists());
}

#[test]
fn a_small_journal_and_large_commits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let file = Options::new()
        .journal_capacity(1)
        .create(&path, 3 << 20)
        .unwrap();
    let before = std::fs::metadata(file.journal_path()).unwrap().len();
    assert_eq!(before, 3 * 4096);
    for i in 1..=5u8 {
        file.commit(|tx| tx.write_at(0, &vec![i; 2 << 20])).unwrap();
        file.commit(|tx| tx.write_at(2 << 20, &[i])).unwrap();
    }
    file.commit(|_| Ok(())).unwrap(); // empty
    assert!(std::fs::metadata(file.journal_path()).unwrap().len() > 2 << 20);
    drop(file);
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes[..(2 << 20) + 1].iter().all(|&b| b == 5));
}

/// Commits write one number to two places; a view that covers both must
/// never see two different numbers.
#[test]
fn readers_never_see_half_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let file = create(dir.path().join("a"), 1 << 20).unwrap();
    let done = AtomicBool::new(false);
    let number = |v: &[u8]| u64::from_le_bytes(v[..8].try_into().unwrap());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let mut last = 0;
                while !done.load(Ordering::Relaxed) {
                    let view = file.read(0, 1 << 20).unwrap();
                    let (a, b) = (number(&view), number(&view[(1 << 20) - 8..]));
                    assert_eq!(a, b);
                    assert!(a >= last);
                    last = a;
                }
            });
        }
        let writers: Vec<_> = (0..2)
            .map(|_| {
                s.spawn(|| {
                    for _ in 0..100 {
                        file.commit(|tx| {
                            let mut n = [0; 8];
                            tx.read_into(0, &mut n)?;
                            let next = (u64::from_le_bytes(n) + 1).to_le_bytes();
                            tx.write_at(0, &next)?;
                            tx.write_at((1 << 20) - 8, &next)
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        let results: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
        done.store(true, Ordering::Relaxed);
        assert!(results.iter().all(Result::is_ok));
    });
    // No increment got lost between the two writers.
    assert_eq!(number(&file.read(0, 8).unwrap()), 200);
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_uses_the_journal_of_the_real_file() {
    let dir = tempfile::tempdir().unwrap();
    let (path, link) = (dir.path().join("a"), dir.path().join("link"));
    create(&path, 4096).unwrap();
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let file = open(&link).unwrap();
    assert!(matches!(open(&path), Err(Error::InUse)));
    assert_eq!(file.journal_path(), journal(&path.canonicalize().unwrap()));
}

/// A commit in another thread waits for the first view. Taking a second one
/// meanwhile must not wait for that commit, or both wait forever.
#[test]
fn a_second_view_does_not_wait_for_a_waiting_commit() {
    let dir = tempfile::tempdir().unwrap();
    let file = std::sync::Arc::new(create(dir.path().join("a"), 4096).unwrap());
    let first = file.read(0, 8).unwrap();
    let writer = {
        let file = file.clone();
        std::thread::spawn(move || file.commit(|tx| tx.write_at(0, b"x")))
    };
    // Long enough for the commit to reach the point where it waits.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let (tx, rx) = std::sync::mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        if rx.recv_timeout(std::time::Duration::from_secs(20)).is_err() {
            eprintln!("deadlock: a second view waits for the commit");
            std::process::exit(101);
        }
    });
    let second = file.read(0, 8).unwrap();
    let mut copy = [0; 8];
    file.read_into(0, &mut copy).unwrap();
    assert_eq!((&second[..], &first[..]), (&[0; 8][..], &copy[..]));
    drop((first, second));
    writer.join().unwrap().unwrap();
    tx.send(()).unwrap();
    watchdog.join().unwrap();
    assert_eq!(&file.read(0, 1).unwrap()[..], b"x");
}
