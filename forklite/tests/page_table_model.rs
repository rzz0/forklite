//! The page table against a model that knows which pages are shared.
//!
//! The unit tests of `page_table.rs` compare the bytes of a file with a
//! plain vector, a few megabytes from its start. This file checks what a
//! vector cannot hold and what a unit test cannot count:
//!
//! - Offsets and sizes anywhere up to the 512 GiB limit and past it, on a
//!   model that stores only the pages that exist.
//! - Sharing. The model's pages are reference-counted like the table's, and
//!   it copies one exactly when the table has to: a write to a page another
//!   table still holds, the zeroing of a tail. So the model says how many
//!   pages are alive in the whole process and how many belong to one table
//!   alone, and `live_pages` and `stats` must say the same after every
//!   operation.
//! - `stats` as it is documented: what a table holds alone is what dropping
//!   it frees. Each time a table is dropped the live counters of pages and of
//!   nodes must fall by exactly what its `stats` said.
//! - `ptr_eq`: true for a table and its clone, and never true of two tables
//!   that differ.
//! - `changed_pages`: for every two tables, exactly the pages that are not
//!   one page in the two models. That is every page whose bytes differ, no
//!   page that neither side wrote since the two were one, and none at all
//!   for a table and its clone.
//! - Reads into a buffer that is not zero, so that a hole has to be written
//!   as zeros and bytes past the end have to be left alone.
//!
//! One test, because the live counters are process-wide.

use forklite::page_table::{MAX_PAGES, PAGE_SIZE, PageTable, TableFull, live_nodes, live_pages};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

const P: u64 = PAGE_SIZE as u64;
/// The first offset no file can reach.
const LIMIT: u64 = MAX_PAGES * P;
const TABLES: usize = 4;

type Page = Rc<[u8; PAGE_SIZE]>;

/// A file as the pages that exist and a length. A page two models hold is
/// one page, as in the table.
#[derive(Clone, Default)]
struct Model {
    pages: BTreeMap<u64, Page>,
    size: u64,
}

impl Model {
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), TableFull> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset.checked_add(data.len() as u64).ok_or(TableFull)?;
        if end.div_ceil(P) > MAX_PAGES {
            return Err(TableFull);
        }
        let (mut at, mut rest) = (offset, data);
        while !rest.is_empty() {
            let within = (at % P) as usize;
            let n = (PAGE_SIZE - within).min(rest.len());
            let (src, after) = rest.split_at(n);
            if n == PAGE_SIZE {
                // A whole page replaces the old one without copying it.
                match self.pages.get_mut(&(at / P)).and_then(Rc::get_mut) {
                    Some(page) => page.copy_from_slice(src),
                    None => {
                        let mut page = [0; PAGE_SIZE];
                        page.copy_from_slice(src);
                        self.pages.insert(at / P, Rc::new(page));
                    }
                }
            } else {
                let page = self.pages.entry(at / P).or_insert_with(|| Rc::new([0; PAGE_SIZE]));
                Rc::make_mut(page)[within..][..n].copy_from_slice(src);
            }
            rest = after;
            at += n as u64;
        }
        self.size = self.size.max(end);
        Ok(())
    }

    fn truncate(&mut self, size: u64) -> Result<(), TableFull> {
        if size.div_ceil(P) > MAX_PAGES {
            return Err(TableFull);
        }
        if size < self.size {
            self.pages.split_off(&size.div_ceil(P));
            let tail = (size % P) as usize;
            if tail != 0
                && let Some(page) = self.pages.get_mut(&(size / P))
            {
                Rc::make_mut(page)[tail..].fill(0);
            }
        }
        self.size = size;
        Ok(())
    }

    /// What a read of `len` bytes at `offset` into a buffer of 0xAA leaves
    /// in the buffer, and how many bytes it says were in the file.
    fn read(&self, offset: u64, len: usize) -> (usize, Vec<u8>) {
        let mut buf = vec![0xAA; len];
        let got = len.min(usize::try_from(self.size.saturating_sub(offset)).unwrap_or(usize::MAX));
        let (mut at, mut rest) = (offset, &mut buf[..got]);
        while !rest.is_empty() {
            let within = (at % P) as usize;
            let n = (PAGE_SIZE - within).min(rest.len());
            let (dst, after) = rest.split_at_mut(n);
            match self.pages.get(&(at / P)) {
                Some(page) => dst.copy_from_slice(&page[within..][..n]),
                None => dst.fill(0),
            }
            rest = after;
            at += n as u64;
        }
        (got, buf)
    }

    /// Pages no other model holds.
    fn unique_pages(&self) -> usize {
        self.pages.values().filter(|page| Rc::strong_count(page) == 1).count()
    }

    /// The pages that are not one and the same page here and in `other`:
    /// one model has a page the other lacks, or each has its own.
    fn changed_pages(&self, other: &Model) -> Vec<u64> {
        let indexes: BTreeSet<u64> = self.pages.keys().chain(other.pages.keys()).copied().collect();
        indexes
            .into_iter()
            .filter(|index| match (self.pages.get(index), other.pages.get(index)) {
                (Some(ours), Some(theirs)) => !Rc::ptr_eq(ours, theirs),
                _ => true,
            })
            .collect()
    }

    /// The bytes of a page as a file holds them: zeros where it has no
    /// page.
    fn bytes_of(&self, index: u64) -> [u8; PAGE_SIZE] {
        self.pages.get(&index).map_or([0; PAGE_SIZE], |page| **page)
    }

    fn same_as(&self, other: &Model) -> bool {
        self.size == other.size
            && self.pages.len() == other.pages.len()
            && self.pages.iter().zip(&other.pages).all(|(a, b)| a.0 == b.0 && a.1 == b.1)
    }
}

