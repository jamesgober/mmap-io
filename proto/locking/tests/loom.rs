//! Exhaustive interleaving models of the lock protocols (D1 step 3).
//!
//! Run: `RUSTFLAGS="--cfg loom" cargo test --release --test loom`
//! (`LOOM_MAX_PREEMPTIONS=3` for the three-thread models).
//!
//! Each model guards one `loom::cell::UnsafeCell` with the lock under
//! test. Loom reports any interleaving in which a write and another
//! access to the cell overlap, so a model passes only if the lock's
//! handshake excludes them in every order the memory model allows.

#![cfg(loom)]

use loom::cell::UnsafeCell;
use loom::sync::Arc;
use loom::thread;

use mmap_io_proto_locking::{Bravo, GroupedSlots, NoLock, RangeLock, Slots, Stripes, STRIPE_SHIFT};

const LEN: usize = 4 << STRIPE_SHIFT;
const STRIPE: usize = 1 << STRIPE_SHIFT;

fn reader_vs_writer<L: RangeLock + 'static>(read_at: usize, read_len: usize, write_at: usize) {
    loom::model(move || {
        let lock = Arc::new(L::new(LEN));
        let cell = Arc::new(UnsafeCell::new(0u64));
        let (l2, c2) = (lock.clone(), cell.clone());
        let reader = thread::spawn(move || {
            let g = l2.read(read_at, read_len);
            // SAFETY: loom checks that no write overlaps this read.
            let v = c2.with(|p| unsafe { *p });
            drop(g);
            v
        });
        {
            let g = lock.write(write_at, 8);
            cell.with_mut(|p| unsafe { *p += 1 });
            drop(g);
        }
        let v = reader.join().unwrap();
        assert!(v <= 1);
    });
}

#[test]
fn slots_reader_and_writer_of_one_stripe() {
    reader_vs_writer::<Slots>(0, 8, 0);
}

#[test]
fn slots_reader_straddling_two_stripes_and_writer_of_the_second() {
    reader_vs_writer::<Slots>(STRIPE - 4, 8, STRIPE);
}

#[test]
fn stripes_reader_and_writer_of_one_stripe() {
    reader_vs_writer::<Stripes>(0, 8, 0);
}

#[test]
fn stripes_reader_straddling_two_stripes_and_writer_of_the_second() {
    reader_vs_writer::<Stripes>(STRIPE - 4, 8, STRIPE);
}

/// Two writers of the same stripe never overlap.
fn writer_vs_writer<L: RangeLock + 'static>() {
    loom::model(|| {
        let lock = Arc::new(L::new(LEN));
        let cell = Arc::new(UnsafeCell::new(0u64));
        let (l2, c2) = (lock.clone(), cell.clone());
        let other = thread::spawn(move || {
            let g = l2.write(0, 8);
            c2.with_mut(|p| unsafe { *p += 1 });
            drop(g);
        });
        {
            let g = lock.write(8, 8);
            cell.with_mut(|p| unsafe { *p += 1 });
            drop(g);
        }
        other.join().unwrap();
        assert_eq!(cell.with(|p| unsafe { *p }), 2);
    });
}

#[test]
fn slots_two_writers() {
    writer_vs_writer::<Slots>();
}

#[test]
fn stripes_two_writers() {
    writer_vs_writer::<Stripes>();
}

/// Two readers (one may take the slow path) and a writer.
fn two_readers_and_a_writer<L: RangeLock + 'static>(warm: bool) {
    loom::model(move || {
        let lock = Arc::new(L::new(LEN));
        if warm {
            drop(lock.read(0, 8));
        }
        let cell = Arc::new(UnsafeCell::new(0u64));
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let (l, c) = (lock.clone(), cell.clone());
                thread::spawn(move || {
                    let g = l.read(0, 8);
                    let v = c.with(|p| unsafe { *p });
                    drop(g);
                    v
                })
            })
            .collect();
        {
            let g = lock.write(0, 8);
            cell.with_mut(|p| unsafe { *p += 1 });
            drop(g);
        }
        for r in readers {
            assert!(r.join().unwrap() <= 1);
        }
    });
}

#[test]
fn slots_two_readers_and_a_writer() {
    two_readers_and_a_writer::<Slots>(false);
}

/// With the bias on first, so both readers may be on the fast path.
#[test]
fn bravo_two_readers_and_a_writer() {
    two_readers_and_a_writer::<Bravo>(true);
}

#[test]
fn grouped_reader_and_writer_of_one_stripe() {
    reader_vs_writer::<GroupedSlots>(0, 8, 0);
}

#[test]
fn grouped_reader_straddling_two_stripes_and_writer_of_the_second() {
    reader_vs_writer::<GroupedSlots>(STRIPE - 4, 8, STRIPE);
}

/// The writer's range covers stripes of both groups; the reader sits in
/// the second group.
#[test]
fn grouped_writer_spanning_groups_and_reader_of_one() {
    reader_vs_writer::<GroupedSlots>(STRIPE + 8, 8, STRIPE - 4);
}

#[test]
fn grouped_two_writers() {
    writer_vs_writer::<GroupedSlots>();
}

#[test]
fn bravo_reader_and_writer_of_one_stripe() {
    reader_vs_writer::<Bravo>(0, 8, 0);
}

#[test]
fn bravo_reader_straddling_two_stripes_and_writer_of_the_second() {
    reader_vs_writer::<Bravo>(STRIPE - 4, 8, STRIPE);
}

#[test]
fn bravo_two_writers() {
    writer_vs_writer::<Bravo>();
}

/// A slow read first (enables the bias), then a fast reader races a
/// writer: covers revocation after the bias has been re-enabled.
#[test]
fn bravo_bias_reenabled_then_revoked() {
    loom::model(|| {
        let lock = Arc::new(Bravo::new(LEN));
        let cell = Arc::new(UnsafeCell::new(0u64));
        drop(lock.read(0, 8)); // slow path: turns B on
        let (l2, c2) = (lock.clone(), cell.clone());
        let reader = thread::spawn(move || {
            let g = l2.read(0, 8);
            let v = c2.with(|p| unsafe { *p });
            drop(g);
            v
        });
        {
            let g = lock.write(0, 8);
            cell.with_mut(|p| unsafe { *p += 1 });
            drop(g);
        }
        assert!(reader.join().unwrap() <= 1);
    });
}

/// After one writer revoked the bias, a second writer must not need a
/// scan: a reader racing it still never overlaps.
#[test]
fn bravo_second_writer_after_revocation() {
    loom::model(|| {
        let lock = Arc::new(Bravo::new(LEN));
        let cell = Arc::new(UnsafeCell::new(0u64));
        drop(lock.read(0, 8)); // B on
        drop(lock.write(0, 8)); // revoked
        let (l2, c2) = (lock.clone(), cell.clone());
        let reader = thread::spawn(move || {
            let g = l2.read(0, 8);
            let v = c2.with(|p| unsafe { *p });
            drop(g);
            v
        });
        {
            let g = lock.write(0, 8);
            cell.with_mut(|p| unsafe { *p += 1 });
            drop(g);
        }
        assert!(reader.join().unwrap() <= 1);
    });
}

/// The models can fail: with no lock, loom must report the overlap.
#[test]
#[should_panic(expected = "Causality violation")]
fn the_models_catch_a_missing_lock() {
    reader_vs_writer::<NoLock>(0, 8, 0);
}
