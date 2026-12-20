//! Copy-on-write byte file made of 4 KiB granules in a fixed-fanout radix tree.
//!
//! `PageTable::clone` is one `Arc` clone. A write path-copies only the nodes
//! and the granule that are still shared with another table. The tree is
//! always complete for its own table, so read cost does not depend on how
//! many times a table was cloned.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Size of one copy-on-write granule in bytes.
pub const PAGE_SIZE: usize = 4096;

/// Slots per tree node, as a power of two. A write copies one node per
/// level on the way to the granule, so small nodes make small snapshots,
/// at the price of a taller tree.
const FANOUT_BITS: u32 = 5;
const FANOUT: usize = 1 << FANOUT_BITS;

// Seven levels must reach MAX_PAGES and their index bits must fit in a u64.
const _: () = assert!(7 * FANOUT_BITS >= 27 && 7 * FANOUT_BITS < 64);

/// Largest supported file: 512 GiB.
pub const MAX_PAGES: u64 = 1 << 27;

static LIVE_PAGES: AtomicUsize = AtomicUsize::new(0);
static LIVE_NODES: AtomicUsize = AtomicUsize::new(0);

/// Number of page granules currently allocated in the whole process.
pub fn live_pages() -> usize {
    LIVE_PAGES.load(Ordering::Relaxed)
}

