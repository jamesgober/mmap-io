//! Power cuts in memory, on the same `Journal` the crate ships.
//!
//! After a cut, each 512-byte sector of the data file holds any version it
//! had since the last sync: the OS writes changed pages back when it likes
//! and in any order. Journal bytes that were synced are there; each later
//! journal write is there, missing, or there in part, sector by sector.
//!
//! A simulator that never fails proves nothing, so three tests take one
//! safety step away each and expect lost or half-applied commits.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

use crate::error::Error;
use crate::journal::{Journal, Storage, Writes, BLOCK, RECORDS, RECORD_HEADER};

const SECTOR: usize = 512;
const DATA: usize = 64 << 10;
/// Room for a few commits only, so that the journal is reused often.
const JOURNAL: u64 = RECORDS + 5 * BLOCK;
const COMMITS: u64 = 40;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
}

/// The safety step a test takes away.
#[derive(Clone, Copy, PartialEq)]
enum Broken {
    Nothing,
    JournalSync,
    DataSync,
}

/// Unwinds out of the code under test: the power cut.
struct Cut;

struct Sim {
    broken: Broken,
    steps: Cell<usize>,
    data: RefCell<Vec<u8>>,
    /// Older versions of each sector since the last data sync.
    older: RefCell<HashMap<usize, Vec<Vec<u8>>>>,
    synced: RefCell<Vec<u8>>,
    pending: RefCell<Vec<(usize, Vec<u8>)>>,
    fail: Cell<Option<&'static str>>,
}

impl Sim {
    fn new(data: Vec<u8>, journal: Vec<u8>, broken: Broken) -> Self {
        Self {
            broken,
            steps: Cell::new(usize::MAX),
            data: RefCell::new(data),
            older: RefCell::default(),
            synced: RefCell::new(journal),
            pending: RefCell::default(),
            fail: Cell::new(None),
        }
    }

    fn step(&self) {
        match self.steps.get() {
            0 => resume_unwind(Box::new(Cut)),
            n => self.steps.set(n - 1),
        }
    }

    fn may_fail(&self, what: &str) -> io::Result<()> {
        if self.fail.get() == Some(what) {
            return Err(io::Error::other("simulated"));
        }
        Ok(())
    }

    /// One disk the cut could leave.
    fn after_cut(&self, rng: &mut Rng) -> Self {
        let mut data = self.data.borrow().clone();
        for (sector, versions) in self.older.borrow().iter() {
            if let Some(old) = versions.get(rng.below(versions.len() + 1)) {
                data[sector * SECTOR..(sector + 1) * SECTOR].copy_from_slice(old);
            }
        }
        let mut journal = self.synced.borrow().clone();
        for (offset, bytes) in self.pending.borrow().iter() {
            let kept = rng.below(3);
            for (i, sector) in bytes.chunks(SECTOR).enumerate() {
                if kept == 0 || (kept == 1 && rng.below(2) == 0) {
                    put(&mut journal, offset + i * SECTOR, sector);
                }
            }
        }
        Self::new(data, journal, self.broken)
    }
}

fn put(to: &mut Vec<u8>, at: usize, bytes: &[u8]) {
    if to.len() < at + bytes.len() {
        to.resize(at + bytes.len(), 0);
    }
    to[at..at + bytes.len()].copy_from_slice(bytes);
}

impl Storage for Sim {
    fn journal_read(&self) -> io::Result<Vec<u8>> {
        let mut all = self.synced.borrow().clone();
        for (offset, bytes) in self.pending.borrow().iter() {
            put(&mut all, *offset, bytes);
        }
        Ok(all)
    }

