//! How long the SQL of one pooled call may run.
//!
//! SQLite calls a progress handler every so many instructions of its
//! virtual machine, and stops the statement that is running when the
//! handler says so. Each pooled connection of a database with a deadline
//! has such a handler, which reads a clock the library sets when the
//! connection is handed to a call. The handler does not look at the clock
//! while the library runs a statement of its own (`policy::Own`), so the
//! time that counts is the time of the call's SQL: the commit or the
//! rollback that follows is never the statement that is stopped.

use std::ffi::c_int;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How many instructions SQLite runs between two looks at the clock. A
/// thousand of them take microseconds, which is how late a statement can be
/// stopped, and a look is one load and one read of the time.
pub(crate) const EVERY: c_int = 1000;

/// The value of a clock that is not set.
const NEVER: u64 = u64::MAX;

/// When the call a connection is serving runs out of time.
#[derive(Clone, Debug)]
pub(crate) struct Clock {
    /// What the times below are counted from.
    started: Instant,
    /// Nanoseconds after `started` at which the time is up, or `NEVER`.
    ends: Arc<AtomicU64>,
}

impl Clock {
    pub(crate) fn new() -> Clock {
        Clock { started: Instant::now(), ends: Arc::new(AtomicU64::new(NEVER)) }
    }

    fn now(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(NEVER)
    }

    /// Gives the call that starts now `budget` to run its SQL in. A budget
    /// too long to count is no deadline.
    pub(crate) fn set(&self, budget: Duration) {
        let budget = u64::try_from(budget.as_nanos()).unwrap_or(NEVER);
        self.ends.store(self.now().saturating_add(budget), Ordering::Relaxed);
    }

    /// What the progress handler answers: whether the time is up.
    pub(crate) fn is_up(&self) -> bool {
        let ends = self.ends.load(Ordering::Relaxed);
        ends != NEVER && self.now() >= ends
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_is_up_only_after_what_it_was_set_to() {
        let clock = Clock::new();
        assert!(!clock.is_up(), "a clock that was never set");
        clock.set(Duration::ZERO);
        assert!(clock.is_up());
        clock.set(Duration::from_secs(3600));
        assert!(!clock.is_up());
        clock.set(Duration::MAX);
        assert!(!clock.is_up(), "a budget too long to count");
        // The handler holds a clone, and reads what the lease sets.
        let handlers = clock.clone();
        clock.set(Duration::ZERO);
        assert!(handlers.is_up());
    }
}
