//! Phase timers for the cost study, and a count of the nodes a walk of two
//! page trees looks into. They exist only with the `probe` cargo feature, the
//! count in the unit tests too; without it every call compiles to nothing.

/// A part of one `apply` or `read`. `VfsRead` and `VfsWrite` are nested
/// inside the others: they are "of which" figures, not extra time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Phase {
    /// Taking a matching connection out of the pool.
    PoolTake,
    /// Opening a new connection, pragmas and connect hook included.
    Open,
    /// Pointing a reused connection at the snapshot.
    Rebind,
    /// The explicit cache purge (`SQLITE_FCNTL_RESET_CACHE`), when used.
    CacheReset,
    /// The forced schema reload, when used.
    SchemaReload,
    /// `BEGIN`.
    Begin,
    /// The caller's closure.
    Closure,
    /// `COMMIT`.
    Commit,
    /// Turning the committed state into a snapshot.
    Freeze,
    /// Checking that the connection can be reused.
    Reusable,
    /// Returning the connection to the pool.
    Checkin,
    /// Time inside the VFS read callback.
    VfsRead,
    /// Time inside the VFS write callback, copy-on-write included.
    VfsWrite,
}

/// Number of phases.
pub const PHASES: usize = 13;

/// All phases, in order.
pub const ALL: [Phase; PHASES] = [
    Phase::PoolTake,
    Phase::Open,
    Phase::Rebind,
    Phase::CacheReset,
    Phase::SchemaReload,
    Phase::Begin,
    Phase::Closure,
    Phase::Commit,
    Phase::Freeze,
    Phase::Reusable,
    Phase::Checkin,
    Phase::VfsRead,
    Phase::VfsWrite,
];

#[cfg(feature = "probe")]
mod on {
    use super::{PHASES, Phase};
    use std::cell::Cell;
    use std::time::Instant;

    thread_local! {
        static NANOS: Cell<[u64; PHASES]> = const { Cell::new([0; PHASES]) };
        static CALLS: Cell<[u64; PHASES]> = const { Cell::new([0; PHASES]) };
    }

    /// Adds the time from creation to drop to its phase.
    pub struct Span(Phase, Instant);

    pub fn span(phase: Phase) -> Span {
        Span(phase, Instant::now())
    }

    impl Drop for Span {
        fn drop(&mut self) {
            // Five centuries of nanoseconds fit; past that the sum stays
            // at the largest value.
            let nanos = u64::try_from(self.1.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let at = self.0 as usize;
            NANOS.with(|cell| {
                let mut all = cell.get();
                all[at] = all[at].saturating_add(nanos);
                cell.set(all);
            });
            CALLS.with(|cell| {
                let mut all = cell.get();
                all[at] = all[at].saturating_add(1);
                cell.set(all);
            });
        }
    }

    /// Nanoseconds and call counts per phase on this thread since the last
    /// call, in the order of [`super::ALL`].
    pub fn take() -> ([u64; PHASES], [u64; PHASES]) {
        (NANOS.with(|cell| cell.replace([0; PHASES])), CALLS.with(|cell| cell.replace([0; PHASES])))
    }
}

#[cfg(feature = "probe")]
pub use on::{Span, span, take};

#[cfg(not(feature = "probe"))]
mod off {
    use super::{PHASES, Phase};

    pub struct Span;

    // Present so that call sites can end a span with `drop` in both builds.
    impl Drop for Span {
        #[inline(always)]
        fn drop(&mut self) {}
    }

    #[inline(always)]
    pub fn span(_phase: Phase) -> Span {
        Span
    }

    pub fn take() -> ([u64; PHASES], [u64; PHASES]) {
        ([0; PHASES], [0; PHASES])
    }
}

#[cfg(not(feature = "probe"))]
pub use off::{Span, span, take};

#[cfg(any(test, feature = "probe"))]
thread_local! {
    static NODES_WALKED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts one node that a walk of two page trees looked into, on this
/// thread. A node both trees have at one place is one.
pub(crate) fn node_walked() {
    #[cfg(any(test, feature = "probe"))]
    NODES_WALKED.with(|nodes| nodes.set(nodes.get().saturating_add(1)));
}

/// The nodes counted on this thread since the last call. What a walk costs
/// is in no answer it gives, so the tests that bound it read this.
#[cfg(any(test, feature = "probe"))]
pub fn take_nodes_walked() -> u64 {
    NODES_WALKED.with(|nodes| nodes.replace(0))
}