    fn journal_write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.may_fail("journal_write")?;
        // The journal writes whole blocks, which the sector model relies on.
        assert!(offset % BLOCK == 0 && data.len() as u64 % BLOCK == 0);
        self.pending
            .borrow_mut()
            .push((offset as usize, data.to_vec()));
        self.step();
        Ok(())
    }

    fn journal_sync(&self) -> io::Result<()> {
        self.may_fail("journal_sync")?;
        self.step();
        if self.broken != Broken::JournalSync {
            let mut synced = self.synced.borrow_mut();
            for (offset, bytes) in self.pending.borrow_mut().drain(..) {
                put(&mut synced, offset, &bytes);
            }
        }
        self.step();
        Ok(())
    }

    fn data_len(&self) -> u64 {
        self.data.borrow().len() as u64
    }

    fn apply(&self, writes: Writes<'_>) -> io::Result<()> {
        for (offset, bytes) in writes {
            let (mut at, mut rest) = (offset as usize, bytes);
            while !rest.is_empty() {
                let sector = at / SECTOR;
                let n = rest.len().min((sector + 1) * SECTOR - at);
                let old = self.data.borrow()[sector * SECTOR..(sector + 1) * SECTOR].to_vec();
                self.older.borrow_mut().entry(sector).or_default().push(old);
                self.data.borrow_mut()[at..at + n].copy_from_slice(&rest[..n]);
                (at, rest) = (at + n, &rest[n..]);
                self.step();
            }
        }
        Ok(())
    }

    fn data_sync(&self) -> io::Result<()> {
        self.may_fail("data_sync")?;
        self.step();
        if self.broken != Broken::DataSync {
            self.older.borrow_mut().clear();
        }
        self.step();
        Ok(())
    }
}

/// Commit `i` stamps its number into three places far apart.
fn writes_of(i: u64) -> (Vec<u8>, [usize; 3]) {
    let shift = (i % 7) as usize * 1024;
    let stamp = i.to_le_bytes().repeat(96);
    (stamp, [shift, 20_000 + shift, 45_000 + shift])
}

fn record(i: u64) -> Vec<u8> {
    let (stamp, places) = writes_of(i);
    let mut buf = vec![0; RECORD_HEADER];
    for p in places {
        buf.extend((p as u64).to_le_bytes());
        buf.extend((stamp.len() as u64).to_le_bytes());
        buf.extend(&stamp);
    }
    buf
}

/// The data file after each number of commits.
fn states() -> Vec<Vec<u8>> {
    let mut all = vec![vec![0; DATA]];
    for i in 1..=COMMITS {
        let mut next = all[all.len() - 1].clone();
        let (stamp, places) = writes_of(i);
        for p in places {
            next[p..p + stamp.len()].copy_from_slice(&stamp);
        }
        all.push(next);
    }
    all
}

#[derive(Debug, Default, PartialEq)]
struct Outcome {
    lost: usize,
    half: usize,
    refused: usize,
    cuts_in_recovery: usize,
}