/// Number of tree nodes currently allocated in the whole process.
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

    fn empty() -> Self;
    fn get(&self, idx: u64) -> Option<&Page>;
    /// Returns the slot for `idx`, path-copying shared child nodes on the way.
    fn slot_mut(&mut self, idx: u64) -> &mut Slot;
    /// Drops every page with index `>= keep` inside this node.
    fn truncate(&mut self, keep: u64);
    /// Adds what this node owns exclusively. Only called on unshared nodes.
    fn collect(&self, stats: &mut TableStats);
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
        self.pages[idx as usize].as_deref()
    }

    fn slot_mut(&mut self, idx: u64) -> &mut Slot {
        &mut self.pages[idx as usize]
    }

    fn truncate(&mut self, keep: u64) {
        for slot in &mut self.pages[keep as usize..] {
            *slot = None;
        }
    }

    fn collect(&self, stats: &mut TableStats) {
        for page in self.pages.iter().flatten() {
            if Arc::strong_count(page) == 1 {
                stats.unique_pages += 1;
            }
        }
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
        let child = self.children[(idx >> T::BITS) as usize].as_ref()?;
        child.get(idx & ((1 << T::BITS) - 1))
    }

    fn slot_mut(&mut self, idx: u64) -> &mut Slot {
        let child =
            self.children[(idx >> T::BITS) as usize].get_or_insert_with(|| Arc::new(T::empty()));
        Arc::make_mut(child).slot_mut(idx & ((1 << T::BITS) - 1))
    }

    fn truncate(&mut self, keep: u64) {
        let full = (keep >> T::BITS) as usize;
        let rest = keep & ((1 << T::BITS) - 1);
        let mut first_dropped = full;
        if rest > 0 {
            if let Some(child) = &mut self.children[full] {
                Arc::make_mut(child).truncate(rest);
            }
            first_dropped = full + 1;
        }
        for child in &mut self.children[first_dropped..] {
            *child = None;
        }
    }

    fn collect(&self, stats: &mut TableStats) {
        for child in self.children.iter().flatten() {
            if Arc::strong_count(child) == 1 {
                stats.unique_nodes += 1;
                child.collect(stats);
            }
        }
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

    fn get(&self, idx: u64) -> Option<&Page> {
        on_root!(self, n => n.get(idx))
    }

    fn slot_mut(&mut self, idx: u64) -> &mut Slot {
        on_root!(self, n => Arc::make_mut(n).slot_mut(idx))
    }

    fn truncate(&mut self, keep: u64) {
        on_root!(self, n => Arc::make_mut(n).truncate(keep))
    }

    fn collect(&self, stats: &mut TableStats) {
        on_root!(self, n => {
            if Arc::strong_count(n) == 1 {
                stats.unique_nodes += 1;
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
        let mut out = vec![0u8; self.size as usize];
        self.read_at(0, &mut out);
        out
    }

    /// File size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// True when both tables are the same version: same root node, same size.
    pub fn ptr_eq(&self, other: &PageTable) -> bool {
        self.size == other.size && self.root.ptr_eq(&other.root)
    }

    /// Copies bytes starting at `offset` into `buf`. Returns how many bytes
    /// were inside the file; the rest of `buf` is left untouched.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize {
        if offset >= self.size {
            return 0;
        }
        let end = (offset + buf.len() as u64).min(self.size);
        let mut pos = offset;
        let mut done = 0usize;
        while pos < end {
            let idx = pos / PAGE_SIZE as u64;
            let within = (pos % PAGE_SIZE as u64) as usize;
            let n = (PAGE_SIZE - within).min((end - pos) as usize);
            let dst = &mut buf[done..done + n];
            match self.root.get(idx) {
                Some(page) => dst.copy_from_slice(&page.data[within..within + n]),
                None => dst.fill(0),
            }
            pos += n as u64;
            done += n;
        }
        done
    }

    /// Writes `data` at `offset`, growing the file if needed.
    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<(), TableFull> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset + data.len() as u64;
        let pages_needed = end.div_ceil(PAGE_SIZE as u64);
        if pages_needed > MAX_PAGES {
            return Err(TableFull);
        }
        while pages_needed > self.root.capacity() {
            self.root.grow();
        }
        let mut pos = offset;
        let mut done = 0usize;
        while pos < end {
            let idx = pos / PAGE_SIZE as u64;
            let within = (pos % PAGE_SIZE as u64) as usize;
            let n = (PAGE_SIZE - within).min((end - pos) as usize);
            let src = &data[done..done + n];
            let slot = self.root.slot_mut(idx);
            if n == PAGE_SIZE {
                // Whole-granule write: never copy the old contents.
                match slot.as_mut().and_then(Arc::get_mut) {
                    Some(page) => page.data.copy_from_slice(src),
                    None => *slot = Some(Arc::new(Page::from_slice(src))),
                }
            } else {
                let page = slot.get_or_insert_with(|| Arc::new(Page::zeroed()));
                Arc::make_mut(page).data[within..within + n].copy_from_slice(src);
            }
            pos += n as u64;
            done += n;
        }
        self.size = self.size.max(end);
        Ok(())
    }

    /// Sets the file size. Shrinking frees the granules past the new end.
    /// Growing leaves a hole that reads as zeros.
    pub fn truncate(&mut self, new_size: u64) -> Result<(), TableFull> {
        let pages_needed = new_size.div_ceil(PAGE_SIZE as u64);
        if pages_needed > MAX_PAGES {
            return Err(TableFull);
        }
        // Keep the invariant that the tree covers every index below `size`.
        while pages_needed > self.root.capacity() {
            self.root.grow();
        }
        if new_size < self.size {
            let keep = new_size.div_ceil(PAGE_SIZE as u64);
            let capacity = self.root.capacity();
            if keep < capacity {
                self.root.truncate(keep);
            }
            let tail = (new_size % PAGE_SIZE as u64) as usize;
            if tail != 0 {
                // Keep the invariant that bytes past the end are zero.
                let idx = new_size / PAGE_SIZE as u64;
                if self.root.get(idx).is_some()
                    && let Some(page) = self.root.slot_mut(idx)
                {
                    Arc::make_mut(page).data[tail..].fill(0);
                }
            }
        }
        self.size = new_size;
        Ok(())
    }

    /// Counts what this table owns exclusively. Walks only unshared nodes.
    pub fn stats(&self) -> TableStats {
        let mut stats = TableStats {
            total_pages: self.size.div_ceil(PAGE_SIZE as u64),
            ..TableStats::default()
        };
        self.root.collect(&mut stats);
        stats
    }
}

#[cfg(test)]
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
    fn grows_to_three_levels_sparsely() {
        let mut table = PageTable::new();
        table.write_at(0, b"head").unwrap();
        // Past one leaf (2 MiB) and past two levels (1 GiB).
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
    fn rejects_writes_past_the_maximum() {
        let mut table = PageTable::new();
        let past = MAX_PAGES * P;
        assert_eq!(table.write_at(past, b"x"), Err(TableFull));
        assert_eq!(table.truncate(past + 1), Err(TableFull));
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
        assert!(bytes.iter().all(|&b| b == 0));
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

    #[derive(Debug, Clone)]
    enum Op {
        Write { table: usize, offset: u64, data: Vec<u8> },
        Truncate { table: usize, size: u64 },
        Fork { src: usize, dst: usize },
        Reset { table: usize },
    }

    // Offsets reach past one leaf (2 MiB) so node splits and growth happen.
    const MAX_OFFSET: u64 = 3 << 20;
    const TABLES: usize = 4;

    fn op_strategy() -> impl Strategy<Value = Op> {
        let aligned = (0..MAX_OFFSET / P).prop_map(|p| p * P);
        let offset = prop_oneof![aligned, 0..MAX_OFFSET];
        let data = prop_oneof![
            proptest::collection::vec(any::<u8>(), 1..64),
            proptest::collection::vec(any::<u8>(), PAGE_SIZE..=PAGE_SIZE),
            proptest::collection::vec(any::<u8>(), 1..3 * PAGE_SIZE),
        ];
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

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

        #[test]
        fn matches_a_plain_vector_model(ops in proptest::collection::vec(op_strategy(), 1..40)) {
            let mut tables: Vec<PageTable> = (0..TABLES).map(|_| PageTable::new()).collect();
            let mut models: Vec<Vec<u8>> = vec![Vec::new(); TABLES];
            for op in ops {
                match op {
                    Op::Write { table, offset, data } => {
                        tables[table].write_at(offset, &data).unwrap();
                        model_write(&mut models[table], offset, &data);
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
    }
}
