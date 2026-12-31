# mmap-io-commit

All-or-nothing changes to memory-mapped files. After a crash or a power cut,
each commit is there completely or not at all.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let dir = tempfile::tempdir()?;
# let path = dir.path().join("state.bin");
let file = mmap_io_commit::create(&path, 1 << 20)?;

file.commit(|tx| {
    tx.write_at(0, b"header, version 2")?;
    tx.write_at(8192, b"the record it points to")
})?; // both are on disk now

assert_eq!(&file.read(8192, 10)?[..], b"the record");
# Ok(()) }
```

It is an add-on to [`mmap-io`](https://crates.io/crates/mmap-io) and needs no
other crate except `libc` on Unix.

## Why

Writing to a mapped file changes memory. The system writes the changed pages
to disk when it likes and in any order, and a flush writes them one by one. If
the power goes out in the middle, some of your changes are on disk and others
are not. No flush call can prevent that.

A commit is first written to a journal, a second file next to yours, and
synced. Only then does the mapped file change. If the machine stops at any
point, `open` finds the finished commits in the journal and applies them
again. A commit that was not finished is dropped.

## What you can rely on

- When `commit` returns `Ok`, the change survives a crash and a power cut.
- If its closure returns an error or panics, nothing changed.
- A view from `read` never shows a commit half done and does not change while
  you hold it.
- A disk error stops all further commits, instead of a later one reporting a
  false success. Everything already committed stays safe.
- A damaged journal is an error. The crate never drops a finished commit
  without telling you.
- Two processes cannot open the same file for commits.

## What you cannot

- Commits run one after the other, and each waits for the disk once: about as
  long as any durable write takes.
- A commit waits until every view of the file is dropped. A thread that holds
  one itself gets `Error::WouldDeadlock` instead of waiting forever.
- Programs that change the file without this crate are not covered, and on
  Unix nothing stops them.
- The file and its journal belong together. If you copy or restore one without
  the other after a crash, commits are missing or old ones are applied to the
  wrong file. After `close` the journal is empty and the file stands alone.
- A drive that reports a sync before the data is safe can break any promise
  made here.
- If the machine stops during `create`, a file without content may be left.
- Use it on a local disk. Network file systems are not tested.

## How it is tested

The unit tests cut the power at 20,000 random points in a simulated disk,
each time with a second cut possible during recovery, and compare what is left
with every state the commits went through. The same simulation must fail when
the sync of the journal or of the data file is taken away, and it does.

On Linux, [`outage`](https://crates.io/crates/outage) does the same with real
ext4 and XFS file systems on every push. It records what reaches the disk,
rebuilds the disk as a power cut could have left it, mounts it and opens the
file, and cuts the power again during that. The same changes made with
`mmap-io` and a flush, without this crate, come out half applied there.

Windows and macOS have the simulation and the API tests, but no test on a
real file system that loses power. No drive was unplugged in any test.

## License

MIT or Apache-2.0, at your option.