/// `cuts` cuts, spread over threads. The seeds are fixed, so every run is
/// the same.
fn run(cuts: usize, broken: Broken) -> Outcome {
    const PARTS: usize = 8;
    let parts: Vec<Outcome> = std::thread::scope(|s| {
        let threads: Vec<_> = (1..=PARTS as u64)
            .map(|i| s.spawn(move || run_part(cuts / PARTS, broken, i)))
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    parts.iter().fold(Outcome::default(), |a, b| Outcome {
        lost: a.lost + b.lost,
        half: a.half + b.half,
        refused: a.refused + b.refused,
        cuts_in_recovery: a.cuts_in_recovery + b.cuts_in_recovery,
    })
}

fn run_part(cuts: usize, broken: Broken, seed: u64) -> Outcome {
    let states = states();
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut out = Outcome::default();
    for _ in 0..cuts {
        let disk = Sim::new(vec![0; DATA], Vec::new(), broken);
        // Also cut inside `create`, which takes the first steps.
        disk.steps.set(rng.below(1000));
        let mut acknowledged = 0;
        let _cut = catch_unwind(AssertUnwindSafe(|| {
            let mut journal = Journal::create(&disk, JOURNAL).unwrap();
            for i in 1..=COMMITS {
                journal.commit(&disk, &mut record(i)).unwrap();
                acknowledged = i;
            }
        }));
        let second = disk.after_cut(&mut rng);
        second.steps.set(rng.below(80));
        let cut = catch_unwind(AssertUnwindSafe(|| {
            let _ = Journal::recover(&second, JOURNAL);
        }));
        out.cuts_in_recovery += usize::from(cut.is_err());
        let last = second.after_cut(&mut rng);
        if Journal::recover(&last, JOURNAL).is_err() {
            out.refused += 1;
            continue;
        }
        match states.iter().position(|s| *s == *last.data.borrow()) {
            None => out.half += 1,
            Some(n) if (n as u64) < acknowledged => out.lost += 1,
            Some(n) => assert!(n as u64 <= acknowledged + 1),
        }
    }
    out
}

#[test]
fn no_cut_loses_or_halves_a_commit() {
    let cuts = if cfg!(miri) { 8 } else { 20_000 };
    let out = run(cuts, Broken::Nothing);
    assert_eq!((out.lost, out.half, out.refused), (0, 0, 0), "{out:?}");
    assert!(out.cuts_in_recovery > cuts / 20, "{out:?}");
}

#[test]
#[cfg_attr(miri, ignore)]
fn without_the_journal_sync_commits_are_lost() {
    let out = run(2_000, Broken::JournalSync);
    assert!(out.lost + out.half + out.refused > 0, "{out:?}");
}

#[test]
#[cfg_attr(miri, ignore)]
fn without_the_data_sync_commits_are_half_applied() {
    let out = run(2_000, Broken::DataSync);
    assert!(out.half > 100, "{out:?}");
}

/// A journal with `n` commits, never emptied, over data that has none of
/// them: what a cut leaves when no page was written back.
fn journal_of(n: u64) -> (Sim, Vec<u8>) {
    let disk = Sim::new(vec![0; DATA], Vec::new(), Broken::Nothing);
    let mut journal = Journal::create(&disk, RECORDS + 64 * BLOCK).unwrap();
    for i in 1..=n {
        journal.commit(&disk, &mut record(i)).unwrap();
    }
    let bytes = disk.synced.borrow().clone();
    (disk, bytes)
}

/// The checksum: any flipped bit in the last record drops that commit whole.
#[test]
fn a_damaged_last_record_is_dropped_whole() {
    let states = states();
    let (_, good) = journal_of(3);
    let last = (RECORDS + 2 * BLOCK) as usize;
    let used = record(3).len();
    for at in (0..52).chain((RECORD_HEADER..used).step_by(97)) {
        let mut bytes = good.clone();
        bytes[last + at] ^= 0x10;
        let disk = Sim::new(vec![0; DATA], bytes, Broken::Nothing);
        Journal::recover(&disk, 0).unwrap();
        assert!(*disk.data.borrow() == states[2], "byte {at}");
    }
}

#[test]
fn damage_before_an_intact_commit_is_an_error_and_changes_nothing() {
    let (_, mut bytes) = journal_of(3);
    bytes[(RECORDS + BLOCK) as usize + 100] ^= 1;
    let disk = Sim::new(vec![0; DATA], bytes.clone(), Broken::Nothing);
    assert!(matches!(
        Journal::recover(&disk, 0),
        Err(Error::JournalDamaged(_))
    ));
    assert!(*disk.data.borrow() == vec![0; DATA]);
    assert!(disk.journal_read().unwrap() == bytes);
}

/// Losing the newest header must not silently fall back to the older one
/// and forget the commits written since.
#[test]
fn a_damaged_header_with_commits_after_it_is_an_error() {
    let disk = Sim::new(vec![0; DATA], Vec::new(), Broken::Nothing);
    let mut journal = Journal::create(&disk, JOURNAL).unwrap();
    journal.commit(&disk, &mut record(1)).unwrap();
    journal.checkpoint(&disk).unwrap(); // epoch 2, slot 0
    journal.commit(&disk, &mut record(2)).unwrap();
    disk.synced.borrow_mut()[10] ^= 1;
    assert!(matches!(
        Journal::recover(&disk, 0),
        Err(Error::JournalDamaged(_))
    ));
    // Both headers gone.
    disk.synced.borrow_mut()[BLOCK as usize + 10] ^= 1;
    assert!(matches!(
        Journal::recover(&disk, 0),
        Err(Error::JournalDamaged(_))
    ));
}

#[test]
fn a_file_that_is_not_a_journal_is_left_alone() {
    let text = b"somebody else's file".repeat(1000);
    let disk = Sim::new(vec![0; DATA], text.clone(), Broken::Nothing);
    assert!(matches!(
        Journal::recover(&disk, JOURNAL),
        Err(Error::JournalDamaged(_))
    ));
    assert!(disk.journal_read().unwrap() == text);
}

#[test]
fn a_shorter_data_file_is_refused() {
    let (_, bytes) = journal_of(1);
    let disk = Sim::new(vec![7; 512], bytes, Broken::Nothing);
    assert!(matches!(
        Journal::recover(&disk, 0),
        Err(Error::WrongDataFile {
            expected: 65_536,
            found: 512
        })
    ));
    assert!(*disk.data.borrow() == vec![7; 512]);
}

/// The first failed write stops everything, also when the disk is fine again.
#[test]
fn a_failed_write_stops_all_later_commits() {
    for step in ["journal_write", "journal_sync", "data_sync"] {
        let disk = Sim::new(vec![0; DATA], Vec::new(), Broken::Nothing);
        let mut journal = Journal::create(&disk, JOURNAL).unwrap();
        let mut acknowledged = 0;
        disk.fail.set(Some(step));
        for i in 1..=20 {
            match journal.commit(&disk, &mut record(i)) {
                Ok(()) => acknowledged = i,
                Err(e) => {
                    assert!(matches!(e, Error::Stopped(_)), "{e}");
                    break;
                }
            }
        }
        assert!(acknowledged < 20, "{step} was never reached");
        disk.fail.set(None);
        let again = journal.commit(&disk, &mut record(21));
        assert!(matches!(again, Err(Error::Stopped(_))));
        let again = journal.checkpoint(&disk);
        assert!(matches!(again, Err(Error::Stopped(_))));
        // Whatever the cut leaves has every acknowledged commit.
        let states = states();
        for seed in 1..if cfg!(miri) { 3 } else { 200 } {
            let left = disk.after_cut(&mut Rng(seed));
            Journal::recover(&left, 0).unwrap();
            let at = states.iter().position(|s| *s == *left.data.borrow());
            let at = at.expect("a half-applied commit") as u64;
            assert!(at == acknowledged || at == acknowledged + 1);
        }
    }
}

/// A full disk while the journal grows for one large commit is not fatal.
#[test]
fn a_commit_larger_than_the_journal_makes_it_grow() {
    let disk = Sim::new(vec![0; DATA], Vec::new(), Broken::Nothing);
    let mut journal = Journal::create(&disk, 0).unwrap();
    let mut big = vec![0; RECORD_HEADER];
    big.extend(0u64.to_le_bytes());
    big.extend(60_000u64.to_le_bytes());
    big.extend(vec![9; 60_000]);
    disk.fail.set(Some("journal_write"));
    let full = journal.commit(&disk, &mut big.clone());
    assert!(matches!(full, Err(Error::Io(_))), "{full:?}");
    disk.fail.set(None);
    journal.commit(&disk, &mut record(1)).unwrap();
    journal.commit(&disk, &mut big).unwrap();
    let left = Sim::new(vec![0; DATA], disk.synced.borrow().clone(), Broken::Nothing);
    Journal::recover(&left, 0).unwrap();
    assert!(left.data.borrow()[..60_000].iter().all(|&b| b == 9));
}

/// A journal cut short by somebody else has lost commits: say so.
#[test]
fn a_journal_that_was_cut_short_is_an_error() {
    let (_, bytes) = journal_of(3);
    for len in [
        BLOCK as usize + 100,
        RECORDS as usize,
        (RECORDS + BLOCK) as usize,
        bytes.len() - 1,
    ] {
        let disk = Sim::new(vec![0; DATA], bytes[..len].to_vec(), Broken::Nothing);
        let result = Journal::recover(&disk, JOURNAL);
        assert!(
            matches!(result, Err(Error::JournalDamaged(_))),
            "length {len}"
        );
        assert!(*disk.data.borrow() == vec![0; DATA]);
    }
}
