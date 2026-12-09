//! Side-by-side measurement of the range-lock candidates (D1).
//!
//! Every measurement: `threads` threads run one scenario for `--ms`
//! milliseconds; each operation is lock + 8-byte access + unlock on a
//! 64 MiB heap buffer (the lock's cost is what differs, so no file is
//! mapped). Rounds interleave the candidates; the table shows medians
//! in million operations per second (all threads together).
//!
//! Usage: `cargo run --release -- [--ms 200] [--rounds 5] [--max-threads 32]`

// The measurement is meaningless under the loom model checker.
#![cfg_attr(loom, allow(dead_code, unused_imports))]

#[cfg(loom)]
fn main() {}

#[cfg(not(loom))]
mod bench {

    use std::cell::UnsafeCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    use mmap_io_proto_locking::{
        Bravo, Global, GroupedSlots, NoLock, RangeLock, Slots, StdGlobal, Stripes, StripesPadded,
        STRIPE_SHIFT,
    };

    const BUF_LEN: usize = 64 << 20;

    struct Buf(UnsafeCell<Vec<u8>>);
    // SAFETY: accesses go through the lock under test (or are the
    // deliberately unsound floor, reads and writes of plain bytes).
    unsafe impl Sync for Buf {}

    #[derive(Clone, Copy, PartialEq)]
    enum Scenario {
        /// Every thread reads 8 bytes at random in the first 4 KiB (one
        /// stripe: a file header).
        ReadHot,
        /// Every thread reads 8 bytes at random over 64 MiB.
        ReadSpread,
        /// Every thread writes 8 bytes at random in its own 2 MiB region.
        WriteDisjoint,
        /// Thread 0 writes in the upper half; the others read the hot 4 KiB.
        MixedDisjoint,
        /// Thread 0 writes in the hot 4 KiB that the others read.
        MixedSame,
    }

