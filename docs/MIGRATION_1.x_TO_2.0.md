# Migrating from mmap-io 1.x to 2.0

2.0 is still being designed. This guide lists every 1.x item that 2.0
removes or changes, as soon as a 1.x release deprecates it, so you can
move over while you are still on 1.x. Each 1.x release that deprecates
something adds it here. When 2.0 ships, this guide is the complete list.

Every deprecation note in the compiler output points to this file. A
deprecated item keeps working, unchanged, for the rest of 1.x.

## Deprecated in 1.3.0

### Aliases: use the name they alias

| 1.x | Use instead | Why |
|-----|-------------|-----|
| `MemoryMappedFile::current_len()` | `len()` | Same value. `current_len` wraps it in a `Result` that is never an error. |
| `TouchHint::Lazy` | `TouchHint::Never` | Same behaviour: pages are faulted in on first access either way. |
| `FlushPolicy::Manual` | `FlushPolicy::Never` | Same behaviour: no automatic flushes. `Never` is the default. |

Before:

```rust,ignore
let n = mmap.current_len()?;
let mmap = MemoryMappedFile::builder("data.bin")
    .size(1 << 20)
    .flush_policy(FlushPolicy::Manual)
    .touch_hint(TouchHint::Lazy)
    .create()?;
```

After:

```rust,ignore
let n = mmap.len();
let mmap = MemoryMappedFile::builder("data.bin")
    .size(1 << 20)
    .flush_policy(FlushPolicy::Never) // or leave it out: it is the default
    .touch_hint(TouchHint::Never)     // or leave it out: it is the default
    .create()?;
```

### File helpers that do not map anything

`copy_mmap` and `delete_mmap` (and their `async` versions) are thin
wrappers around `std::fs`. They copy and delete files; they do not
copy or release mappings.

| 1.x | Use instead |
|-----|-------------|
| `mmap_io::copy_mmap(src, dst)` | `std::fs::copy(src, dst)` |
| `mmap_io::delete_mmap(path)` | `std::fs::remove_file(path)` |
| `copy_mmap_async(src, dst).await` | `std::fs::copy` on your executor's blocking pool (`tokio::task::spawn_blocking`, `blocking::unblock`, ...) |
| `delete_mmap_async(path).await` | `std::fs::remove_file` on your executor's blocking pool |

One difference to keep in mind: `copy_mmap` refuses to overwrite a
file that a `MemoryMappedFile` in the same process maps (that would
change, or with a shorter source truncate, the bytes behind its
borrows). `std::fs::copy` does not check. Drop every mapping of the
destination before you copy over it.

Before:

```rust,ignore
mmap_io::copy_mmap("data.bin", "backup.bin")?;
mmap_io::delete_mmap("scratch.bin")?;
```

After:

```rust,ignore
drop(mapping_of_backup); // if one exists in this process
std::fs::copy("data.bin", "backup.bin")?;
std::fs::remove_file("scratch.bin")?;
```
