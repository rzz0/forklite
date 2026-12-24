//! What the calls of `Episode.sql` did, counted.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use pyo3::prelude::*;

use crate::lock;
use crate::transaction::Transaction;

#[derive(Clone, Copy, Default)]
struct Counted {
    statements: u64,
    refused: u64,
    nanoseconds: u64,
}

/// The counts of one episode. It belongs to `forklite.env` and is no part
/// of the API.
///
/// They are here and not in Python so that an episode used from several
/// threads loses none, with the interpreter lock or without it: a call is
/// added whole under a lock of its own. No Python runs while that is held,
/// so nobody waits for more than an addition, and neither a signal handler
/// nor an exception that is sent to the thread can leave it taken.
#[pyclass(module = "forklite", name = "_Counts", frozen)]
pub(crate) struct Counts {
    /// What `now` counts from.
    made: Instant,
    counted: Mutex<Counted>,
}

#[pymethods]
impl Counts {
    #[new]
    fn new() -> Self {
        Counts { made: Instant::now(), counted: Mutex::default() }
    }

    /// The clock of `add`, in nanoseconds.
    fn now(&self) -> u64 {
        u64::try_from(self.made.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    /// Adds one call that began when `now` gave `began`, with what became
    /// of the statement of its transaction, if it had one.
    ///
    /// All of it is in here because Python raises an interrupt, or an
    /// exception that is sent to a thread, between two calls: one that comes
    /// as this returns finds the call counted.
    fn add(&self, transaction: Option<&Transaction>, began: u64) {
        let (given, refused) = transaction.map_or((false, false), Transaction::fate);
        let nanoseconds = self.now().saturating_sub(began);
        let mut counted = lock(&self.counted);
        counted.statements = counted.statements.saturating_add(u64::from(given));
        counted.refused = counted.refused.saturating_add(u64::from(refused));
        counted.nanoseconds = counted.nanoseconds.saturating_add(nanoseconds);
    }

    /// The statements, those refused, and the seconds, all of one moment.
    fn read(&self) -> (u64, u64, f64) {
        let Counted { statements, refused, nanoseconds } = *lock(&self.counted);
        (statements, refused, Duration::from_nanos(nanoseconds).as_secs_f64())
    }
}
