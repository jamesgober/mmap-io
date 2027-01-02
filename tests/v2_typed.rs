//! 2.0, reading: numbers straight out of the file, and slices that outlive
//! the map they came from.

// Miri cannot map files.
#![cfg(not(miri))]

use std::io::Write;
use std::ops::Bound;

use mmap_io::{ErrorKind, Mmap, Owned, Plain};

/// A map of `count` numbers: 0.0, 1.0, 2.0 and so on.
fn floats(count: u16) -> (std::fs::File, Mmap) {
    let mut file = tempfile::tempfile().expect("file");
    append(&mut file, 0, count);
    let map = Mmap::from_file(&file).expect("map");
    (file, map)
}

fn append(file: &mut std::fs::File, from: u16, count: u16) {
    let bytes: Vec<u8> = (from..from + count)
        .flat_map(|i| f32::from(i).to_ne_bytes())
        .collect();
    file.write_all(&bytes).expect("append");
}

#[test]
fn one_value() {
    let (_, map) = floats(100);
    assert_eq!(*map.get::<f32>(0).expect("first"), 0.0);
    assert_eq!(*map.get::<f32>(99 * 4).expect("last"), 99.0);
    assert_eq!(*map.get::<[f32; 3]>(40).expect("array"), [10.0, 11.0, 12.0]);
    assert_eq!(*map.get::<u8>(399).expect("byte"), map[399]);
    // It borrows from the file, it is not a copy.
    let value: &f32 = map.get(8).expect("third");
    assert_eq!(std::ptr::from_ref(value).cast::<u8>(), &map[8]);
}

#[test]
fn a_header_of_my_own() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    #[repr(C)]
    struct Header {
        magic: [u8; 4],
        version: u32,
        count: u64,
    }
    // SAFETY: `repr(C)`, no padding (4 + 4 + 8), and every bit pattern of
    // its fields is a value.
    unsafe impl Plain for Header {}

    let mut file = tempfile::tempfile().expect("file");
    file.write_all(b"DATA").expect("write");
    file.write_all(&7_u32.to_ne_bytes()).expect("write");
    file.write_all(&9_u64.to_ne_bytes()).expect("write");
    let map = Mmap::from_file(&file).expect("map");
    let header = map.get::<Header>(0).expect("header");
    assert_eq!((header.version, header.count), (7, 9));
    assert_eq!(&header.magic, b"DATA");
}

#[test]
fn many_values() {
    let (_, map) = floats(1000);
    let all = map.get_slice::<f32>(..).expect("all");
    assert_eq!(all.len(), 1000);
    assert!(all.iter().zip(0_u16..).all(|(x, i)| *x == f32::from(i)));
    // Ranges are in bytes, of every form.
    assert_eq!(map.get_slice::<f32>(8..16).expect("8..16"), [2.0, 3.0]);
    assert_eq!(map.get_slice::<f32>(8..=15).expect("8..=15"), [2.0, 3.0]);
    assert_eq!(map.get_slice::<f32>(3996..).expect("3996.."), [999.0]);
    assert_eq!(map.get_slice::<f32>(..4).expect("..4"), [0.0]);
    let after = (Bound::Excluded(3), Bound::Excluded(8));
    assert_eq!(map.get_slice::<f32>(after).expect("after 3"), [1.0]);
    for empty in [0..0, 2..2, 4000..4000] {
        assert!(map.get_slice::<f32>(empty).expect("empty").is_empty());
    }
}

