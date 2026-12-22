//! The seeds of a long run, for the tests that have one.
//!
//! A long run takes `SEEDS` seeds from a first one, on all cores. Each test
//! with a long run used to carry its own copy of this, and each copy had its
//! own mistake at the largest numbers: one went round to seed 0 and never
//! ended, another added past the largest number and ran nothing. They now
//! share this one, and `differential.rs` tests it.

/// How many seeds a long run takes.
pub const SEEDS: u64 = 64;

/// The last seed of a long run that begins at `first`, when there is room
/// for all of them: the seed after the last has to be a number too.
pub fn last_seed(first: u64) -> Option<u64> {
    first.checked_add(SEEDS).map(|end| end - 1)
}

/// The first seed of a long run: `FORKLITE_FIRST_SEED`, or `default` when
/// the variable is not set. Prints the seeds the run takes.
///
/// # Panics
/// When the variable is not a number, or leaves no room for the seeds.
pub fn first_seed(default: u64) -> u64 {
    let first = match std::env::var("FORKLITE_FIRST_SEED") {
        Ok(text) => match text.parse::<u64>() {
            Ok(first) => first,
            Err(why) => panic!("FORKLITE_FIRST_SEED is `{text}`, which is not a seed: {why}"),
        },
        Err(_) => default,
    };
    let Some(last) = last_seed(first) else {
        panic!("FORKLITE_FIRST_SEED is {first}, which leaves no room for {SEEDS} seeds");
    };
    println!("seeds {first} to {last}");
    first
}

/// Calls `run` once with each of the `SEEDS` seeds from `first` on, spread
/// over all cores. `first` is one that [`last_seed`] accepts.
///
/// The workers share a count of the seeds that were taken, and not the next
/// seed. Each worker takes one number more than there is work for before it
/// stops, and a counter of seeds that began near the largest number would
/// then go round to 0 and never reach its end.
pub fn on_each_seed(first: u64, run: impl Fn(u64) + Sync) {
    let taken = std::sync::atomic::AtomicU64::new(0);
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = taken.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if index >= SEEDS {
                        break;
                    }
                    run(first + index);
                }
            });
        }
    });
}
