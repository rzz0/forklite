//! Copy-on-write byte file made of 4 KiB granules in a fixed-fanout radix tree.
//!
//! `PageTable::clone` is one `Arc` clone. A write path-copies only the nodes
//! and the granule that are still shared with another table. The tree is
//! always complete for its own table, so read cost does not depend on how
//! many times a table was cloned.
//!
//! This module is internal. It is public only so that the tests of this
//! repository and the Python binding can reach it, it is hidden from the
//! documentation, and the version number of the crate promises nothing about
//! it: any release may change or remove what is here.
//!
//! Not part of the stable API.

use crate::probe;
use std::convert::Infallible;
use std::hash::{Hash, Hasher};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

/// Size of one copy-on-write granule in bytes.
pub const PAGE_SIZE: usize = 4096;
/// The same number as a distance in the file.
const PAGE_BYTES: u64 = 4096;
const _: () = assert!(PAGE_BYTES == PAGE_SIZE as u64);

/// Slots per tree node, as a power of two. A write copies one node per
/// level on the way to the granule, so small nodes make small snapshots,
/// at the price of a taller tree.
const FANOUT_BITS: u32 = 5;
const FANOUT: usize = 1 << FANOUT_BITS;

// Seven levels must reach MAX_PAGES and their index bits must fit in a u64.
const _: () = assert!(7 * FANOUT_BITS >= 27 && 7 * FANOUT_BITS < 64);

/// Largest supported file: 512 GiB.
pub const MAX_PAGES: u64 = 1 << 27;

/// A position in the file, in bytes from its start.
///
/// Offsets and granule indexes are both `u64` in the public functions. Inside
/// the module they are two types, so one cannot be passed for the other, and
/// the arithmetic that turns one into the other is in this one place.
#[derive(Clone, Copy)]
struct ByteOffset(u64);

/// The index of a granule, counted from the start of the file.
#[derive(Clone, Copy)]
struct Granule(u64);

impl ByteOffset {
    /// The granule this byte is in.
    fn granule(self) -> Granule {
        Granule(self.0 / PAGE_BYTES)
    }

    /// The position of this byte inside its granule, below [`PAGE_SIZE`].
    fn within(self) -> usize {
        // The remainder is below 4096, so it fits in any `usize`.
        usize::try_from(self.0 % PAGE_BYTES).unwrap_or(0)
    }

    /// How many granules a file that ends here has.
    fn granules(self) -> u64 {
        self.0.div_ceil(PAGE_BYTES)
    }

    /// The offset `len` bytes further on, or `None` when no `u64` holds it.
    fn checked_add(self, len: usize) -> Option<ByteOffset> {
        self.0.checked_add(u64::try_from(len).ok()?).map(ByteOffset)
    }
}

impl Granule {
    /// The granule after this one. It stops at the last index and does not
    /// wrap.
    fn next(self) -> Granule {
        Granule(self.0.saturating_add(1))
    }
}

/// The position in a node's array for an index inside that node.
///
/// An index that does not fit in a `usize` is past the end of every array,
/// and `usize::MAX` keeps it there.
fn position(idx: u64) -> usize {
    usize::try_from(idx).unwrap_or(usize::MAX)
}

static LIVE_PAGES: AtomicUsize = AtomicUsize::new(0);
static LIVE_NODES: AtomicUsize = AtomicUsize::new(0);

/// Number of page granules currently allocated in the whole process.
pub fn live_pages() -> usize {
    LIVE_PAGES.load(Ordering::Relaxed)
}

/// Number of tree nodes that tables have in the whole process. For a version
/// that was marked, the memory its root was in can stay allocated after the
/// version is gone. There is no node in it then, and it is not counted.
pub fn live_nodes() -> usize {
    LIVE_NODES.load(Ordering::Relaxed)
}

/// The file would exceed [`MAX_PAGES`] granules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableFull;

/// Per-table ownership numbers. "Unique" means not shared with any other
/// table or snapshot, so it is the memory that dropping this table frees.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TableStats {
    /// Pages only this table holds.
    pub unique_pages: usize,
    /// Tree nodes only this table holds.
    pub unique_nodes: usize,
    /// Length of the file in pages, shared or not.
    pub total_pages: u64,
}

struct PageToken;

impl PageToken {
    fn new() -> Self {
        LIVE_PAGES.fetch_add(1, Ordering::Relaxed);
        PageToken
    }
}

impl Clone for PageToken {
    fn clone(&self) -> Self {
        PageToken::new()
    }
}

impl Drop for PageToken {
    fn drop(&mut self) {
        LIVE_PAGES.fetch_sub(1, Ordering::Relaxed);
    }
}

struct NodeToken;

impl NodeToken {
    fn new() -> Self {
        LIVE_NODES.fetch_add(1, Ordering::Relaxed);
        NodeToken
    }
}

impl Clone for NodeToken {
    fn clone(&self) -> Self {
        NodeToken::new()
    }
}

