//! The redo journal.
//!
//! A commit is written to the journal and synced before the data file
//! changes. If the machine stops in between, opening the file applies the
//! journal again.
//!
//! ```text
//! 0       header slot 0 (used by even epochs)
//! 4096    header slot 1 (used by odd epochs)
//! 8192    records, each starting on a multiple of 4096
//! ```
//!
//! An epoch is one filling of the journal. When it is full, the data file is
//! synced and only then a header with the next epoch is written, which makes
//! every older record invalid. The newest header is always in the slot the
//! previous one is not in, so a torn header write leaves the old one intact.
//!
//! Records start on their own 4096-byte block: writing one never rewrites a
//! block that holds an acknowledged commit.

use std::io;

use crate::crc::crc32c;
use crate::error::{Error, Result};

pub(crate) const BLOCK: u64 = 4096;
pub(crate) const RECORDS: u64 = 2 * BLOCK;
pub(crate) const RECORD_HEADER: usize = 64;
/// In front of each write inside a record: offset and length.
pub(crate) const WRITE_HEADER: usize = 16;

const HEADER_MAGIC: [u8; 8] = *b"MMIOCJ01";
const RECORD_MAGIC: [u8; 8] = *b"MMIOCR01";
const HEADER_LEN: usize = 36;

/// The two files, as the journal needs them. The simulator in `sim.rs`
/// implements it too.
pub(crate) trait Storage {
    fn journal_read(&self) -> io::Result<Vec<u8>>;
    fn journal_write(&self, offset: u64, data: &[u8]) -> io::Result<()>;
    fn journal_sync(&self) -> io::Result<()>;
    fn data_len(&self) -> u64;
    /// Copies every write of the record into the data file. Readers see all
    /// of them or none.
    fn apply(&self, writes: Writes<'_>) -> io::Result<()>;
    /// Returns when everything applied so far is on the device.
    fn data_sync(&self) -> io::Result<()>;
}

/// The writes of one record, in order.
#[derive(Clone, Copy)]
pub(crate) struct Writes<'a>(pub(crate) &'a [u8]);

impl<'a> Iterator for Writes<'a> {
    type Item = (u64, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let offset = u64_at(self.0, 0)?;
        let len = usize::try_from(u64_at(self.0, 8)?).ok()?;
        let rest = &self.0[WRITE_HEADER..];
        let data = rest.get(..len)?;
        self.0 = &rest[len..];
        Some((offset, data))
    }
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    let bytes = b.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    let bytes = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn round_up(n: u64) -> u64 {
    n.div_ceil(BLOCK) * BLOCK
}

/// A number no earlier filling of any journal used, so that bytes left over
/// from one, or journal bytes stored as user data, never pass as a record.
fn new_salt() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    if let Ok(t) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        h.write_u128(t.as_nanos());
    }
    h.finish()
}

#[derive(Clone, Copy)]
struct Header {
    epoch: u64,
    salt: u64,
    /// Length of the journal file when the header was written. It only ever
    /// grows, so a shorter file has lost something.
    capacity: u64,
}

impl Header {
    fn slot(self) -> u64 {
        (self.epoch % 2) * BLOCK
    }

    fn encode(self) -> [u8; BLOCK as usize] {
        let mut b = [0u8; BLOCK as usize];
        b[..8].copy_from_slice(&HEADER_MAGIC);
        b[8..16].copy_from_slice(&self.epoch.to_le_bytes());
        b[16..24].copy_from_slice(&self.salt.to_le_bytes());
        b[24..32].copy_from_slice(&self.capacity.to_le_bytes());
        let crc = crc32c(&[&b[..32]]);
        b[32..HEADER_LEN].copy_from_slice(&crc.to_le_bytes());
        b
    }

    fn decode(journal: &[u8], slot: u64) -> Option<Self> {
        let at = (slot * BLOCK) as usize;
        let b = journal.get(at..at + HEADER_LEN)?;
        let me = Self {
            epoch: u64_at(b, 8)?,
            salt: u64_at(b, 16)?,
            capacity: u64_at(b, 24)?,
        };
        let ok =
            b[..8] == HEADER_MAGIC && u32_at(b, 32)? == crc32c(&[&b[..32]]) && me.epoch % 2 == slot;
        ok.then_some(me)
    }
}

/// A record that passed its checksum.
struct Record<'a> {
    epoch: u64,
    salt: u64,
    seq: u64,
    data_len: u64,
    /// Bytes in the journal, padding included.
    size: u64,
    writes: Writes<'a>,
}