#[derive(Clone, Debug)]
enum Op {
    Write {
        table: usize,
        offset: u64,
        data: Vec<u8>,
    },
    Truncate {
        table: usize,
        size: u64,
    },
    /// Truncates to this many bytes less than the file has now.
    Shrink {
        table: usize,
        by: u64,
    },
    Fork {
        src: usize,
        dst: usize,
    },
    Reset {
        table: usize,
    },
    Read {
        table: usize,
        offset: u64,
        len: usize,
    },
}

/// Offsets where something changes: the start of the file, the page counts
/// at which the tree gains a level, the limit, the end of `u64`.
fn offset() -> impl Strategy<Value = u64> {
    let edge = prop::sample::select(vec![32, 1_024, 32_768, 1 << 20, 1 << 25, MAX_PAGES])
        .prop_flat_map(|pages: u64| (pages * P).saturating_sub(2 * P)..pages * P + 2 * P);
    prop_oneof![
        4 => 0..3 * P,
        4 => (0..40u64).prop_map(|page| page * P),
        3 => 0..(3u64 << 20),
        4 => edge,
        2 => 0..LIMIT,
        1 => u64::MAX - 3 * P..=u64::MAX,
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let data = prop_oneof![
        prop::collection::vec(any::<u8>(), 0..64),
        prop::collection::vec(any::<u8>(), PAGE_SIZE..=PAGE_SIZE),
        prop::collection::vec(any::<u8>(), 2 * PAGE_SIZE..=2 * PAGE_SIZE),
        prop::collection::vec(any::<u8>(), 1..3 * PAGE_SIZE),
        // Zeros are written like anything else.
        (1..2 * PAGE_SIZE).prop_map(|len| vec![0; len]),
    ];
    prop_oneof![
        7 => (0..TABLES, offset(), data)
            .prop_map(|(table, offset, data)| Op::Write { table, offset, data }),
        3 => (0..TABLES, offset()).prop_map(|(table, size)| Op::Truncate { table, size }),
        1 => (0..TABLES).prop_map(|table| Op::Truncate { table, size: 0 }),
        // A cut inside the last pages: at a size where the tree is exactly
        // full, this is the cut that has nothing to drop.
        2 => (0..TABLES, 1..2 * P).prop_map(|(table, by)| Op::Shrink { table, by }),
        4 => (0..TABLES, 0..TABLES).prop_map(|(src, dst)| Op::Fork { src, dst }),
        1 => (0..TABLES).prop_map(|table| Op::Reset { table }),
        3 => (0..TABLES, offset(), 0..3 * PAGE_SIZE)
            .prop_map(|(table, offset, len)| Op::Read { table, offset, len }),
    ]
}

fn read(table: &PageTable, offset: u64, len: usize) -> (usize, Vec<u8>) {
    let mut buf = vec![0xAA; len];
    let got = table.read_at(offset, &mut buf);
    (got, buf)
}

/// The tables and their models, and the counters before any of them.
struct World {
    tables: Vec<PageTable>,
    models: Vec<Model>,
    pages_before: usize,
    nodes_before: usize,
}

impl World {
    fn new() -> World {
        let (pages_before, nodes_before) = (live_pages(), live_nodes());
        World {
            tables: (0..TABLES).map(|_| PageTable::new()).collect(),
            models: vec![Model::default(); TABLES],
            pages_before,
            nodes_before,
        }
    }

    /// Puts `table` in place of the one at `at`. Dropping the old one must
    /// free exactly what its `stats` said it held alone.
    fn replace(&mut self, at: usize, table: PageTable, model: Model) -> Result<(), TestCaseError> {
        let held = self.tables[at].stats();
        let (pages, nodes) = (live_pages(), live_nodes());
        self.tables[at] = table;
        self.models[at] = model;
        prop_assert_eq!(pages - live_pages(), held.unique_pages, "pages freed by a drop");
        prop_assert_eq!(nodes - live_nodes(), held.unique_nodes, "nodes freed by a drop");
        Ok(())
    }

    fn truncate(&mut self, table: usize, size: u64) -> Result<(), TestCaseError> {
        let emptied = size == 0 && self.models[table].size > 0;
        let ours = self.tables[table].truncate(size);
        prop_assert_eq!(ours, self.models[table].truncate(size));
        if emptied {
            // A file cut to nothing keeps its root and no other node.
            let stats = self.tables[table].stats();
            prop_assert_eq!((stats.unique_pages, stats.unique_nodes), (0, 1), "an emptied file");
        }
        Ok(())
    }

    fn step(&mut self, op: &Op) -> Result<(), TestCaseError> {
        match *op {
            Op::Write { table, offset, ref data } => {
                let ours = self.tables[table].write_at(offset, data);
                prop_assert_eq!(ours, self.models[table].write(offset, data));
            }
            Op::Truncate { table, size } => self.truncate(table, size)?,
            Op::Shrink { table, by } => {
                self.truncate(table, self.models[table].size.saturating_sub(by))?;
            }
            Op::Fork { src, dst } => {
                let (table, model) = (self.tables[src].clone(), self.models[src].clone());
                // The clone is a pointer: nothing was allocated for it.
                prop_assert_eq!(live_pages() - self.pages_before, self.distinct_pages());
                self.replace(dst, table, model)?;
                prop_assert!(self.tables[dst].ptr_eq(&self.tables[src]), "a clone is not ptr_eq");
                if src != dst {
                    let stats = self.tables[dst].stats();
                    prop_assert_eq!((stats.unique_pages, stats.unique_nodes), (0, 0));
                }
            }
            Op::Reset { table } => {
                let nodes = live_nodes();
                let empty = PageTable::new();
                prop_assert_eq!(live_nodes() - nodes, 1, "an empty table is one node");
                self.replace(table, empty, Model::default())?;
            }
            Op::Read { table, offset, len } => {
                let ours = read(&self.tables[table], offset, len);
                prop_assert_eq!(ours, self.models[table].read(offset, len));
            }
        }
        self.agree()
    }

    /// Pages alive in the models, each counted once.
    fn distinct_pages(&self) -> usize {
        let pages: BTreeSet<*const [u8; PAGE_SIZE]> =
            self.models.iter().flat_map(|model| model.pages.values().map(Rc::as_ptr)).collect();
        pages.len()
    }

    fn agree(&self) -> Result<(), TestCaseError> {
        prop_assert_eq!(live_pages() - self.pages_before, self.distinct_pages(), "pages alive");
        let mut unique_nodes = 0;
        for (at, (table, model)) in self.tables.iter().zip(&self.models).enumerate() {
            prop_assert_eq!(table.size(), model.size, "size of table {}", at);
            let stats = table.stats();
            prop_assert_eq!(stats.total_pages, model.size.div_ceil(P));
            prop_assert_eq!(table.page_count(), model.size.div_ceil(P));
            prop_assert_eq!(stats.unique_pages, model.unique_pages(), "unique pages of {}", at);
            unique_nodes += stats.unique_nodes;
            // Every page that exists, with the byte before it and the byte
            // after, which belong to another page, to a hole or to nothing.
            for &page in model.pages.keys() {
                let start = (page * P).saturating_sub(1);
                let ours = read(table, start, PAGE_SIZE + 2);
                prop_assert!(ours == model.read(start, PAGE_SIZE + 2), "page {} of {}", page, at);
            }
            for start in [0, model.size.saturating_sub(5), model.size] {
                prop_assert_eq!(read(table, start, 9), model.read(start, 9), "at {}", start);
            }
            for (other_at, other) in self.tables.iter().enumerate() {
                let other_model = &self.models[other_at];
                let changed = table.changed_pages(other);
                prop_assert_eq!(
                    &changed,
                    &model.changed_pages(other_model),
                    "pages changed between tables {} and {}",
                    at,
                    other_at
                );
                // What the model's answer means for the bytes: a page that
                // is not reported holds the same bytes in both files.
                for index in model.pages.keys().chain(other_model.pages.keys()) {
                    prop_assert!(
                        changed.binary_search(index).is_ok()
                            || model.bytes_of(*index) == other_model.bytes_of(*index),
                        "page {} differs between tables {} and {} and is not reported",
                        index,
                        at,
                        other_at
                    );
                }
                if table.ptr_eq(other) {
                    prop_assert!(changed.is_empty(), "a table and its clone have changed pages");
                    prop_assert!(
                        model.same_as(&self.models[other_at]),
                        "tables {} and {} are ptr_eq and differ",
                        at,
                        other_at
                    );
                }
            }
            prop_assert!(table.ptr_eq(table));
        }
        // Each table has its root at least, and what the tables hold alone
        // is alive.
        let nodes = live_nodes() - self.nodes_before;
        prop_assert!(unique_nodes <= nodes, "{} unique nodes, {} alive", unique_nodes, nodes);
        prop_assert!(nodes >= 1);
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
            "proptest-regressions/page_table_model.txt",
        ))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn the_page_table_matches_a_model_that_counts_sharing(
        ops in prop::collection::vec(op(), 1..48),
    ) {
        let (pages_before, nodes_before) = (live_pages(), live_nodes());
        let mut world = World::new();
        world.agree()?;
        for op in &ops {
            world.step(op)?;
        }
        // Dropping one table at a time frees what each held alone, and the
        // last one leaves nothing.
        for at in 0..TABLES {
            world.replace(at, PageTable::new(), Model::default())?;
            world.agree()?;
        }
        drop(world);
        prop_assert_eq!((live_pages(), live_nodes()), (pages_before, nodes_before));
    }
}