impl Drop for NodeToken {
    fn drop(&mut self) {
        LIVE_NODES.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct Page {
    _token: PageToken,
    data: [u8; PAGE_SIZE],
}

impl Page {
    fn zeroed() -> Self {
        Page { _token: PageToken::new(), data: [0; PAGE_SIZE] }
    }

    fn from_slice(src: &[u8]) -> Self {
        let mut page = Page::zeroed();
        page.data.copy_from_slice(src);
        page
    }
}

type Slot = Option<Arc<Page>>;

/// One level of the radix tree. `BITS` is the number of page-index bits the
/// whole node covers.
trait Level: Clone {
    const BITS: u32;
    /// The low `BITS` bits: an index inside this node. Computed when the
    /// crate is compiled, where an overflow is an error.
    const MASK: u64 = (1 << Self::BITS) - 1;

    fn empty() -> Self;
    fn get(&self, idx: u64) -> Option<&Page>;
    /// Returns the slot for `idx`, path-copying shared child nodes on the way.
    fn slot_mut(&mut self, idx: u64) -> &mut Slot;
    /// Drops every page with index `>= keep` inside this node.
    fn truncate(&mut self, keep: u64);
    /// Adds what this node owns exclusively. Only called on unshared nodes.
    fn collect(&self, stats: &mut TableStats);
    /// Calls `each`, in ascending order, with the index of every granule
    /// that is not one and the same granule here and in `other`, a node of
    /// another tree at the same place. `first` is the index of the first
    /// granule this node covers. With no `other`, that is every granule
    /// there is here. A child both nodes share is not looked into. When
    /// `each` breaks, the walk is over and that is its answer.
    fn each_changed<B>(
        &self,
        other: Option<&Self>,
        first: u64,
        each: &mut impl FnMut(u64) -> ControlFlow<B>,
    ) -> ControlFlow<B>;
}

#[derive(Clone)]
struct Leaf {
    _token: NodeToken,
    pages: [Slot; FANOUT],
}

impl Level for Leaf {
    const BITS: u32 = FANOUT_BITS;

    fn empty() -> Self {
        Leaf { _token: NodeToken::new(), pages: std::array::from_fn(|_| None) }
    }

    fn get(&self, idx: u64) -> Option<&Page> {
        self.pages[position(idx)].as_deref()
    }

    fn slot_mut(&mut self, idx: u64) -> &mut Slot {
        &mut self.pages[position(idx)]
    }

    fn truncate(&mut self, keep: u64) {
        debug_assert!(keep <= Self::MASK);
        for slot in self.pages.iter_mut().skip(position(keep)) {
            *slot = None;
        }
    }

    fn collect(&self, stats: &mut TableStats) {
        for page in self.pages.iter().flatten() {
            if Arc::strong_count(page) == 1 {
                // A count of granules in memory: it cannot reach usize::MAX.
                stats.unique_pages = stats.unique_pages.saturating_add(1);
            }
        }
    }

    fn each_changed<B>(
        &self,
        other: Option<&Self>,
        first: u64,
        each: &mut impl FnMut(u64) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        probe::node_walked();
        for (at, (mine, index)) in self.pages.iter().zip(first..).enumerate() {
            let theirs = other.and_then(|other| other.pages[at].as_ref());
            match (mine, theirs) {
                (None, None) => {}
                (Some(mine), Some(theirs)) if Arc::ptr_eq(mine, theirs) => {}
                _ => each(index)?,
            }
        }
        ControlFlow::Continue(())
    }
}

#[derive(Clone)]
struct Inner<T> {
    _token: NodeToken,
    children: [Option<Arc<T>>; FANOUT],
}

impl<T: Level> Inner<T> {
    fn with_first(first: Arc<T>) -> Self {
        let mut node = Self::empty();
        node.children[0] = Some(first);
        node
    }
}

impl<T: Level> Level for Inner<T> {
    const BITS: u32 = T::BITS + FANOUT_BITS;

    fn empty() -> Self {
        Inner { _token: NodeToken::new(), children: std::array::from_fn(|_| None) }
    }

    fn get(&self, idx: u64) -> Option<&Page> {
        let child = self.children[position(idx >> T::BITS)].as_ref()?;
        child.get(idx & T::MASK)
    }

    fn slot_mut(&mut self, idx: u64) -> &mut Slot {
        let child =
            self.children[position(idx >> T::BITS)].get_or_insert_with(|| Arc::new(T::empty()));
        Arc::make_mut(child).slot_mut(idx & T::MASK)
    }

    fn truncate(&mut self, keep: u64) {
        debug_assert!(keep <= Self::MASK);
        // The children before `full` are kept whole. The one at `full` keeps
        // its first `rest` granules, when there are any. The ones after it
        // are dropped.
        let full = position(keep >> T::BITS);
        let rest = keep & T::MASK;
        let mut from_full = self.children.iter_mut().skip(full);
        if rest > 0
            && let Some(partly_kept) = from_full.next()
            && let Some(child) = partly_kept
        {
            Arc::make_mut(child).truncate(rest);
        }
        for child in from_full {
            *child = None;
        }
    }

    fn collect(&self, stats: &mut TableStats) {
        for child in self.children.iter().flatten() {
            if Arc::strong_count(child) == 1 {
                // A count of nodes in memory: it cannot reach usize::MAX.
                stats.unique_nodes = stats.unique_nodes.saturating_add(1);
                child.collect(stats);
            }
        }
    }

    fn each_changed<B>(
        &self,
        other: Option<&Self>,
        first: u64,
        each: &mut impl FnMut(u64) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        probe::node_walked();
        // The index of the first granule of each child: they are as far
        // apart as a child is wide.
        let firsts = (first..).step_by(1 << T::BITS);
        for (at, (mine, first)) in self.children.iter().zip(firsts).enumerate() {
            let theirs = other.and_then(|other| other.children[at].as_ref());
            match (mine, theirs) {
                (None, None) => {}
                (Some(mine), Some(theirs)) if Arc::ptr_eq(mine, theirs) => {}
                (Some(mine), theirs) => mine.each_changed(theirs.map(Arc::as_ref), first, each)?,
                (None, Some(theirs)) => theirs.each_changed(None, first, each)?,
            }
        }
        ControlFlow::Continue(())
    }
}

type N1 = Leaf;
type N2 = Inner<N1>;
type N3 = Inner<N2>;
type N4 = Inner<N3>;
type N5 = Inner<N4>;
type N6 = Inner<N5>;
type N7 = Inner<N6>;

/// The top of the tree. Its height grows with the file, so a small file
/// pays for a short path. Seven levels reach [`MAX_PAGES`] for any fanout
/// from 16 up.
#[derive(Clone)]
enum Root {
    L1(Arc<N1>),
    L2(Arc<N2>),
    L3(Arc<N3>),
    L4(Arc<N4>),
    L5(Arc<N5>),
    L6(Arc<N6>),
    L7(Arc<N7>),
}

/// Runs the same expression on the root node, whatever its height.
macro_rules! on_root {
    ($root:expr, $node:ident => $body:expr) => {
        match $root {
            Root::L1($node) => $body,
            Root::L2($node) => $body,
            Root::L3($node) => $body,
            Root::L4($node) => $body,
            Root::L5($node) => $body,
            Root::L6($node) => $body,
            Root::L7($node) => $body,
        }
    };
}

fn bits_of<T: Level>(_: &Arc<T>) -> u32 {
    T::BITS
}

impl Root {
    fn capacity(&self) -> u64 {
        on_root!(self, n => 1u64 << bits_of(n))
    }

    /// Adds one level on top. Returns false at the maximum height.
    fn grow(&mut self) -> bool {
        let taller = match self {
            Root::L1(n) => Root::L2(Arc::new(Inner::with_first(n.clone()))),
            Root::L2(n) => Root::L3(Arc::new(Inner::with_first(n.clone()))),
            Root::L3(n) => Root::L4(Arc::new(Inner::with_first(n.clone()))),
            Root::L4(n) => Root::L5(Arc::new(Inner::with_first(n.clone()))),
            Root::L5(n) => Root::L6(Arc::new(Inner::with_first(n.clone()))),
            Root::L6(n) => Root::L7(Arc::new(Inner::with_first(n.clone()))),
            Root::L7(_) => return false,
        };
        *self = taller;
        true
    }

    /// Adds levels until the tree holds `pages` granules. Returns false when
    /// no height does, which ends the loop whatever the caller checked
    /// before: the limit of a file is far below the tallest tree.
    fn cover(&mut self, pages: u64) -> bool {
        while pages > self.capacity() {
            if !self.grow() {
                return false;
            }
        }
        true
    }

    /// The granule at `at`, which must be below [`Root::capacity`].
    fn get(&self, at: Granule) -> Option<&Page> {
        on_root!(self, n => n.get(at.0))
    }

    /// The slot of the granule at `at`, which must be below
    /// [`Root::capacity`].
    fn slot_mut(&mut self, at: Granule) -> &mut Slot {
        on_root!(self, n => Arc::make_mut(n).slot_mut(at.0))
    }

    /// Drops every granule from `keep` on. `keep` must be below
    /// [`Root::capacity`].
    fn truncate(&mut self, keep: Granule) {
        on_root!(self, n => Arc::make_mut(n).truncate(keep.0))
    }

    fn collect(&self, stats: &mut TableStats) {
        on_root!(self, n => {
            if Arc::strong_count(n) == 1 {
                stats.unique_nodes = stats.unique_nodes.saturating_add(1);
                n.collect(stats);
            }
        })
    }

    /// Address of the root node. Two live roots have the same address only
    /// if they are the same node.
    fn addr(&self) -> *const () {
        on_root!(self, n => Arc::as_ptr(n).cast())
    }

    fn ptr_eq(&self, other: &Root) -> bool {
        self.addr() == other.addr()
    }

    /// The root node, not held.
    fn weak(&self) -> Weak<dyn Send + Sync> {
        on_root!(self, n => Arc::downgrade(n) as Weak<dyn Send + Sync>)
    }

    /// This tree under a root of the tallest kind, so that two trees of any
    /// two heights can be walked side by side. A lower tree is the first
    /// child of each level above it, which is also how `grow` makes a tree
    /// taller: where one tree grew out of the other, the walk meets the
    /// node they share.
    ///
    /// The result holds this root once more for as long as it lives.
    fn tallest(&self) -> Arc<N7> {
        fn over<T: Level>(node: Arc<T>) -> Arc<Inner<T>> {
            Arc::new(Inner::with_first(node))
        }
        match self {
            Root::L1(n) => over(over(over(over(over(over(n.clone())))))),
            Root::L2(n) => over(over(over(over(over(n.clone()))))),
            Root::L3(n) => over(over(over(over(n.clone())))),
            Root::L4(n) => over(over(over(n.clone()))),
            Root::L5(n) => over(over(n.clone())),
            Root::L6(n) => over(n.clone()),
            Root::L7(n) => n.clone(),
        }
    }
}

/// Which version of a table a table was, without the version: two marks are
/// equal exactly where [`PageTable::ptr_eq`] is true of the tables they were
/// made of, and that stays so when those are gone.
///
/// A mark holds no page and no node. What it keeps is the memory one node was
/// in, the root, which is less than 300 bytes. Nothing else is put there while
/// the mark is alive, so no later version has the address of this one. A table
/// that is the only holder of its root writes to it where it is, which makes a
/// new version at the old address. Where a mark points at the root it does not:
/// `Arc::make_mut` first moves the node to other memory.
///
/// Not part of the stable API.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct VersionMark {
    /// Compared by where it points, and never followed.
    root: Weak<dyn Send + Sync>,
    size: u64,
}

impl VersionMark {
    /// The two things [`PageTable::ptr_eq`] compares.
    fn key(&self) -> (*const (), u64) {
        (self.root.as_ptr().cast(), self.size)
    }
}

impl PartialEq for VersionMark {
    fn eq(&self, other: &VersionMark) -> bool {
        self.key() == other.key()
    }
}

impl Eq for VersionMark {}

impl Hash for VersionMark {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

/// A copy-on-write byte file. Cloning is O(1); the clone and the original
/// share every granule until one of them writes to it.
#[derive(Clone)]
pub struct PageTable {
    root: Root,
    size: u64,
}

impl Default for PageTable {
    fn default() -> Self {
        Self::new()
    }
}

impl PageTable {
    /// An empty file.
    pub fn new() -> Self {
        PageTable { root: Root::L1(Arc::new(Leaf::empty())), size: 0 }
    }

    /// A file holding a copy of `image`.
    pub fn from_bytes(image: &[u8]) -> Result<Self, TableFull> {
        let mut table = PageTable::new();
        table.write_at(0, image)?;
        Ok(table)
    }

    /// The whole file as one contiguous buffer.
    pub fn to_bytes(&self) -> Vec<u8> {
        // A file longer than the address space has no buffer to go in, and
        // the allocation of `usize::MAX` bytes says so.
        let mut out = vec![0u8; usize::try_from(self.size).unwrap_or(usize::MAX)];
        self.read_at(0, &mut out);
        out
    }

    /// File size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// File size in pages, the last one counted whole when the file ends
    /// inside it. Read from the size: no node of the tree is visited.
    pub fn page_count(&self) -> u64 {
        ByteOffset(self.size).granules()
    }

    /// True when both tables are the same version: same root node, same size.
    pub fn ptr_eq(&self, other: &PageTable) -> bool {
        self.size == other.size && self.root.ptr_eq(&other.root)
    }

    /// A mark of the version this table is now, which does not keep it. O(1).
    ///
    /// If this table is the only holder of its root, its next write moves that
    /// one node, which it would have written to where it is.
    ///
    /// Not part of the stable API.
    #[doc(hidden)]
    pub fn mark(&self) -> VersionMark {
        VersionMark { root: self.root.weak(), size: self.size }
    }

    /// Copies bytes starting at `offset` into `buf`. Returns how many bytes
    /// were inside the file; the rest of `buf` is left untouched.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize {
        // The bytes of the file from `offset` on; none when it is at the end
        // or past it.
        let Some(in_file) = self.size.checked_sub(offset) else {
            return 0;
        };
        let len = buf.len().min(usize::try_from(in_file).unwrap_or(usize::MAX));
        let mut rest = &mut buf[..len];
        let at = ByteOffset(offset);
        // The first granule is entered at `within`, and each one after it at
        // its start.
        let (mut granule, mut within) = (at.granule(), at.within());
        while !rest.is_empty() {
            // `within` is below PAGE_SIZE, so nothing saturates here.
            let n = PAGE_SIZE.saturating_sub(within).min(rest.len());
            let (dst, after) = rest.split_at_mut(n);
            match self.root.get(granule) {
                Some(page) => dst.copy_from_slice(&page.data[within..][..n]),
                None => dst.fill(0),
            }
            rest = after;
            // What is left, if anything, starts the next granule: a pass
            // that stops short of the end of its granule has used up `rest`.
            // No pass after the first depends on `within`, so the loop ends
            // whatever that was.
            granule = granule.next();
            within = 0;
        }
        len
    }

    /// Writes `data` at `offset`, growing the file if needed.
    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<(), TableFull> {
        self.write(offset, data, None).map(|_| ())
    }

    /// Writes as [`PageTable::write_at`] does, for a caller that bounds the
    /// granules this table holds alone, and says with its answer how many
    /// granules the bytes that were written are in.
    ///
    /// `room` is how many granules the write may still allocate, and comes
    /// back less by those it did. A write allocates a granule where there
    /// is none, or where the one there is shared with another table. A
    /// granule this table already holds alone is written in place and needs
    /// no room.
    ///
    /// Neither does a write of the bytes a shared granule already holds:
    /// the granule stays shared. That is what a rollback writes when it
    /// puts back a page that never changed in the file, and a rollback has
    /// to succeed with no room left.
    ///
    /// `false` says the write stopped at a granule there was no room for.
    /// The granules before that one were written and the file ends no
    /// earlier than they do; nothing after them changed. The count is of
    /// the granules that were written to: all those the write covers when
    /// it was whole, and those before the one it stopped at when it was
    /// not.
    pub(crate) fn write_counting(
        &mut self,
        offset: u64,
        data: &[u8],
        room: &mut u64,
    ) -> Result<(bool, u64), TableFull> {
        self.write(offset, data, Some(room))
    }

