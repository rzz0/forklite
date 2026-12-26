//! How long the SQL of one pooled call may run, and how long one diff may.
//!
//! SQLite calls a progress handler every so many instructions of its
//! virtual machine, and stops the statement that is running when the
//! handler says so. Each pooled connection of a database with a deadline
//! has such a handler, which reads a clock the library sets when the
//! connection is handed to a call. The handler does not look at the clock
//! while the library runs a statement of its own (`policy::Own`), so the
//! time that counts is the time of the call's SQL: the commit or the
//! rollback that follows is never the statement that is stopped.
//!
//! A [`Snapshot::diff`](crate::Snapshot::diff) has the same clock and all of
//! it is the library's own, so the clock counts for the whole call: SQLite
//! asks it during every statement, those that open the connection
//! included, and the library asks it itself between them and between the
//! rows it reads.

use std::ffi::c_int;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ffi};

/// How many instructions SQLite runs between two looks at the clock, each of
/// which is one load and one read of the time. A thousand instructions mostly
/// take microseconds, and that is how late a statement is stopped. It is no
/// bound: one instruction that calls a function on a long value, or sorts,
/// can take seconds, and SQLite asks nothing until it is over.
pub(crate) const EVERY: c_int = 1000;

/// The same for the statements of a diff, which read two values of each
/// column of each row in some ten instructions, however long the values
/// are. A thousand instructions are then some seventy rows, and with values
/// of 10 MiB that was 150 ms. A hundred are seven rows, and a diff of small
/// rows took no longer with them than with a thousand.
const EVERY_OF_A_DIFF: c_int = 100;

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

    /// A clock for a call that starts now and has `budget`. It is never up
    /// when there is none.
    pub(crate) fn started(budget: Option<Duration>) -> Clock {
        let clock = Clock::new();
        if let Some(budget) = budget {
            clock.set(budget);
        }
        clock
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

    /// Fails when the time is up, with the error SQLite gives for a
    /// statement its progress handler stopped: a caller cannot tell which
    /// of the two noticed, and has no use for it.
    pub(crate) fn check(&self) -> rusqlite::Result<()> {
        if self.is_up() { Err(interrupted()) } else { Ok(()) }
    }

    /// Has SQLite ask this clock during every statement `conn` runs from
    /// here on, whoever runs it, and stop the one that is running when the
    /// time is up. A clock that is not set is not asked. It takes the place
    /// of the progress handler `conn` had.
    pub(crate) fn watch(&self, conn: &mut Connection) -> rusqlite::Result<()> {
        if self.ends.load(Ordering::Relaxed) == NEVER {
            return Ok(());
        }
        let clock = self.clone();
        conn.progress_handler(EVERY_OF_A_DIFF, Some(move || clock.is_up()))
    }
}

/// What SQLite reports of a statement that was stopped.
pub(crate) fn interrupted() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        ffi::Error::new(ffi::SQLITE_INTERRUPT),
        Some("interrupted".to_owned()),
    )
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