impl<'a> Record<'a> {
    // magic 0, epoch 8, salt 16, seq 24, data length 32, body length 40,
    // checksum 48 of everything before it and the body.
    fn seal(buf: &mut Vec<u8>, h: Header, seq: u64, data_len: u64) {
        let body = (buf.len() - RECORD_HEADER) as u64;
        buf[..8].copy_from_slice(&RECORD_MAGIC);
        for (i, v) in [h.epoch, h.salt, seq, data_len, body].iter().enumerate() {
            buf[8 + i * 8..16 + i * 8].copy_from_slice(&v.to_le_bytes());
        }
        let crc = crc32c(&[&buf[..48], &buf[RECORD_HEADER..]]);
        buf[48..52].copy_from_slice(&crc.to_le_bytes());
        // Whole blocks: the page cache then never has to read one first.
        buf.resize(round_up(buf.len() as u64) as usize, 0);
    }

    fn decode(journal: &'a [u8], at: u64) -> Option<Self> {
        let b = journal.get(usize::try_from(at).ok()?..)?;
        if b.len() < RECORD_HEADER || b[..8] != RECORD_MAGIC {
            return None;
        }
        let len = usize::try_from(u64_at(b, 40)?).ok()?;
        let body = b.get(RECORD_HEADER..RECORD_HEADER.checked_add(len)?)?;
        if u32_at(b, 48)? != crc32c(&[&b[..48], body]) {
            return None;
        }
        Some(Self {
            epoch: u64_at(b, 8)?,
            salt: u64_at(b, 16)?,
            seq: u64_at(b, 24)?,
            data_len: u64_at(b, 32)?,
            size: round_up((RECORD_HEADER + len) as u64),
            writes: Writes(body),
        })
    }
}

pub(crate) struct Journal {
    header: Header,
    seq: u64,
    tail: u64,
    capacity: u64,
    stopped: Option<String>,
}

impl Journal {
    /// Turns an empty file into a journal.
    pub(crate) fn create(s: &impl Storage, capacity: u64) -> io::Result<Self> {
        let capacity = round_up(capacity).max(RECORDS + BLOCK);
        write_zeros(s, 0, capacity)?;
        s.journal_sync()?;
        let header = Header {
            epoch: 1,
            salt: new_salt(),
            capacity,
        };
        s.journal_write(header.slot(), &header.encode())?;
        s.journal_sync()?;
        Ok(Self::at_start(header, capacity))
    }

    fn at_start(header: Header, capacity: u64) -> Self {
        Self {
            header,
            seq: 0,
            tail: RECORDS,
            capacity,
            stopped: None,
        }
    }

    /// Applies every finished commit the journal still holds.
    pub(crate) fn recover(s: &impl Storage, capacity: u64) -> Result<Self> {
        let bytes = s.journal_read()?;
        let newest = match (Header::decode(&bytes, 0), Header::decode(&bytes, 1)) {
            (Some(a), Some(b)) => Some(if a.epoch > b.epoch { a } else { b }),
            (a, b) => a.or(b),
        };
        let Some(header) = newest else {
            // `create` was cut off before its header was on disk: nothing
            // was ever committed. It leaves zeros outside the first slot.
            let slot = BLOCK as usize..(2 * BLOCK as usize).min(bytes.len());
            let zero = |b: &[u8]| b.iter().all(|&x| x == 0);
            let head = &bytes[..slot.start.min(bytes.len())];
            if zero(head) && zero(bytes.get(slot.end..).unwrap_or(&[])) {
                return Ok(Self::create(s, capacity)?);
            }
            return Err(Error::JournalDamaged("no valid header".into()));
        };
        if (bytes.len() as u64) < header.capacity {
            return Err(Error::JournalDamaged(format!(
                "it was cut from {} to {} bytes",
                header.capacity,
                bytes.len()
            )));
        }
        let capacity = bytes.len() as u64 / BLOCK * BLOCK;

        // Read everything before changing anything, so that an error leaves
        // both files as they were.
        let mut me = Self::at_start(header, capacity);
        let mut found = Vec::new();
        while let Some(r) = Record::decode(&bytes, me.tail) {
            if r.epoch != header.epoch || r.salt != header.salt || r.seq != me.seq {
                break;
            }
            me.tail += r.size;
            me.seq += 1;
            found.push(r);
        }
        me.check_the_rest(&bytes)?;
        let have = s.data_len();
        if let Some(expected) = found.iter().map(|r| r.data_len).max() {
            if expected > have {
                return Err(Error::WrongDataFile {
                    expected,
                    found: have,
                });
            }
        }
        if !found.is_empty() {
            for r in &found {
                s.apply(r.writes)?;
            }
            me.next_epoch(s)?;
        }
        Ok(me)
    }