    /// [`PageTable::write_counting`] without its count.
    #[cfg(test)]
    pub(crate) fn write_within(
        &mut self,
        offset: u64,
        data: &[u8],
        room: &mut u64,
    ) -> Result<bool, TableFull> {
        self.write_counting(offset, data, room).map(|(whole, _)| whole)
    }

    /// The writes above: whether all of `data` was written, and the
    /// granules what was written is in. `false` only with a `room`.
    fn write(
        &mut self,
        offset: u64,
        data: &[u8],
        mut room: Option<&mut u64>,
    ) -> Result<(bool, u64), TableFull> {
        if data.is_empty() {
            return Ok((true, 0));
        }
        // An end that no u64 holds is past any file this table can be.
        let end = ByteOffset(offset).checked_add(data.len()).ok_or(TableFull)?;
        let pages_needed = end.granules();
        if pages_needed > MAX_PAGES || !self.root.cover(pages_needed) {
            return Err(TableFull);
        }
        let mut rest = data;
        let at = ByteOffset(offset);
        // As in `read_at`: the first granule is entered at `within`, each
        // one after it at its start, and the loop ends whatever `within` was.
        let (mut granule, mut within) = (at.granule(), at.within());
        let mut written = 0_u64;
        while !rest.is_empty() {
            // `within` is below PAGE_SIZE, so nothing saturates here.
            let n = PAGE_SIZE.saturating_sub(within).min(rest.len());
            let (src, after) = rest.split_at(n);
            let slot = self.root.slot_mut(granule);
            // Whether the bytes land in a granule this table holds alone.
            let alone = slot.as_mut().is_some_and(|page| Arc::get_mut(page).is_some());
            let mut as_it_is = false;
            if !alone && let Some(room) = room.as_deref_mut() {
                if slot.as_ref().is_some_and(|page| page.data[within..][..n] == *src) {
                    as_it_is = true;
                } else if *room == 0 {
                    // What was written so far is in the file.
                    let done = data.len().saturating_sub(rest.len());
                    if done > 0
                        && let Some(so_far) = at.checked_add(done)
                    {
                        self.size = self.size.max(so_far.0);
                    }
                    return Ok((false, written));
                } else {
                    *room = room.saturating_sub(1);
                }
            }
            if as_it_is {
                // The granule holds these bytes and stays shared.
            } else if n == PAGE_SIZE {
                // Whole-granule write: never copy the old contents.
                match slot.as_mut().and_then(Arc::get_mut) {
                    Some(page) => page.data.copy_from_slice(src),
                    None => *slot = Some(Arc::new(Page::from_slice(src))),
                }
            } else {
                let page = slot.get_or_insert_with(|| Arc::new(Page::zeroed()));
                Arc::make_mut(page).data[within..][..n].copy_from_slice(src);
            }
            rest = after;
            written = written.saturating_add(1);
            // When something is left it goes to the next granule, one of
            // those the tree was made to cover above.
            granule = granule.next();
            within = 0;
        }
        self.size = self.size.max(end.0);
        Ok((true, written))
    }

    /// Sets the file size. Shrinking frees the granules past the new end.
    /// Growing leaves a hole that reads as zeros.
    pub fn truncate(&mut self, new_size: u64) -> Result<(), TableFull> {
        let end = ByteOffset(new_size);
        let pages_needed = end.granules();
        // Keep the invariant that the tree covers every index below `size`.
        if pages_needed > MAX_PAGES || !self.root.cover(pages_needed) {
            return Err(TableFull);
        }
        if new_size < self.size {
            if pages_needed < self.root.capacity() {
                self.root.truncate(Granule(pages_needed));
            }
            let tail = end.within();
            if tail != 0 {
                // Keep the invariant that bytes past the end are zero.
                let last = end.granule();
                if self.root.get(last).is_some()
                    && let Some(page) = self.root.slot_mut(last)
                {
                    Arc::make_mut(page).data[tail..].fill(0);
                }
            }
        }
        self.size = new_size;
        Ok(())
    }

    /// The one walk behind the functions below, which say what it finds:
    /// calls `each` with every index [`PageTable::changed_pages`] lists, in
    /// that order, until there is none left or `each` breaks. What it needs
    /// in memory follows the height of the tree, not how many there are.
    fn each_changed<B>(
        &self,
        other: &PageTable,
        mut each: impl FnMut(u64) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        if self.root.ptr_eq(&other.root) {
            return ControlFlow::Continue(());
        }
        let (ours, theirs) = (self.root.tallest(), other.root.tallest());
        ours.each_changed(Some(&theirs), 0, &mut each)
    }

    /// The indexes of the granules that are not one and the same granule in
    /// both tables, in ascending order. An index is left out when the two
    /// tables share the granule there, and when neither has one.
    ///
    /// Every granule whose bytes differ between the two files is in the
    /// list. One that holds the same bytes in both may be in it too:
    /// [`PageTable::write_at`] copies a shared granule whatever it writes
    /// there, the bytes it holds included. A write under a page quota does
    /// not: it leaves a shared granule that holds the bytes already as it
    /// is, and that one is not listed. The walk does not look into a
    /// subtree the two tables share, so what it costs follows what was
    /// written, not the size of the files.
    ///
    /// The sizes are not compared. A file that [`PageTable::truncate`] made
    /// longer has no granule in the part it gained, and nothing is listed
    /// for it.
    ///
    /// These are pages of [`PAGE_SIZE`] bytes, the unit this table copies.
    /// The pages of a SQLite database in the file may be of another size,
    /// and a granule in the list does not say that a row differs.
    ///
    /// While the walk lasts, each of the two roots has one more holder: a
    /// [`PageTable::stats`] taken on another thread in that time may count
    /// less as held by one of these tables alone.
    pub fn changed_pages(&self, other: &PageTable) -> Vec<u64> {
        let mut changed = Vec::new();
        // The pattern has one case: a walk that breaks with `Infallible`
        // never breaks.
        let ControlFlow::Continue(()) = self.each_changed(other, |index| {
            changed.push(index);
            ControlFlow::<Infallible>::Continue(())
        });
        changed
    }

    /// True when [`PageTable::changed_pages`] would list nothing. The walk
    /// ends at the first granule that is not shared, and no list is made.
    ///
    /// `true` says that each file holds the bytes of the other as far as
    /// both reach. It does not say that they end at one place: the sizes
    /// are not compared. `false` says that at some place the two do not
    /// have one and the same granule: it was written or cut off on one
    /// side, or they never had it in common. It does not say that a byte
    /// differs.
    pub(crate) fn shares_every_page(&self, other: &PageTable) -> bool {
        self.each_changed(other, |_| ControlFlow::Break(())).is_continue()
    }

    /// How many of the indexes [`PageTable::changed_pages`] would list are
    /// pages of this table, with no list made. Those past its end are not:
    /// they are pages `other` has and this table, which is shorter, has not.
    pub(crate) fn count_pages_not_shared_with(&self, other: &PageTable) -> u64 {
        let end = self.page_count();
        let mut count = 0_u64;
        let ControlFlow::Continue(()) = self.each_changed(other, |index| {
            count = count.saturating_add(u64::from(index < end));
            ControlFlow::<Infallible>::Continue(())
        });
        count
    }