    impl Scenario {
        fn title(self) -> &'static str {
            match self {
                Scenario::ReadHot => "read 8 B, all threads in one 4 KiB header (one stripe)",
                Scenario::ReadSpread => "read 8 B, random over 64 MiB",
                Scenario::WriteDisjoint => "write 8 B, each thread in its own 2 MiB region",
                Scenario::MixedDisjoint => "1 writer (upper 32 MiB) + readers of the hot 4 KiB",
                Scenario::MixedSame => "1 writer + readers, all in the same hot 4 KiB",
            }
        }
        fn mixed(self) -> bool {
            matches!(self, Scenario::MixedDisjoint | Scenario::MixedSame)
        }
    }

    #[inline]
    fn next(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }

    /// (reader Mops/s, writer Mops/s) for one run.
    fn run<L: RangeLock>(lock: &L, buf: &Buf, sc: Scenario, threads: usize, ms: u64) -> (f64, f64) {
        if !L::SOUND && sc.mixed() {
            // The floor would race a writer against readers: not measured.
            return (f64::NAN, f64::NAN);
        }
        let stop = AtomicBool::new(false);
        let start = Barrier::new(threads + 1);
        let mut counts = vec![(0u64, false); threads];
        let secs = std::thread::scope(|s| {
            let handles: Vec<_> = (0..threads)
                .map(|t| {
                    let (lock, buf, stop, start) = (lock, buf, &stop, &start);
                    s.spawn(move || {
                        let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ ((t as u64 + 1) << 32);
                        let writer = match sc {
                            Scenario::WriteDisjoint => true,
                            Scenario::MixedDisjoint | Scenario::MixedSame => t == 0,
                            _ => false,
                        };
                        let region = BUF_LEN / 32;
                        start.wait();
                        let mut n = 0u64;
                        let mut sink = 0u64;
                        let base = buf.0.get();
                        loop {
                            for _ in 0..256 {
                                let r = next(&mut rng);
                                let off = match sc {
                                    Scenario::ReadHot | Scenario::MixedSame => {
                                        (r as usize % 512) * 8
                                    }
                                    Scenario::ReadSpread => (r as usize % (BUF_LEN / 8)) * 8,
                                    Scenario::WriteDisjoint => {
                                        t * region + (r as usize % (region / 8)) * 8
                                    }
                                    Scenario::MixedDisjoint => {
                                        if writer {
                                            BUF_LEN / 2 + (r as usize % (BUF_LEN / 16)) * 8
                                        } else {
                                            (r as usize % 512) * 8
                                        }
                                    }
                                };
                                if writer {
                                    let g = lock.write(off, 8);
                                    // SAFETY: in bounds; the write lock covers it.
                                    unsafe { (*base).as_mut_ptr().add(off).cast::<u64>().write(r) };
                                    drop(g);
                                } else {
                                    let g = lock.read(off, 8);
                                    // SAFETY: in bounds; the read lock covers it.
                                    sink ^=
                                        unsafe { (*base).as_ptr().add(off).cast::<u64>().read() };
                                    drop(g);
                                }
                            }
                            n += 256;
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                        std::hint::black_box(sink);
                        (n, writer)
                    })
                })
                .collect();
            start.wait();
            let began = Instant::now();
            std::thread::sleep(Duration::from_millis(ms));
            stop.store(true, Ordering::Relaxed);
            let secs = began.elapsed().as_secs_f64();
            for (c, h) in counts.iter_mut().zip(handles) {
                *c = h.join().expect("worker");
            }
            secs
        });
        let (mut r, mut w) = (0u64, 0u64);
        for (n, writer) in counts {
            if writer {
                w += n;
            } else {
                r += n;
            }
        }
        (r as f64 / secs / 1e6, w as f64 / secs / 1e6)
    }

    type Runner = Box<dyn Fn(&Buf, Scenario, usize, u64) -> (f64, f64)>;

    fn candidate<L: RangeLock + 'static>() -> (&'static str, Runner) {
        let lock = L::new(BUF_LEN);
        (
            L::NAME,
            Box::new(move |buf, sc, t, ms| run(&lock, buf, sc, t, ms)),
        )
    }

    fn median(v: &mut [f64]) -> f64 {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }

    fn arg(args: &[String], name: &str, default: u64) -> u64 {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        let ms = arg(&args, "--ms", 200);
        let rounds = arg(&args, "--rounds", 5) as usize;
        let max_threads = arg(&args, "--max-threads", 32) as usize;
        let threads: Vec<usize> = [1, 2, 4, 8, 16, 32]
            .into_iter()
            .filter(|&t| t <= max_threads)
            .collect();

        let buf = Buf(UnsafeCell::new(vec![1u8; BUF_LEN]));
        let candidates = [
            candidate::<NoLock>(),
            candidate::<Global>(),
            candidate::<StdGlobal>(),
            candidate::<Stripes>(),
            candidate::<StripesPadded>(),
            candidate::<Slots>(),
            candidate::<GroupedSlots>(),
            candidate::<Bravo>(),
        ];

        println!(
        "# Range-lock candidates (D1)\n\n{} logical CPUs, {} ms per run, median of {} interleaved rounds, \
         stripe {} KiB. Million operations per second, all threads together.\n",
        std::thread::available_parallelism().map_or(0, |n| n.get()),
        ms,
        rounds,
        (1 << STRIPE_SHIFT) / 1024
    );

        for sc in [
            Scenario::ReadHot,
            Scenario::ReadSpread,
            Scenario::WriteDisjoint,
            Scenario::MixedDisjoint,
            Scenario::MixedSame,
        ] {
            let ts: Vec<usize> = threads
                .iter()
                .copied()
                .filter(|&t| !sc.mixed() || t >= 2)
                .collect();
            // results[candidate][thread] = (reader, writer) medians
            let mut results = vec![vec![(0.0, 0.0); ts.len()]; candidates.len()];
            for (ti, &t) in ts.iter().enumerate() {
                let mut samples = vec![(Vec::new(), Vec::new()); candidates.len()];
                for _ in 0..rounds {
                    for (ci, (_, runner)) in candidates.iter().enumerate() {
                        let (r, w) = runner(&buf, sc, t, ms);
                        samples[ci].0.push(r);
                        samples[ci].1.push(w);
                    }
                }
                for (ci, (r, w)) in samples.iter_mut().enumerate() {
                    results[ci][ti] = (median(r), median(w));
                }
            }
            println!("## {}\n", sc.title());
            let head: Vec<String> = ts.iter().map(|t| format!("{t}")).collect();
            println!("| candidate | {} |", head.join(" | "));
            println!("|---|{}", "---:|".repeat(ts.len()));
            for (ci, (name, _)) in candidates.iter().enumerate() {
                let cells: Vec<String> = results[ci]
                    .iter()
                    .map(|&(r, w)| match sc {
                        Scenario::WriteDisjoint => format!("{w:.0}"),
                        Scenario::MixedDisjoint | Scenario::MixedSame => {
                            format!("{r:.0} / w {w:.1}")
                        }
                        _ => format!("{r:.0}"),
                    })
                    .collect();
                println!("| {name} | {} |", cells.join(" | "));
            }
            if sc.mixed() {
                println!("\nCells: readers / w writer (thread 0).");
            }
            println!();
        }
    }
}

#[cfg(not(loom))]
fn main() {
    bench::main();
}