#[test]
#[allow(clippy::reversed_empty_ranges)]
fn what_is_not_there_is_an_error() {
    let (_, map) = floats(10);
    let max = u64::MAX;
    let kind = |r| map.get_slice::<f32>(r).expect_err("no").kind();
    for range in [0..44, 40..44, 44..44, 44..48, 8..4, max - 3..max, 0..max] {
        assert_eq!(kind(range.clone()), ErrorKind::OutOfBounds, "{range:?}");
    }
    let error = map.get_slice::<f32>(..=max).expect_err("one too many");
    assert_eq!(error.kind(), ErrorKind::OutOfBounds);
    for offset in [37, 40, 41, max - 3, max] {
        let error = map.get::<f32>(offset).expect_err("outside");
        assert_eq!(error.kind(), ErrorKind::OutOfBounds, "{offset}");
    }
    let error = map.get::<u64>(36).expect_err("outside");
    assert_eq!(error.range(), Some(36..44));
    assert_eq!(error.op(), Some("read"));
    let text = error.to_string();
    assert!(
        text.contains("36..44") && text.contains("40 bytes"),
        "{text}"
    );
    assert_eq!(
        std::io::Error::from(error).kind(),
        std::io::ErrorKind::InvalidInput
    );
    // Opening and refreshing have no range.
    assert_eq!(mmap_io::open("no/such").expect_err("no file").range(), None);
}

#[test]
fn what_does_not_fit_is_an_error() {
    let (_, map) = floats(10);
    for offset in [1, 2, 3, 5, 34] {
        let error = map.get::<f32>(offset).expect_err("not a multiple of 4");
        assert_eq!(error.kind(), ErrorKind::Misaligned, "{offset}");
    }
    // Starts right, but is not a whole number of values.
    for range in [0..3, 4..9, 0..39] {
        let error = map.get_slice::<f32>(range).expect_err("cut in half");
        assert_eq!(error.kind(), ErrorKind::Misaligned);
    }
    // Bytes fit everywhere.
    assert_eq!(map.get_slice::<u8>(1..4).expect("bytes"), &map[1..4]);
}

/// A type without a size must not divide by zero.
#[test]
fn a_type_without_a_size() {
    let (_, map) = floats(1);
    assert_eq!(map.get::<[u32; 0]>(4).expect("nothing"), &[]);
    assert!(map.get_slice::<[u8; 0]>(..0).expect("nothing").is_empty());
    let error = map.get_slice::<[u8; 0]>(..).expect_err("how many?");
    assert_eq!(error.kind(), ErrorKind::Misaligned);
}

#[test]
fn an_owned_slice_outlives_the_map() {
    let (mut file, map) = floats(1000);
    let numbers: Owned<f32> = map.owned(400..800).expect("owned");
    let bytes: Owned = map.owned(..8).expect("bytes");
    // Also when the map has moved since.
    append(&mut file, 1000, 5000);
    map.refresh().expect("refresh");
    let later = map.owned::<f32>(4000..).expect("owned");
    drop((map, file));
    let right =
        |values: &[f32], from: u16| values.iter().zip(from..).all(|(x, i)| *x == f32::from(i));
    assert_eq!((numbers.len(), later.len()), (100, 5000));
    assert!(right(&numbers, 100) && right(&later, 1000));
    assert_eq!(bytes[4..], 1_f32.to_ne_bytes());

    // Into a thread, with a clone that points to the same memory.
    let clone = numbers.clone();
    assert_eq!(clone.as_ptr(), numbers.as_ptr());
    drop(numbers);
    let sum: f32 = std::thread::spawn(move || clone.iter().sum())
        .join()
        .expect("thread");
    assert_eq!(sum, (100_u16..200).map(f32::from).sum());
}

#[test]
fn an_owned_slice_keeps_writers_away() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("f");
    std::fs::write(&path, [1; 100]).expect("write");
    let owned = mmap_io::open(&path).expect("open").owned::<u8>(..);
    let owned = owned.expect("owned");
    assert!(mmap_io::MemoryMappedFile::open_rw(&path).is_err());
    assert_eq!(owned.iter().map(|b| usize::from(*b)).sum::<usize>(), 100);
    drop(owned);
    mmap_io::MemoryMappedFile::open_rw(&path).expect("free");
}

#[test]
fn owned_slices_can_go_anywhere() {
    fn anywhere<T: Send + Sync + Clone + AsRef<[u8]> + 'static>() {}
    anywhere::<Owned>();
    let (_, map) = floats(1);
    let error = map.owned::<f32>(1..).expect_err("same checks");
    assert_eq!(error.kind(), ErrorKind::Misaligned);
}