    /// Counts what this table owns exclusively. Walks only unshared nodes.
    pub fn stats(&self) -> TableStats {
        let mut stats = TableStats { total_pages: self.page_count(), ..TableStats::default() };
        self.root.collect(&mut stats);
        stats
    }
}

#[cfg(test)]
#[expect(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    reason = "the model of the property test computes with offsets of a few megabytes"
)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const P: u64 = PAGE_SIZE as u64;

    fn read_all(table: &PageTable) -> Vec<u8> {
        table.to_bytes()
    }

    #[test]
    fn empty_table_reads_nothing() {
        let table = PageTable::new();
        let mut buf = [7u8; 16];
        assert_eq!(table.read_at(0, &mut buf), 0);
        assert_eq!(table.size(), 0);
    }

    #[test]
    fn write_then_read_across_granules() {
        let mut table = PageTable::new();
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        table.write_at(100, &data).unwrap();
        assert_eq!(table.size(), 10_100);
        let mut buf = vec![0u8; 10_000];
        assert_eq!(table.read_at(100, &mut buf), 10_000);
        assert_eq!(buf, data);
        let mut head = [1u8; 100];
        assert_eq!(table.read_at(0, &mut head), 100);
        assert_eq!(head, [0u8; 100]);
    }

    #[test]
    fn short_read_reports_available_bytes() {
        let mut table = PageTable::new();
        table.write_at(0, &[9u8; 10]).unwrap();
        let mut buf = [1u8; 32];
        assert_eq!(table.read_at(4, &mut buf), 6);
        assert_eq!(&buf[..6], &[9u8; 6]);
        assert_eq!(&buf[6..], &[1u8; 26]);
    }

    #[test]
    fn clone_is_isolated_both_ways() {
        let mut a = PageTable::new();
        a.write_at(0, &[1u8; PAGE_SIZE * 3]).unwrap();
        let mut b = a.clone();
        assert!(a.ptr_eq(&b));
        b.write_at(P, &[2u8; PAGE_SIZE]).unwrap();
        a.write_at(2 * P, &[3u8; 10]).unwrap();
        assert!(!a.ptr_eq(&b));

        let mut expect_a = vec![1u8; PAGE_SIZE * 3];
        expect_a[2 * PAGE_SIZE..2 * PAGE_SIZE + 10].fill(3);
        let mut expect_b = vec![1u8; PAGE_SIZE * 3];
        expect_b[PAGE_SIZE..2 * PAGE_SIZE].fill(2);
        assert_eq!(read_all(&a), expect_a);
        assert_eq!(read_all(&b), expect_b);
    }

    #[test]
    fn grows_to_four_levels_sparsely() {
        let mut table = PageTable::new();
        table.write_at(0, b"head").unwrap();
        // Past one leaf (128 KiB), two levels (4 MiB) and three (128 MiB).
        let far = 3 * (1u64 << 30) + 123;
        table.write_at(far, b"tail").unwrap();
        assert_eq!(table.size(), far + 4);
        let mut buf = [0u8; 4];
        assert_eq!(table.read_at(0, &mut buf), 4);
        assert_eq!(&buf, b"head");
        assert_eq!(table.read_at(far, &mut buf), 4);
        assert_eq!(&buf, b"tail");
        // The hole in between reads as zeros.
        let mut hole = [5u8; 64];
        assert_eq!(table.read_at(1 << 30, &mut hole), 64);
        assert_eq!(hole, [0u8; 64]);
        assert_eq!(table.stats().unique_pages, 2);
    }

    #[test]
    fn a_counted_write_takes_room_for_each_granule_it_allocates() {
        let mut base = PageTable::new();
        base.write_at(0, &[1u8; PAGE_SIZE * 4]).unwrap();
        let mut table = base.clone();
        let mut room = 10;
        // A granule shared with `base`, written whole: one allocated.
        assert_eq!(table.write_within(P, &[2u8; PAGE_SIZE], &mut room), Ok(true));
        assert_eq!((room, table.stats().unique_pages), (9, 1));
        // The same granule again, whole and in part: it is held alone now.
        assert_eq!(table.write_within(P, &[3u8; PAGE_SIZE], &mut room), Ok(true));
        assert_eq!(table.write_within(P + 7, b"part", &mut room), Ok(true));
        assert_eq!((room, table.stats().unique_pages), (9, 1));
        // Part of another shared granule, and a granule past the end.
        assert_eq!(table.write_within(2 * P + 5, b"part", &mut room), Ok(true));
        assert_eq!(table.write_within(9 * P, b"far", &mut room), Ok(true));
        assert_eq!((room, table.stats().unique_pages), (7, 3));
        // A write across three granules, one held alone and two shared.
        assert_eq!(table.write_within(P + 10, &[4u8; PAGE_SIZE * 2], &mut room), Ok(true));
        assert_eq!((room, table.stats().unique_pages), (6, 4));

        let mut expected = vec![1u8; PAGE_SIZE * 9 + 3];
        expected[PAGE_SIZE * 4..].fill(0);
        expected[PAGE_SIZE..PAGE_SIZE * 2].fill(3);
        expected[PAGE_SIZE + 7..PAGE_SIZE + 11].copy_from_slice(b"part");
        expected[PAGE_SIZE * 2 + 5..PAGE_SIZE * 2 + 9].copy_from_slice(b"part");
        expected[PAGE_SIZE + 10..PAGE_SIZE * 3 + 10].fill(4);
        expected[PAGE_SIZE * 9..].copy_from_slice(b"far");
        assert_eq!(read_all(&table), expected);
        assert_eq!(read_all(&base), vec![1u8; PAGE_SIZE * 4]);
    }

    #[test]
    fn a_counted_write_with_no_room_writes_in_place_and_nowhere_else() {
        let mut base = PageTable::new();
        base.write_at(0, &[1u8; PAGE_SIZE * 3]).unwrap();
        let mut table = base.clone();
        let mut room = 1;
        assert_eq!(table.write_within(0, &[2u8; PAGE_SIZE], &mut room), Ok(true));
        assert_eq!(room, 0);
        // The granule it holds alone takes writes with no room at all.
        assert_eq!(table.write_within(0, &[4u8; PAGE_SIZE], &mut room), Ok(true));
        assert_eq!(table.write_within(9, b"in place", &mut room), Ok(true));
        let mut expected = vec![1u8; PAGE_SIZE * 3];
        expected[..PAGE_SIZE].fill(4);
        expected[9..17].copy_from_slice(b"in place");
        assert_eq!(read_all(&table), expected);

        // A shared granule, whole and in part, and one that is not there,
        // inside the file's last granule's tree and far past it: refused,
        // and nothing changes, the size of the file included.
        let whole = [5u8; PAGE_SIZE];
        for (offset, data) in
            [(P, &whole[..]), (P + 1, &b"x"[..]), (3 * P, &b"new"[..]), (70 * P, &whole[..])]
        {
            assert_eq!(table.write_within(offset, data, &mut room), Ok(false), "at {offset}");
            assert_eq!(room, 0);
            assert_eq!(table.size(), 3 * P, "at {offset}");
            assert_eq!(read_all(&table), expected, "at {offset}");
            assert_eq!(table.stats().unique_pages, 1, "at {offset}");
        }
        // The limit of the table is still what an oversized write meets.
        assert_eq!(table.write_within(MAX_PAGES * P, b"x", &mut room), Err(TableFull));
        // And an empty write is no write.
        assert_eq!(table.write_within(P, &[], &mut room), Ok(true));
    }

    #[test]
    fn a_counted_write_of_the_bytes_that_are_there_needs_no_room() {
        let bytes: Vec<u8> = (0..PAGE_SIZE * 2).map(|i| (i % 251) as u8).collect();
        let mut base = PageTable::new();
        base.write_at(0, &bytes).unwrap();
        for start in [0, 5] {
            let mut table = base.clone();
            let mut room = start;
            // Whole, in part, and across the two granules.
            assert_eq!(table.write_within(0, &bytes[..PAGE_SIZE], &mut room), Ok(true));
            assert_eq!(table.write_within(100, &bytes[100..300], &mut room), Ok(true));
            assert_eq!(
                table.write_within(P - 8, &bytes[PAGE_SIZE - 8..][..16], &mut room),
                Ok(true)
            );
            // No room was taken, and every granule is still the one of `base`.
            assert_eq!(room, start);
            assert_eq!(table.stats().unique_pages, 0);
            assert_eq!(changed(&table, &base).0, Vec::<u64>::new());
            assert_eq!(read_all(&table), bytes);
        }
        // One byte that differs is a write like any other.
        let mut table = base.clone();
        let mut room = 0;
        let mut other = bytes[..PAGE_SIZE].to_vec();
        other[PAGE_SIZE - 1] ^= 1;
        assert_eq!(table.write_within(0, &other, &mut room), Ok(false));
        assert_eq!(table.write_within(P - 1, &other[PAGE_SIZE - 1..], &mut room), Ok(false));
        room = 1;
        assert_eq!(table.write_within(P - 1, &other[PAGE_SIZE - 1..], &mut room), Ok(true));
        assert_eq!((room, table.stats().unique_pages), (0, 1));
        assert_eq!(changed(&table, &base).0, vec![0]);
        // A hole reads as zeros and is not a granule: zeros written to it
        // are allocated, so they need room.
        let mut sparse = PageTable::new();
        sparse.truncate(4 * P).unwrap();
        assert_eq!(sparse.write_within(P, &[0u8; PAGE_SIZE], &mut 0), Ok(false));
        let mut room = 1;
        assert_eq!(sparse.write_within(P, &[0u8; PAGE_SIZE], &mut room), Ok(true));
        assert_eq!((room, sparse.stats().unique_pages), (0, 1));
        // Without a room, `write_at` copies a granule to write what it has.
        let mut plain = base.clone();
        plain.write_at(0, &bytes[..PAGE_SIZE]).unwrap();
        assert_eq!(plain.stats().unique_pages, 1);
    }

    #[test]
    fn a_counted_write_stops_at_the_granule_it_has_no_room_for() {
        let mut base = PageTable::new();
        base.write_at(0, &[1u8; PAGE_SIZE * 4]).unwrap();
        let mut table = base.clone();
        let mut room = 2;
        assert_eq!(table.write_within(0, &[9u8; PAGE_SIZE * 4], &mut room), Ok(false));
        assert_eq!((room, table.stats().unique_pages), (0, 2));
        let mut expected = vec![9u8; PAGE_SIZE * 2];
        expected.extend_from_slice(&[1u8; PAGE_SIZE * 2]);
        assert_eq!(read_all(&table), expected);

        // Past the end of the file the granules that were written are in
        // it, and the file ends where they do.
        let mut grown = PageTable::new();
        let mut room = 2;
        assert_eq!(grown.write_within(10, &[9u8; PAGE_SIZE * 3], &mut room), Ok(false));
        assert_eq!((room, grown.size()), (0, 2 * P));
        let mut expected = vec![9u8; PAGE_SIZE * 2];
        expected[..10].fill(0);
        assert_eq!(read_all(&grown), expected);
        // With nothing written the file does not grow to where the write
        // was aimed.
        let mut empty = PageTable::new();
        assert_eq!(empty.write_within(5 * P, b"x", &mut 0), Ok(false));
        assert_eq!(empty.size(), 0);
    }

    #[test]
    fn a_counted_write_says_how_many_granules_it_wrote_to() {
        let mut table = PageTable::new();
        let mut room = 3;
        // Whole granules, a write that crosses from one into the next, a
        // part of one, and nothing.
        assert_eq!(table.write_counting(0, &[1u8; PAGE_SIZE * 2], &mut room), Ok((true, 2)));
        assert_eq!(table.write_counting(P - 8, &[2u8; 16], &mut room), Ok((true, 2)));
        assert_eq!(table.write_counting(P + 9, b"part", &mut room), Ok((true, 1)));
        assert_eq!(table.write_counting(0, &[], &mut room), Ok((true, 0)));
        assert_eq!(room, 1);
        // Room for one granule more: a write of three stops after it.
        assert_eq!(table.write_counting(2 * P, &[3u8; PAGE_SIZE * 3], &mut room), Ok((false, 1)));
        assert_eq!((room, table.size()), (0, 3 * P));
        // With no room the granules the table holds alone are written to,
        // up to the first one it does not hold.
        assert_eq!(table.write_counting(P, &[4u8; PAGE_SIZE * 4], &mut room), Ok((false, 2)));
        assert_eq!(table.write_counting(7 * P, b"x", &mut room), Ok((false, 0)));
        // The bytes a shared granule holds are a write too: the granule
        // stays shared, and the count is of writes.
        let snapshot = table.clone();
        assert_eq!(table.write_counting(P, &[4u8; PAGE_SIZE * 2], &mut room), Ok((true, 2)));
        assert_eq!((room, table.stats().unique_pages), (0, 0));
        drop(snapshot);
    }

    #[test]
    fn rejects_writes_past_the_maximum() {
        let mut table = PageTable::new();
        let past = MAX_PAGES * P;
        assert_eq!(table.write_at(past, b"x"), Err(TableFull));
        assert_eq!(table.truncate(past + 1), Err(TableFull));
    }

    #[test]
    fn a_write_whose_end_overflows_is_refused_and_changes_nothing() {
        // `offset + len` does not fit in a u64. Before the end was computed
        // with a checked addition this panicked in a debug build and, in a
        // release build, wrapped to a small number: the call returned `Ok`
        // and wrote nothing.
        let mut table = PageTable::new();
        table.write_at(0, b"kept").unwrap();
        for (offset, len) in [(u64::MAX, 1), (u64::MAX - 1, 2), (u64::MAX - 3, 8), (u64::MAX, 4096)]
        {
            assert_eq!(table.write_at(offset, &vec![9u8; len]), Err(TableFull), "{offset}+{len}");
        }
        // The last byte a u64 can address is still far past the maximum.
        assert_eq!(table.write_at(u64::MAX - 1, &[9u8]), Err(TableFull));
        assert_eq!(table.size(), 4);
        assert_eq!(read_all(&table), b"kept");
    }

    #[test]
    fn reads_and_truncates_at_the_far_end_of_the_range() {
        let mut table = PageTable::new();
        table.write_at(0, b"kept").unwrap();
        let mut buf = [7u8; 8];
        assert_eq!(table.read_at(u64::MAX, &mut buf), 0);
        assert_eq!(table.read_at(u64::MAX - 3, &mut buf), 0);
        assert_eq!(buf, [7u8; 8]);
        assert_eq!(table.truncate(u64::MAX), Err(TableFull));
        // A read that starts inside the file and asks for more than is left.
        assert_eq!(table.read_at(2, &mut buf), 2);
        assert_eq!(&buf[..2], b"pt");
        assert_eq!(table.size(), 4);
    }

    #[test]
    fn the_largest_file_is_accepted_and_one_byte_more_is_not() {
        let mut table = PageTable::new();
        let last = MAX_PAGES * P - 1;
        table.write_at(last, b"z").unwrap();
        assert_eq!(table.size(), MAX_PAGES * P);
        let mut buf = [0u8; 2];
        assert_eq!(table.read_at(last, &mut buf), 1);
        assert_eq!(buf[0], b'z');
        assert_eq!(table.write_at(last, b"zz"), Err(TableFull));
        assert_eq!(table.stats().unique_pages, 1);
        table.truncate(MAX_PAGES * P).unwrap();
        assert_eq!(table.truncate(MAX_PAGES * P + 1), Err(TableFull));
    }

    #[test]
    fn truncate_frees_and_zeroes_the_tail() {
        let mut table = PageTable::new();
        table.write_at(0, &vec![7u8; PAGE_SIZE * 600]).unwrap();
        assert_eq!(table.stats().unique_pages, 600);
        table.truncate(P + 10).unwrap();
        assert_eq!(table.size(), P + 10);
        assert_eq!(table.stats().unique_pages, 2);
        // Growing again must expose zeros, not the old bytes.
        table.truncate(3 * P).unwrap();
        let bytes = read_all(&table);
        assert!(bytes[..PAGE_SIZE + 10].iter().all(|&b| b == 7));
        assert!(bytes[PAGE_SIZE + 10..].iter().all(|&b| b == 0));
    }

    #[test]
    fn growing_truncate_past_one_leaf_reads_zeros() {
        // Found by the property test: the hole must be covered by the tree.
        let mut table = PageTable::new();
        table.truncate(2 * 1024 * 1024 + 1).unwrap();
        let bytes = read_all(&table);
        assert_eq!(bytes.len(), 2 * 1024 * 1024 + 1);
        // Compared whole, not byte by byte: Miri takes minutes to walk two
        // megabytes and no time to compare them.
        assert!(bytes == vec![0u8; bytes.len()]);
        assert_eq!(table.stats().unique_pages, 0);
    }

    #[test]
    fn truncate_does_not_disturb_a_clone() {
        let mut a = PageTable::new();
        a.write_at(0, &vec![4u8; PAGE_SIZE * 700]).unwrap();
        let b = a.clone();
        a.truncate(5).unwrap();
        assert_eq!(read_all(&a), vec![4u8; 5]);
        assert_eq!(read_all(&b), vec![4u8; PAGE_SIZE * 700]);
    }

    #[test]
    fn stats_count_only_unshared_memory() {
        let mut a = PageTable::new();
        a.write_at(0, &vec![1u8; PAGE_SIZE * 1000]).unwrap();
        let mut b = a.clone();
        assert_eq!(b.stats().unique_pages, 0);
        assert_eq!(b.stats().unique_nodes, 0);
        b.write_at(0, &[2u8; 1]).unwrap();
        let stats = b.stats();
        assert_eq!(stats.unique_pages, 1);
        // One node per level was path-copied.
        let levels = (1..).find(|h| 1u64 << (h * FANOUT_BITS) >= 1000).unwrap();
        assert_eq!(stats.unique_nodes, levels as usize);
        assert_eq!(stats.total_pages, 1000);
    }

    #[test]
    fn the_pages_of_a_file_are_counted_from_its_size() {
        let mut table = PageTable::new();
        assert_eq!(table.page_count(), 0, "an empty file");
        table.write_at(0, &[1]).unwrap();
        assert_eq!(table.page_count(), 1, "one byte");
        table.write_at(0, &vec![1; PAGE_SIZE]).unwrap();
        assert_eq!(table.page_count(), 1, "one page exactly");
        table.write_at(P, &[1]).unwrap();
        assert_eq!(table.page_count(), 2, "one byte into the second page");
        // A write far past the end: the pages between hold nothing and are
        // pages of the file all the same.
        table.write_at(10 * P, &[1]).unwrap();
        assert_eq!(table.page_count(), 11, "a file with a hole");
        table.truncate(3 * P + 1).unwrap();
        assert_eq!(table.page_count(), 4, "cut inside the fourth page");
        table.truncate(3 * P).unwrap();
        assert_eq!(table.page_count(), 3, "cut at the end of the third");
        // What a table shares has no part in it.
        let shared = table.clone();
        assert_eq!((shared.page_count(), table.page_count()), (3, 3));
        assert_eq!(table.stats().total_pages, 3);
        table.truncate(0).unwrap();
        assert_eq!((shared.page_count(), table.page_count()), (3, 0));
    }

    #[test]
    fn a_file_that_fills_a_tree_exactly_adds_no_level() {
        // Found by cargo-mutants: a tree one level taller than the file
        // needs reads the same and holds one node more.
        let full = FANOUT as u64 * P;
        let mut written = PageTable::new();
        written.write_at(full - 1, &[1]).unwrap();
        assert_eq!(written.stats().unique_nodes, 1, "one leaf holds {FANOUT} pages");
        written.write_at(full, &[1]).unwrap();
        assert_eq!(written.stats().unique_nodes, 3, "a root over two leaves");

        let mut grown = PageTable::new();
        grown.truncate(full).unwrap();
        assert_eq!(grown.stats().unique_nodes, 1, "one leaf covers {FANOUT} pages");
        grown.truncate(full + 1).unwrap();
        assert_eq!(grown.stats().unique_nodes, 2, "a root over the leaf, and a hole");
    }

    #[test]
    fn a_truncate_to_the_size_a_file_has_copies_nothing() {
        // Found by cargo-mutants: zeroing the tail of the last page again
        // changes no byte, and copies the page when another table holds it.
        let mut a = PageTable::new();
        a.write_at(0, &vec![5u8; PAGE_SIZE + 10]).unwrap();
        let mut b = a.clone();
        b.truncate(P + 10).unwrap();
        let stats = b.stats();
        assert_eq!((stats.unique_pages, stats.unique_nodes), (0, 0));
        assert!(b.ptr_eq(&a));
        drop(a);
        assert_eq!(read_all(&b), vec![5u8; PAGE_SIZE + 10]);
    }

    #[test]
    fn a_cut_inside_the_last_page_a_tree_has_room_for_copies_nothing() {
        // Found by cargo-mutants: with `<=` for `<` in `truncate`, a file
        // that needs every page its tree has room for is cut as if some
        // had to go. None has, and the root was copied when another table
        // held it. Random sizes meet this in most runs and not in all.
        // The last page is a hole: one that is there has its tail zeroed,
        // which copies the way to it. Six levels hold more than a file can.
        for levels in 1..=5 {
            let full = (1u64 << (levels * FANOUT_BITS)) * P;
            let mut a = PageTable::new();
            a.write_at(0, &[1]).unwrap();
            a.truncate(full).unwrap();
            let mut b = a.clone();
            b.truncate(full - 10).unwrap();
            assert_eq!(b.size(), full - 10);
            assert!(b.root.ptr_eq(&a.root), "{levels} levels: the root was copied");
            assert_eq!(b.stats().unique_nodes, 0, "{levels} levels");
        }
    }

    #[test]
    fn an_offset_is_a_granule_and_a_place_inside_it() {
        // Found by cargo-mutants: with `+` for `%` in `ByteOffset::within`
        // the place is past the end of the granule, and a read or a write
        // that started there copied nothing and never ended. Their loops
        // now end whatever the place is; this says what it is.
        let cases = [
            (0, 0, 0),
            (1, 0, 1),
            (P - 1, 0, PAGE_SIZE - 1),
            (P, 1, 0),
            (P + 1, 1, 1),
            (20_000 * P + 4_000, 20_000, 4_000),
            (MAX_PAGES * P - 1, MAX_PAGES - 1, PAGE_SIZE - 1),
            (u64::MAX, u64::MAX / P, PAGE_SIZE - 1),
        ];
        for (offset, granule, within) in cases {
            let at = ByteOffset(offset);
            assert_eq!((at.granule().0, at.within()), (granule, within), "offset {offset}");
        }
        assert_eq!(Granule(31).next().0, 32);
        assert_eq!(Granule(u64::MAX).next().0, u64::MAX, "the last index has none after it");
    }

    /// What `changed_pages` answers, and how many nodes it looked into to
    /// find it. Whichever table is asked, the answer is the same, and the
    /// two other uses of the walk agree with it: the count is of that list
    /// up to the end of the table asked, and looks into the same nodes, and
    /// every page is shared when the list is empty.
    fn changed(a: &PageTable, b: &PageTable) -> (Vec<u64>, u64) {
        probe::take_nodes_walked();
        let changed = a.changed_pages(b);
        let walked = probe::take_nodes_walked();
        assert_eq!(b.changed_pages(a), changed, "asked the other way round");
        assert_eq!(probe::take_nodes_walked(), walked, "nodes looked into the other way round");
        for (x, y) in [(a, b), (b, a)] {
            let own = changed.iter().filter(|&&index| index < x.page_count()).count();
            assert_eq!(x.count_pages_not_shared_with(y), own as u64);
            assert_eq!(probe::take_nodes_walked(), walked, "nodes the count looked into");
            assert_eq!(first_change(x, y).0, !changed.is_empty());
        }
        (changed, walked)
    }

    /// Whether there is a page the two tables do not share, and how many
    /// nodes were looked into to know it.
    fn first_change(a: &PageTable, b: &PageTable) -> (bool, u64) {
        probe::take_nodes_walked();
        let shared = a.shares_every_page(b);
        (!shared, probe::take_nodes_walked())
    }

    /// The levels above a tree of `levels` levels that the walk passes
    /// through on its way down from the tallest kind of root.
    fn above(levels: u64) -> u64 {
        7 - levels
    }

    /// The nodes the walk looks into when one tree is a single leaf and the
    /// other grew out of it to `levels` levels and then wrote one page far
    /// from that leaf: one at each level above the leaf, where the two
    /// trees have a node each, and the path from the root down to the page.
    fn grown_from_a_leaf(levels: u64) -> u64 {
        6 + (levels - 1)
    }

    #[test]
    fn tables_with_one_root_have_no_changed_page_and_nothing_is_walked() {
        let mut a = PageTable::new();
        assert_eq!(changed(&a, &a), (vec![], 0));
        a.write_at(0, &vec![1u8; PAGE_SIZE * 600]).unwrap();
        let mut b = a.clone();
        assert_eq!(changed(&a, &b), (vec![], 0));
        assert_eq!(changed(&b, &a), (vec![], 0));
        // Longer by a hole, and still the same tree: sizes are not compared.
        b.truncate(700 * P).unwrap();
        assert!(!a.ptr_eq(&b));
        assert_eq!(changed(&a, &b), (vec![], 0));
    }

    #[test]
    fn a_written_page_is_the_one_reported_and_only_its_path_is_walked() {
        // 2,000 pages: a root over two nodes over 63 leaves, three levels.
        let mut a = PageTable::new();
        a.write_at(0, &vec![1u8; PAGE_SIZE * 2_000]).unwrap();
        let mut b = a.clone();
        b.write_at(1_234 * P + 7, &[2]).unwrap();
        let path = above(3) + 3;
        assert_eq!(changed(&a, &b), (vec![1_234], path));
        assert_eq!(changed(&b, &a), (vec![1_234], path));

        // Three more, two of them in one leaf: two more leaves and one more
        // node of the middle level are on the way.
        for page in [3, 5, 1_999] {
            b.write_at(page * P, &[2u8; PAGE_SIZE]).unwrap();
        }
        assert_eq!(changed(&a, &b), (vec![3, 5, 1_234, 1_999], path + 3));
        assert_eq!(changed(&b, &a), (vec![3, 5, 1_234, 1_999], path + 3));
    }

    #[test]
    fn whether_a_page_changed_is_known_at_the_first_that_did() {
        // Three levels, and no page in common: the list goes through a
        // root, two nodes and 35 leaves, the question through one path.
        let mut a = PageTable::new();
        a.write_at(0, &vec![1u8; PAGE_SIZE * 1_100]).unwrap();
        let mut b = PageTable::new();
        b.write_at(0, &vec![1u8; PAGE_SIZE * 1_100]).unwrap();
        let path = above(3) + 3;
        assert_eq!(changed(&a, &b), ((0..1_100).collect(), above(3) + 38));
        assert_eq!(first_change(&a, &b), (true, path));
        assert_eq!(first_change(&b, &a), (true, path));

        // The first page that changed is far into the file. The subtrees
        // before it are shared, and those after it do not matter.
        let mut c = a.clone();
        c.write_at(700 * P, &vec![2u8; PAGE_SIZE * 350]).unwrap();
        assert_eq!(changed(&a, &c).0, (700..1_050).collect::<Vec<_>>());
        assert_eq!(first_change(&a, &c), (true, path));
        assert_eq!(first_change(&c, &a), (true, path));

        // One table has no page at all.
        let empty = PageTable::new();
        assert_eq!(changed(&a, &empty).0.len(), 1_100);
        assert_eq!(first_change(&a, &empty), (true, path));
        assert_eq!(first_change(&empty, &a), (true, path));
    }

    #[test]
    fn a_walk_that_was_ended_asks_nothing_more() {
        // 70 pages in three leaves, against a table with pages of its own
        // and against one with none. Ended inside a leaf, at the end of
        // one, at the start of the next and at the last page.
        let mut a = PageTable::new();
        a.write_at(0, &vec![1u8; PAGE_SIZE * 70]).unwrap();
        let mut b = PageTable::new();
        b.write_at(0, &vec![1u8; PAGE_SIZE * 70]).unwrap();
        let empty = PageTable::new();
        for (x, y) in [(&a, &b), (&a, &empty), (&empty, &a)] {
            for last in [0, 5, 31, 32, 69] {
                let mut asked = Vec::new();
                let end = x.each_changed(y, |index| {
                    asked.push(index);
                    if index == last {
                        ControlFlow::Break(index)
                    } else {
                        ControlFlow::Continue(())
                    }
                });
                assert_eq!(end, ControlFlow::Break(last));
                assert_eq!(asked, (0..=last).collect::<Vec<_>>(), "ended at {last}");
            }
        }
    }

    #[test]
    fn a_node_copied_with_no_page_written_is_walked_and_is_no_change() {
        // Pages 0 and 64, and a hole up to page 100: a root over the first
        // leaf and the third.
        let mut a = PageTable::new();
        a.write_at(0, &[1]).unwrap();
        a.write_at(64 * P, &[1]).unwrap();
        a.truncate(100 * P).unwrap();
        // A cut inside the hole copies the root and the third leaf, and
        // drops no page.
        let mut b = a.clone();
        b.truncate(90 * P).unwrap();
        assert_eq!((b.stats().unique_nodes, b.stats().unique_pages), (2, 0));
        assert_eq!(changed(&a, &b), (vec![], above(2) + 2));
        assert_eq!(first_change(&a, &b), (false, above(2) + 2));
        assert_eq!(first_change(&b, &a), (false, above(2) + 2));
        // The walk goes on past that leaf to a page that did change.
        b.write_at(999 * P, &[1]).unwrap();
        assert_eq!(changed(&a, &b), (vec![999], above(2) + 3));
        assert_eq!(first_change(&a, &b), (true, above(2) + 3));
        assert_eq!(first_change(&b, &a), (true, above(2) + 3));

        // A leaf that only one table has, with no page left in it, and a
        // tall tree with nothing in it at all.
        let mut hollow = PageTable::new();
        hollow.write_at(40 * P, &[1]).unwrap();
        hollow.truncate(35 * P).unwrap();
        assert_eq!((hollow.stats().unique_nodes, hollow.stats().unique_pages), (3, 0));
        let mut emptied = PageTable::new();
        emptied.write_at(20_000 * P, &[1]).unwrap();
        emptied.truncate(0).unwrap();
        let new = PageTable::new();
        for (x, y) in [(&hollow, &emptied), (&hollow, &new), (&emptied, &new)] {
            assert_eq!(changed(x, y).0, Vec::<u64>::new());
        }
    }

    #[test]
    fn a_write_of_the_bytes_that_were_there_is_reported() {
        let mut a = PageTable::new();
        a.write_at(0, &vec![1u8; PAGE_SIZE * 3]).unwrap();
        let mut b = a.clone();
        b.write_at(P, &[1u8; PAGE_SIZE]).unwrap();
        b.write_at(2 * P + 9, &[1]).unwrap();
        assert_eq!(read_all(&a), read_all(&b));
        assert_eq!(changed(&a, &b).0, vec![1, 2]);
    }

    #[test]
    fn trees_of_two_heights_meet_at_the_node_one_grew_from() {
        // One leaf, and a clone of it that grows by two levels.
        let mut low = PageTable::new();
        low.write_at(0, &vec![1u8; PAGE_SIZE * 3]).unwrap();
        let mut tall = low.clone();
        let far = 20_000;
        tall.write_at(far * P, &[2]).unwrap();
        // No look into the leaf the two share.
        assert_eq!(changed(&low, &tall), (vec![far], grown_from_a_leaf(3)));
        assert_eq!(changed(&tall, &low), (vec![far], grown_from_a_leaf(3)));

        // A write below the old end reaches into the shared leaf.
        tall.write_at(2 * P, &[3]).unwrap();
        assert_eq!(changed(&low, &tall).0, vec![2, far]);
        assert_eq!(changed(&tall, &low).0, vec![2, far]);

        // Cut back to the size it had: the page past it is gone, and the
        // tree stays tall.
        tall.truncate(3 * P).unwrap();
        assert_eq!(changed(&low, &tall).0, vec![2]);
        assert_eq!(changed(&tall, &low).0, vec![2]);
    }

    #[test]
    fn a_page_only_one_table_has_is_reported_and_a_hole_is_not() {
        let empty = PageTable::new();
        let mut sparse = PageTable::new();
        for page in [0, 1, 40, 5_000] {
            sparse.write_at(page * P, &[9]).unwrap();
        }
        assert_eq!(changed(&empty, &sparse).0, vec![0, 1, 40, 5_000]);
        assert_eq!(changed(&sparse, &empty).0, vec![0, 1, 40, 5_000]);

        // Two tables that never had anything in common share no page, even
        // where they hold the same bytes; where both have a hole there is
        // nothing to report.
        let mut other = PageTable::new();
        for page in [1, 2, 5_000] {
            other.write_at(page * P, &[9]).unwrap();
        }
        assert_eq!(changed(&sparse, &other).0, vec![0, 1, 2, 40, 5_000]);
        assert_eq!(changed(&other, &sparse).0, vec![0, 1, 2, 40, 5_000]);
    }

    #[test]
    fn a_cut_is_reported_page_by_page() {
        let mut a = PageTable::new();
        a.write_at(0, &vec![1u8; PAGE_SIZE * 70]).unwrap();
        let mut b = a.clone();
        // Inside page 66: its tail is zeroed on a copy, and three are gone.
        b.truncate(66 * P + 10).unwrap();
        assert_eq!(changed(&a, &b).0, vec![66, 67, 68, 69]);
        assert_eq!(changed(&b, &a).0, vec![66, 67, 68, 69]);
        // At the end of a page nothing is zeroed.
        let mut c = a.clone();
        c.truncate(68 * P).unwrap();
        assert_eq!(changed(&a, &c).0, vec![68, 69]);
        assert_eq!(changed(&b, &c).0, vec![66, 67]);
    }

    #[test]
    fn the_last_page_of_the_largest_file_has_its_own_index() {
        let mut a = PageTable::new();
        a.write_at(0, &[1]).unwrap();
        let mut b = a.clone();
        b.write_at(MAX_PAGES * P - 1, &[1]).unwrap();
        // Six levels reach the limit.
        assert_eq!(changed(&a, &b), (vec![MAX_PAGES - 1], grown_from_a_leaf(6)));
        assert_eq!(changed(&b, &a), (vec![MAX_PAGES - 1], grown_from_a_leaf(6)));
    }

    fn hash_of(mark: &VersionMark) -> u64 {
        let mut state = std::hash::DefaultHasher::new();
        mark.hash(&mut state);
        state.finish()
    }

    /// Whether the two marks are equal, asked both ways round, and that equal
    /// ones have one hash.
    fn same(a: &VersionMark, b: &VersionMark) -> bool {
        let (equal, the_other_way) = (a == b, b == a);
        assert_eq!(equal, the_other_way);
        assert!(a != b || hash_of(a) == hash_of(b), "one version and two hashes");
        a == b
    }

    /// A table of `levels` levels with a page at each end.
    fn with_levels(levels: u32) -> PageTable {
        let mut table = PageTable::new();
        table.write_at(0, &[1]).unwrap();
        if levels > 1 {
            table.write_at((1u64 << ((levels - 1) * FANOUT_BITS)) * P, &[1]).unwrap();
        }
        assert_eq!(bits(&table), levels * FANOUT_BITS);
        table
    }

    fn bits(table: &PageTable) -> u32 {
        on_root!(&table.root, n => bits_of(n))
    }

    #[test]
    fn marks_of_empty_tables_are_told_apart() {
        // A table with no page has a root all the same.
        let (one, two) = (PageTable::new(), PageTable::new());
        assert!(!one.ptr_eq(&two) && !same(&one.mark(), &two.mark()));
        assert!(same(&one.mark(), &one.mark()));
        assert!(same(&one.mark(), &one.clone().mark()));
        assert!(same(&one.mark(), &one.mark().clone()));
        // One that was emptied is not the one it was before it was filled.
        let mut filled = one.clone();
        filled.write_at(0, &[1]).unwrap();
        filled.truncate(0).unwrap();
        assert_eq!(filled.size(), one.size());
        assert!(!filled.ptr_eq(&one) && !same(&filled.mark(), &one.mark()));
    }

    #[test]
    fn marks_of_one_root_and_two_sizes_differ() {
        for levels in 1..=5 {
            // A hole at the end: a change of the size alone copies no root.
            let full = (1u64 << (levels * FANOUT_BITS)) * P;
            let mut table = with_levels(levels);
            table.truncate(full).unwrap();
            let (long, at) = (table.mark(), table.root.addr());
            table.truncate(full - 10).unwrap();
            let short = table.mark();
            assert_eq!(table.root.addr(), at, "{levels} levels: the root was copied");
            assert!(!same(&long, &short), "{levels} levels");
            // In the same page, with as many whole pages before it.
            table.truncate(full - 20).unwrap();
            assert_eq!(table.root.addr(), at, "{levels} levels: the root was copied");
            assert!(!same(&short, &table.mark()), "{levels} levels");
            // Longer again, by the way it came: the same root and size, so
            // the same version, as `ptr_eq` has it.
            table.truncate(full).unwrap();
            assert!(same(&long, &table.mark()) && !same(&short, &table.mark()));
        }
    }

    /// What a value gives to a hasher, as it is: two that differ here have
    /// two hashes, but for a collision of the hasher.
    #[derive(Default)]
    struct Given(Vec<u8>);

    impl Hasher for Given {
        fn write(&mut self, bytes: &[u8]) {
            self.0.extend_from_slice(bytes);
        }

        fn finish(&self) -> u64 {
            unreachable!("what was given is what is looked at")
        }
    }

    /// Equal marks have one hash whatever it is made of, also of nothing. But
    /// a map by marks would then look through all of them each time.
    #[test]
    fn the_hash_of_a_mark_is_of_the_root_and_of_the_size() {
        fn hashes(marks: &[VersionMark]) -> usize {
            let given = marks.iter().map(|mark| {
                let mut state = Given::default();
                mark.hash(&mut state);
                state.0
            });
            given.collect::<std::collections::HashSet<_>>().len()
        }
        // One size and many roots, which are all alive, so no two are at one
        // address.
        let tables: Vec<PageTable> = (0..100).map(|_| with_levels(1)).collect();
        let marks: Vec<VersionMark> = tables.iter().map(PageTable::mark).collect();
        assert!(tables.iter().all(|table| table.size() == tables[0].size()));
        assert_eq!(hashes(&marks), 100, "the root is not in the hash");
        // One root and many sizes: a hole at the end of all it has room for.
        let full = (1u64 << FANOUT_BITS) * P;
        let mut table = with_levels(1);
        table.truncate(full).unwrap();
        let at = table.root.addr();
        let cut = |by| {
            table.truncate(full - by).unwrap();
            assert_eq!(table.root.addr(), at, "the root was copied");
            table.mark()
        };
        let marks: Vec<VersionMark> = (0..100).map(cut).collect();
        assert_eq!(hashes(&marks), 100, "the size is not in the hash");
    }

    /// What marks are for. The table is the only holder of the version that
    /// was marked, so without the mark its root is written where it is, and
    /// the next version has the address of the one that is gone.
    #[test]
    fn a_version_written_over_is_not_the_one_that_was_marked() {
        type Change = fn(&mut PageTable);
        let changes: [(&str, Change); 5] = [
            ("a write", |table| table.write_at(0, &[2]).unwrap()),
            ("a write of a page", |table| table.write_at(0, &[2; PAGE_SIZE]).unwrap()),
            ("a write with room", |table| {
                assert_eq!(table.write_within(1, &[2], &mut 9), Ok(true));
            }),
            ("a cut", |table| table.truncate(1).unwrap()),
            // It ends where it began, with a byte that was zeroed.
            ("a cut and a growth", |table| {
                let size = table.size();
                table.truncate(0).unwrap();
                table.truncate(size).unwrap();
            }),
        ];
        for levels in 1..=6 {
            for (what, change) in changes {
                let mut table = with_levels(levels);
                table.write_at(0, &[7; 20]).unwrap();
                let at = table.root.addr();
                change(&mut table);
                assert_eq!(table.root.addr(), at, "{what}: without a mark it is in place");

                let snapshot = table.clone();
                let marks = [snapshot.mark(), table.mark()];
                assert!(same(&marks[0], &marks[1]));
                drop(snapshot);
                let (pages, nodes) = (table.stats().unique_pages, table.stats().unique_nodes);
                table.write_at(0, &[7; 20]).unwrap();
                let before = [&marks[0], &marks[1], &table.mark()].map(VersionMark::clone);
                change(&mut table);
                for mark in &before {
                    assert!(!same(mark, &table.mark()), "{levels} levels, {what}");
                }
                assert!(marks[0].root.upgrade().is_none(), "the version is gone");
                // The node was moved and nothing was copied: the table has
                // what it had, and holds all of it alone.
                if what.starts_with("a write") {
                    let stats = table.stats();
                    assert_eq!((stats.unique_pages, stats.unique_nodes), (pages, nodes));
                }
            }
        }
    }

    #[test]
    fn a_marked_version_that_grows_a_level_is_another() {
        let mut table = with_levels(1);
        let mut marks = vec![table.mark()];
        for levels in 1..=6 {
            // By a hole, and then by a page: both put a root on top.
            for by_a_page in [false, true] {
                let mut grown = table.clone();
                let end = (1u64 << (levels * FANOUT_BITS)) * P;
                if levels == 6 {
                    // Six levels hold more than a file can.
                    grown.write_at(MAX_PAGES * P - 1, &[1]).unwrap();
                } else if by_a_page {
                    grown.write_at(end, &[1]).unwrap();
                } else {
                    grown.truncate(end + 1).unwrap();
                }
                for mark in &marks {
                    assert!(!same(mark, &grown.mark()), "{levels} levels and one more");
                }
                marks.push(grown.mark());
                if by_a_page {
                    // The root of the version before is a node of this tree
                    // now, held by it alone, and is written there.
                    table = grown;
                    table.write_at(0, &[9]).unwrap();
                    assert!(marks.iter().all(|mark| !same(mark, &table.mark())));
                    marks.push(table.mark());
                }
            }
        }
        assert!(same(marks.last().unwrap(), &table.mark()));
    }

    #[test]
    fn a_mark_keeps_no_node_and_no_page() {
        for levels in 1..=6 {
            let table = with_levels(levels);
            let page = Arc::downgrade(table.clone().root.slot_mut(Granule(0)).as_ref().unwrap());
            let mark = table.mark();
            assert_eq!(table.stats().unique_nodes, unique_path(levels), "it is no holder");
            assert!(mark.root.upgrade().is_some());
            drop(table);
            assert!(mark.root.upgrade().is_none(), "{levels} levels: the root is there");
            assert!(page.upgrade().is_none(), "{levels} levels: a page is there");
            assert!(same(&mark, &mark.clone()));
        }
    }

    /// The nodes of [`with_levels`]: a root over two paths down to a leaf.
    fn unique_path(levels: u32) -> usize {
        1 + 2 * (levels as usize - 1)
    }

    #[test]
    fn marks_are_made_and_let_go_on_several_threads_while_the_table_is_written() {
        let rounds: u32 = if cfg!(miri) { 5 } else { 500 };
        let mut table = with_levels(2);
        let first = table.mark();
        let (give, take) = std::sync::mpsc::channel::<(PageTable, VersionMark)>();
        let take = std::sync::Mutex::new(take);
        std::thread::scope(|scope| {
            let (take, first) = (&take, &first);
            for _ in 0..3 {
                scope.spawn(move || {
                    loop {
                        let next = take.lock().unwrap().recv();
                        let Ok((snapshot, mark)) = next else { break };
                        let own = snapshot.mark();
                        // The snapshot goes here, while the table is written.
                        drop(snapshot);
                        assert!(same(&own, &mark) && !same(&own, first));
                    }
                });
            }
            let mut last = first.clone();
            for round in 0..rounds {
                table.write_at(0, &[round as u8]).unwrap();
                let mark = table.mark();
                assert!(!same(&mark, &last), "round {round}");
                give.send((table.clone(), mark.clone())).unwrap();
                last = mark;
            }
            drop(give);
        });
    }

    #[derive(Debug, Clone)]
    enum Op {
        Write { table: usize, offset: u64, data: Vec<u8> },
        Truncate { table: usize, size: u64 },
        Fork { src: usize, dst: usize },
        Reset { table: usize },
    }

    // Offsets reach past two levels of the tree (32 pages to a leaf, 1,024
    // to the level above) so that it grows and its nodes are path-copied.
    // Under Miri a megabyte is slow to compare, and 64 pages still cross a
    // leaf and grow the tree.
    const MAX_OFFSET: u64 = if cfg!(miri) { 64 * P } else { 3 << 20 };
    const TABLES: usize = 4;
    /// One more than the longest list of operations in a case.
    const MAX_OPS: usize = if cfg!(miri) { 12 } else { 40 };

    #[cfg(not(miri))]
    fn data_strategy() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            proptest::collection::vec(any::<u8>(), 1..64),
            proptest::collection::vec(any::<u8>(), PAGE_SIZE..=PAGE_SIZE),
            proptest::collection::vec(any::<u8>(), 1..3 * PAGE_SIZE),
        ]
    }

    /// Under Miri: the same lengths, filled from one drawn byte. Drawing
    /// twelve thousand bytes one at a time takes Miri minutes, and what the
    /// bytes are does not change which code runs.
    #[cfg(miri)]
    fn data_strategy() -> impl Strategy<Value = Vec<u8>> {
        let len = prop_oneof![1..64usize, PAGE_SIZE..=PAGE_SIZE, 1..3 * PAGE_SIZE];
        (any::<u8>(), len).prop_map(|(first, len)| {
            (0..len).map(|i| first.wrapping_add((i % 251) as u8)).collect()
        })
    }

    fn op_strategy() -> impl Strategy<Value = Op> {
        let aligned = (0..MAX_OFFSET / P).prop_map(|p| p * P);
        let offset = prop_oneof![aligned, 0..MAX_OFFSET];
        let data = data_strategy();
        prop_oneof![
            6 => (0..TABLES, offset, data)
                .prop_map(|(table, offset, data)| Op::Write { table, offset, data }),
            2 => (0..TABLES, 0..MAX_OFFSET).prop_map(|(table, size)| Op::Truncate { table, size }),
            3 => (0..TABLES, 0..TABLES).prop_map(|(src, dst)| Op::Fork { src, dst }),
            1 => (0..TABLES).prop_map(|table| Op::Reset { table }),
        ]
    }

    fn model_write(model: &mut Vec<u8>, offset: u64, data: &[u8]) {
        let end = offset as usize + data.len();
        if model.len() < end {
            model.resize(end, 0);
        }
        model[offset as usize..end].copy_from_slice(data);
    }

    /// The bytes of a page of a file as `changed_pages` compares them: what
    /// the file holds there, and zeros from its end to the end of the page.
    fn model_page(model: &[u8], page: usize) -> [u8; PAGE_SIZE] {
        let from = (page * PAGE_SIZE).min(model.len());
        let to = (from + PAGE_SIZE).min(model.len());
        let mut bytes = [0; PAGE_SIZE];
        bytes[..to - from].copy_from_slice(&model[from..to]);
        bytes
    }

    /// Under Miri: a few cases, and no file of earlier failures, which Miri
    /// does not let a test open.
    fn config() -> ProptestConfig {
        if cfg!(miri) {
            ProptestConfig { cases: 6, failure_persistence: None, ..ProptestConfig::default() }
        } else {
            ProptestConfig { cases: 64, ..ProptestConfig::default() }
        }
    }

    proptest! {
        #![proptest_config(config())]

        /// A counted write among tables that share granules. It takes the
        /// room it says, to the granule: the table holds alone exactly that
        /// many more. With room for all of it, it writes what `write_at`
        /// writes. With less it writes the start of the data, up to the end
        /// of a granule, and nothing else.
        #[test]
        fn a_counted_write_matches_the_model_and_its_count(
            ops in proptest::collection::vec((op_strategy(), 0..5u64, any::<bool>()), 1..MAX_OPS),
        ) {
            let mut tables: Vec<PageTable> = (0..TABLES).map(|_| PageTable::new()).collect();
            let mut models: Vec<Vec<u8>> = vec![Vec::new(); TABLES];
            for (op, little, plenty) in ops {
                match op {
                    Op::Write { table, offset, data } => {
                        let start = if plenty { u64::MAX } else { little };
                        let mut room = start;
                        let held = tables[table].stats().unique_pages as u64;
                        let whole = tables[table].write_within(offset, &data, &mut room).unwrap();
                        prop_assert!(room <= start);
                        let now = tables[table].stats().unique_pages as u64;
                        prop_assert_eq!(now, held + (start - room), "room taken and granules held");
                        prop_assert!(whole || room == 0, "stopped with room left");
                        prop_assert!(whole || !plenty, "stopped with all the room there is");
                        // The bytes written are a start of the data that
                        // ends where a granule ends, or all of it.
                        let first = PAGE_SIZE - (offset as usize % PAGE_SIZE);
                        let mut cuts = vec![0];
                        cuts.extend((first..data.len()).step_by(PAGE_SIZE));
                        let found = if whole {
                            model_write(&mut models[table], offset, &data);
                            true
                        } else {
                            let bytes = tables[table].to_bytes();
                            cuts.iter().any(|&cut| {
                                let mut model = models[table].clone();
                                if cut > 0 {
                                    model_write(&mut model, offset, &data[..cut]);
                                }
                                let same = model == bytes;
                                if same {
                                    models[table] = model;
                                }
                                same
                            })
                        };
                        prop_assert!(found, "a stopped write left something else");
                    }
                    Op::Truncate { table, size } => {
                        tables[table].truncate(size).unwrap();
                        models[table].resize(size as usize, 0);
                    }
                    Op::Fork { src, dst } => {
                        tables[dst] = tables[src].clone();
                        models[dst] = models[src].clone();
                    }
                    Op::Reset { table } => {
                        tables[table] = PageTable::new();
                        models[table] = Vec::new();
                    }
                }
                for (table, model) in tables.iter().zip(&models) {
                    prop_assert_eq!(table.size(), model.len() as u64);
                    prop_assert!(table.to_bytes() == *model, "contents diverged from model");
                }
            }
        }

        /// Marks of every version a history makes, of which some are kept as
        /// snapshots and the others are gone or are written over. Of those
        /// that are there, two marks are equal where `ptr_eq` is true. Of
        /// those that are not, a write never gives a version that was marked,
        /// and no mark is that of a version with other bytes.
        #[test]
        fn a_mark_is_of_one_version_whatever_became_of_it(
            ops in proptest::collection::vec((op_strategy(), any::<bool>()), 1..MAX_OPS),
        ) {
            let mut tables: Vec<PageTable> = (0..TABLES).map(|_| PageTable::new()).collect();
            let mut seen: Vec<(VersionMark, Option<PageTable>, Vec<u8>)> = Vec::new();
            for (op, keep) in ops {
                let (touched, written) = match op {
                    Op::Write { table, offset, data } => {
                        tables[table].write_at(offset, &data).unwrap();
                        (table, true)
                    }
                    Op::Truncate { table, size } => {
                        tables[table].truncate(size).unwrap();
                        (table, false)
                    }
                    Op::Fork { src, dst } => {
                        tables[dst] = tables[src].clone();
                        (dst, false)
                    }
                    Op::Reset { table } => {
                        tables[table] = PageTable::new();
                        (table, false)
                    }
                };
                let table = &tables[touched];
                let (mark, bytes) = (table.mark(), table.to_bytes());
                for (other, kept, had) in &seen {
                    let equal = same(&mark, other);
                    prop_assert!(!(written && equal), "a write gave a version there was");
                    prop_assert!(!equal || bytes == *had, "one mark for two versions");
                    if let Some(kept) = kept {
                        prop_assert_eq!(equal, table.ptr_eq(kept));
                    }
                }
                for other in &tables {
                    prop_assert_eq!(same(&mark, &other.mark()), table.ptr_eq(other));
                }
                seen.push((mark, keep.then(|| table.clone()), bytes));
            }
        }

        #[test]
        fn matches_a_plain_vector_model(
            ops in proptest::collection::vec(op_strategy(), 1..MAX_OPS),
        ) {
            let mut tables: Vec<PageTable> = (0..TABLES).map(|_| PageTable::new()).collect();
            let mut models: Vec<Vec<u8>> = vec![Vec::new(); TABLES];
            for op in ops {
                let touched = match op {
                    Op::Write { table, offset, data } => {
                        tables[table].write_at(offset, &data).unwrap();
                        model_write(&mut models[table], offset, &data);
                        table
                    }
                    Op::Truncate { table, size } => {
                        tables[table].truncate(size).unwrap();
                        models[table].resize(size as usize, 0);
                        table
                    }
                    Op::Fork { src, dst } => {
                        tables[dst] = tables[src].clone();
                        models[dst] = models[src].clone();
                        dst
                    }
                    Op::Reset { table } => {
                        tables[table] = PageTable::new();
                        models[table] = Vec::new();
                        table
                    }
                };
                for (table, model) in tables.iter().zip(&models) {
                    prop_assert_eq!(table.size(), model.len() as u64);
                    prop_assert!(table.to_bytes() == *model, "contents diverged from model");
                }
                // A page whose bytes differ in two files is one that
                // `changed_pages` reports, and it reports each page once,
                // in order, whichever table is asked. Checked for the table
                // the operation changed against each of the others.
                let (a, model_a) = (&tables[touched], &models[touched]);
                for (b, model_b) in tables.iter().zip(&models) {
                    let changed = a.changed_pages(b);
                    prop_assert!(changed.windows(2).all(|pair| pair[0] < pair[1]));
                    prop_assert_eq!(&changed, &b.changed_pages(a));
                    // The other uses of the walk say the same of the list,
                    // the count of the pages `a` has, and do not make it.
                    // One is asked each way round: a walk is most of what
                    // this test costs under Miri.
                    let end = model_a.len().div_ceil(PAGE_SIZE) as u64;
                    let own = changed.iter().filter(|&&index| index < end).count();
                    prop_assert_eq!(a.count_pages_not_shared_with(b), own as u64);
                    prop_assert_eq!(b.shares_every_page(a), changed.is_empty());
                    let pages = model_a.len().max(model_b.len()).div_ceil(PAGE_SIZE);
                    for page in 0..pages {
                        prop_assert!(
                            model_page(model_a, page) == model_page(model_b, page)
                                || changed.binary_search(&(page as u64)).is_ok(),
                            "page {} differs and is not reported", page
                        );
                    }
                }
            }
        }
    }
}