    /// A power cut can only damage the record that was being written, which
    /// is the last one. A valid later record, or a record of the epoch after
    /// this header, means that an acknowledged commit was damaged since.
    fn check_the_rest(&self, bytes: &[u8]) -> Result<()> {
        let mut at = self.tail;
        while at < self.capacity {
            if let Some(r) = Record::decode(bytes, at) {
                if r.epoch == self.header.epoch && r.salt == self.header.salt && r.seq > self.seq {
                    return Err(Error::JournalDamaged(format!(
                        "commit {} is unreadable and commit {} after it is intact",
                        self.seq, r.seq
                    )));
                }
                if r.epoch > self.header.epoch {
                    return Err(Error::JournalDamaged(format!(
                        "the header of epoch {} is unreadable and has commits",
                        r.epoch
                    )));
                }
            }
            at += BLOCK;
        }
        Ok(())
    }

    /// Fails if an earlier write to disk failed.
    pub(crate) fn check(&self) -> Result<()> {
        match &self.stopped {
            None => Ok(()),
            Some(why) => Err(Error::Stopped(why.clone())),
        }
    }

    /// Remembers a failure after which the state on disk is not known.
    pub(crate) fn stop<T>(&mut self, what: &str, result: io::Result<T>) -> Result<T> {
        result.map_err(|e| {
            let why = format!("{what}: {e}");
            self.stopped = Some(why.clone());
            Error::Stopped(why)
        })
    }

    /// Commits the writes encoded in `buf` after `RECORD_HEADER` free bytes.
    pub(crate) fn commit(&mut self, s: &impl Storage, buf: &mut Vec<u8>) -> Result<()> {
        self.check()?;
        let body = RECORD_HEADER..buf.len();
        let size = round_up(buf.len() as u64);
        if size > self.capacity - self.tail {
            self.checkpoint(s)?;
            self.make_room(s, size)?;
        }
        Record::seal(buf, self.header, self.seq, s.data_len());
        let written = s.journal_write(self.tail, buf);
        self.stop("writing the journal", written)?;
        // After this line the commit survives a power cut.
        let synced = s.journal_sync();
        self.stop("syncing the journal", synced)?;
        self.tail += size;
        self.seq += 1;
        let applied = s.apply(Writes(&buf[body]));
        self.stop("changing the data file", applied)
    }

    /// Makes the journal longer if a record does not fit an empty one.
    /// Failing here (a full disk) changes nothing that was committed.
    fn make_room(&mut self, s: &impl Storage, size: u64) -> Result<()> {
        let needed = RECORDS + size;
        if needed > self.capacity {
            write_zeros(s, self.capacity, needed)?;
            s.journal_sync()?;
            self.capacity = needed;
        }
        Ok(())
    }

    /// Puts every commit into the data file for good and empties the journal.
    pub(crate) fn checkpoint(&mut self, s: &impl Storage) -> Result<()> {
        self.check()?;
        if self.tail == RECORDS {
            return Ok(());
        }
        let done = self.next_epoch(s);
        self.stop("emptying the journal", done)
    }

    fn next_epoch(&mut self, s: &impl Storage) -> io::Result<()> {
        // The order is the point: the journal may only be reused when the
        // data file no longer needs it.
        s.data_sync()?;
        let header = Header {
            epoch: self.header.epoch + 1,
            salt: new_salt(),
            capacity: self.capacity,
        };
        s.journal_write(header.slot(), &header.encode())?;
        s.journal_sync()?;
        *self = Self::at_start(header, self.capacity);
        Ok(())
    }
}

/// Real zeros instead of a hole: the disk space is then reserved, and later
/// writes need no change to the file's metadata.
fn write_zeros(s: &impl Storage, from: u64, to: u64) -> io::Result<()> {
    let zeros = vec![0u8; 256 * 1024];
    let mut at = from;
    while at < to {
        let n = (to - at).min(zeros.len() as u64);
        s.journal_write(at, &zeros[..n as usize])?;
        at += n;
    }
    Ok(())
}
