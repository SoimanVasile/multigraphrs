//! Integration tests between `DiskStorage` (disk_multigraph) and the allocator
//! when it manages `data.bin` (the weight file, `FileId::Data`).
//!
//! Weight allocator layout (see `allocate_memory` in disk_multigraph.rs):
//!   * min block size = 2^6 = 64 bytes, every block is a power of two
//!   * bucket 0 -> 64 B, bucket 1 -> 128 B, bucket 2 -> overflow list (>= 256 B)
//!
//! There is no weight *deallocation* path yet (`deallocator` only handles
//! Structure/Reverse and removing an edge does not free its weight). To exercise
//! the free lists we therefore build the "freed" state by hand: reserve real blocks
//! with `write_weight`, then write the boundary tags + superblock headers exactly
//! like the allocator's `deallocator` would.

use std::sync::atomic::Ordering;

use multigraphrs::core::edge::Edge;
use multigraphrs::storage::disk_storage::disk_multigraph::DiskStorage;
use multigraphrs::storage::disk_storage::file_manager::FileManager;
use multigraphrs::storage::disk_storage::from_disk_bytes::{AsDiskBytes, FromDiskBytes};
use multigraphrs::storage::disk_storage::super_block::SuperBlock;
use multigraphrs::storage::storage_backend::StorageBackend;
use tempfile::TempDir;

const EMPTY: u64 = u64::MAX;
/// size_of::<DiskEdge>() -> the boundary tag written at both ends of a free block
const TAG: u64 = 24;
const GARBAGE: u8 = 0xAA;

/// Size of the block the allocator hands out for a weight of `len` bytes.
fn block_size(len: usize) -> u64 {
    (len as u64).max(64).next_power_of_two()
}

fn assert_no_overlap(blocks: &mut [(u64, u64)]) {
    blocks.sort_unstable();
    for pair in blocks.windows(2) {
        let (off_a, size_a) = pair[0];
        let (off_b, _) = pair[1];
        assert!(
            off_a + size_a <= off_b,
            "blocks overlap: [{off_a}, {}) and starting at {off_b}",
            off_a + size_a
        );
    }
}

fn pattern_string(seed: usize, len: usize) -> String {
    let c = (b'a' + (seed % 26) as u8) as char;
    std::iter::repeat_n(c, len).collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// Fixture
// ─────────────────────────────────────────────────────────────────────────────

struct Fixture<W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
{
    storage: DiskStorage<u32, W>,
    /// Independent mmap on data.bin to inspect / craft raw weight blocks.
    data: FileManager,
    /// Independent mmap on structure.bin to learn each edge's weight offset.
    structure: FileManager,
    tmp: TempDir,
}

impl<W> Fixture<W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
{
    fn new() -> Self {
        Self::open(tempfile::tempdir().unwrap())
    }

    fn open(tmp: TempDir) -> Self {
        let storage = DiskStorage::<u32, W>::new(tmp.path());
        let (data, _) = FileManager::new(tmp.path().join("data.bin")).unwrap();
        let (structure, _) = FileManager::new(tmp.path().join("structure.bin")).unwrap();
        Self { storage, data, structure, tmp }
    }

    /// Closes the database and opens it again from the same directory
    /// (goes through WAL replay).
    fn reopen(self) -> Self {
        let Self { storage, data, structure, tmp } = self;
        drop(storage);
        drop(data);
        drop(structure);
        Self::open(tmp)
    }

    // ── superblock helpers ──────────────────────────────────────────────

    fn sb(&self) -> SuperBlock {
        self.storage.get_super_block().unwrap()
    }

    /// `next_data_free_block` = where the bump allocator will hand out next.
    fn bump(&self) -> u64 {
        self.sb().next_data_free_block.load(Ordering::SeqCst)
    }

    fn header(&self, bucket: u64) -> u64 {
        self.sb().get_ith_header_weight_data(bucket)
    }

    fn set_header(&mut self, bucket: u64, offset: u64) {
        let sb = self.sb();
        sb.set_new_header_weight_data(bucket, offset);
        self.storage.write_superblock(&sb, None).unwrap();
    }

    // ── allocation helpers (direct, no WAL) ─────────────────────────────

    /// `write_weight` + persist the superblock copy, returns the weight offset.
    fn alloc_weight(&mut self, bytes: &[u8]) -> u64 {
        let sb = self.sb();
        let off = self.storage.write_weight(bytes, &sb, None).unwrap();
        self.storage.write_superblock(&sb, None).unwrap();
        off
    }

    /// Takes a fresh block of exactly `size` bytes from the bump allocator
    /// (filled with garbage, like a block that was used before).
    fn reserve(&mut self, size: u64) -> u64 {
        assert!(size >= 64 && size.is_power_of_two());
        let before = self.bump();
        let off = self.alloc_weight(&vec![GARBAGE; size as usize]);
        assert_eq!(off, before, "reserve() must come from the bump allocator");
        assert_eq!(self.bump(), before + size);
        off
    }

    // ── raw data.bin helpers ────────────────────────────────────────────

    fn read_data(&self, offset: u64, len: u64) -> Vec<u8> {
        self.data.reading_bytes(offset, offset + len, <[u8]>::to_vec).unwrap()
    }

    fn write_data(&self, offset: u64, bytes: &[u8]) {
        self.data
            .writing_bytes_to_mmap(offset, offset + bytes.len() as u64, bytes)
            .unwrap();
    }

    /// Writes a free-block tag `(next, size, MAX)` at both ends of the block.
    fn write_tag(&self, offset: u64, next: u64, size: u64) {
        let mut tag = Vec::with_capacity(TAG as usize);
        tag.extend_from_slice(&next.to_le_bytes());
        tag.extend_from_slice(&size.to_le_bytes());
        tag.extend_from_slice(&EMPTY.to_le_bytes());
        self.write_data(offset, &tag);
        self.write_data(offset + size - TAG, &tag);
    }

    /// Returns `(next, size)` stored in the front tag of a free block.
    fn read_tag(&self, offset: u64) -> (u64, u64) {
        let b = self.read_data(offset, TAG);
        (
            u64::from_le_bytes(b[0..8].try_into().unwrap()),
            u64::from_le_bytes(b[8..16].try_into().unwrap()),
        )
    }

    /// Marks `blocks` (offset, size) as free and chains them in `bucket`
    /// in the given order (first one = head).
    fn make_free_list(&mut self, bucket: u64, blocks: &[(u64, u64)]) {
        for (i, &(off, size)) in blocks.iter().enumerate() {
            self.write_data(off, &vec![GARBAGE; size as usize]);
            let next = blocks.get(i + 1).map_or(EMPTY, |b| b.0);
            self.write_tag(off, next, size);
        }
        self.set_header(bucket, blocks.first().map_or(EMPTY, |b| b.0));
    }

    /// Follows the free list of `bucket` and returns every block offset in it.
    fn walk_list(&self, bucket: u64) -> Vec<u64> {
        let mut out = Vec::new();
        let mut cur = self.header(bucket);
        while cur != EMPTY {
            out.push(cur);
            assert!(out.len() < 1000, "free list {bucket} looks cyclic: {out:?}");
            cur = self.read_tag(cur).0;
        }
        out
    }

    /// The block must contain `payload` followed by zeros only.
    fn assert_block_is(&self, offset: u64, size: u64, payload: &[u8]) {
        let bytes = self.read_data(offset, size);
        assert_eq!(&bytes[..payload.len()], payload, "payload mismatch at {offset}");
        assert!(
            bytes[payload.len()..].iter().all(|b| *b == 0),
            "block at {offset} (size {size}) was not zeroed after the payload"
        );
    }

    // ── graph helpers ───────────────────────────────────────────────────

    fn add_nodes(&mut self, n: usize) -> Vec<u64> {
        (0..n).map(|_| self.storage.add_node().unwrap()).collect()
    }

    fn add_edge(&mut self, from: u64, to: u64, weight: &W) {
        self.storage.add_edge_to_node(&from, &Edge::new(to, weight)).unwrap();
    }

    fn edges_of(&self, node: u64) -> Vec<(u64, W)> {
        self.storage
            .get_edges(&node)
            .unwrap()
            .map(|e| (e.get_target(), e.get_weight()))
            .collect()
    }

    /// Offsets in data.bin used by the weights of `node`'s edges (in edge order).
    fn weight_offsets_of(&self, node: u64) -> Vec<u64> {
        let dn = self.storage.get_disk_node(&node).unwrap();
        (0..dn.get_number_of_edges())
            .map(|i| {
                let start = dn.get_edge_offset() + i * TAG;
                self.structure
                    .reading_bytes(start, start + 8, |b| u64::from_le_bytes(b.try_into().unwrap()))
                    .unwrap()
            })
            .collect()
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// 1. Bump allocation through the public API
// ═════════════════════════════════════════════════════════════════════════════

#[test]
fn small_weights_get_consecutive_64_byte_blocks() {
    let mut fx = Fixture::<u32>::new();
    let nodes = fx.add_nodes(10);

    for (i, &n) in nodes.iter().enumerate() {
        fx.add_edge(n, nodes[(i + 1) % 10], &(i as u32 * 100));
    }

    assert_eq!(fx.bump(), 10 * 64);
    for (i, &n) in nodes.iter().enumerate() {
        assert_eq!(fx.weight_offsets_of(n), vec![i as u64 * 64], "node {n}");
        assert_eq!(fx.edges_of(n), vec![(nodes[(i + 1) % 10], i as u32 * 100)]);
    }

    // Nothing was ever freed, so no free list may have been touched
    // (weights must not leak into the structure / reverse lists either).
    let sb = fx.sb();
    for b in 0..3 {
        assert_eq!(sb.get_ith_header_weight_data(b), EMPTY, "weight bucket {b}");
    }
    for b in 0..7 {
        assert_eq!(sb.get_ith_header_structure(b), EMPTY, "structure bucket {b}");
        assert_eq!(sb.get_ith_header_reverse_structure(b), EMPTY, "reverse bucket {b}");
    }
}

#[test]
fn weight_blocks_round_up_to_power_of_two() {
    let mut fx = Fixture::<u32>::new();
    let lens: [usize; 22] = [
        1, 8, 63, 64, 65, 100, 128, 129, 200, 256, 257, 500, 512, 513, 1000, 1024, 1025, 4096,
        5000, 8192, 8193, 20000,
    ];

    let offsets: Vec<u64> = lens
        .iter()
        .enumerate()
        .map(|(i, &len)| fx.alloc_weight(&vec![i as u8 + 1; len]))
        .collect();

    assert_eq!(offsets[0], 0);
    for i in 0..lens.len() - 1 {
        assert_eq!(
            offsets[i + 1] - offsets[i],
            block_size(lens[i]),
            "weight of {} bytes should occupy a {} byte block",
            lens[i],
            block_size(lens[i])
        );
    }
    let total: u64 = lens.iter().map(|&l| block_size(l)).sum();
    assert_eq!(fx.bump(), total);

    // Every payload is intact and the rest of its block is untouched (zero).
    for (i, &len) in lens.iter().enumerate() {
        fx.assert_block_is(offsets[i], block_size(len), &vec![i as u8 + 1; len]);
    }
}

#[test]
fn string_weights_round_trip_around_bucket_boundaries() {
    let mut fx = Fixture::<String>::new();
    let lens: [usize; 16] =
        [0, 1, 63, 64, 65, 127, 128, 129, 255, 256, 257, 1000, 4096, 4097, 8193, 10000];
    let nodes = fx.add_nodes(lens.len());

    for (i, &len) in lens.iter().enumerate() {
        fx.add_edge(nodes[i], nodes[0], &pattern_string(i, len));
    }

    let mut blocks = Vec::new();
    for (i, &len) in lens.iter().enumerate() {
        let edges = fx.edges_of(nodes[i]);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].0, nodes[0]);
        assert_eq!(edges[0].1, pattern_string(i, len), "weight of length {len} was corrupted");
        blocks.push((fx.weight_offsets_of(nodes[i])[0], block_size(len)));
    }
    assert_no_overlap(&mut blocks);
}

#[test]
fn many_weights_do_not_overlap_or_corrupt_each_other() {
    let mut fx = Fixture::<String>::new();
    let n = 200;
    let nodes = fx.add_nodes(n);
    let len_of = |i: usize| 1 + (i * 37) % 300;

    for i in 0..n {
        fx.add_edge(nodes[i], nodes[(i + 1) % n], &pattern_string(i, len_of(i)));
    }

    let mut blocks = Vec::new();
    for i in 0..n {
        assert_eq!(fx.edges_of(nodes[i]), vec![(nodes[(i + 1) % n], pattern_string(i, len_of(i)))]);
        blocks.push((fx.weight_offsets_of(nodes[i])[0], block_size(len_of(i))));
    }
    let total: u64 = blocks.iter().map(|b| b.1).sum();
    assert_no_overlap(&mut blocks);
    assert_eq!(fx.bump(), total);
}

#[test]
fn several_weights_on_one_node_stay_independent() {
    let mut fx = Fixture::<String>::new();
    let nodes = fx.add_nodes(2);
    let weights = ["a", "", &"b".repeat(70), &"c".repeat(300)];

    for w in weights {
        fx.add_edge(nodes[0], nodes[1], &w.to_string());
    }

    let got: Vec<String> = fx.edges_of(nodes[0]).into_iter().map(|e| e.1).collect();
    assert_eq!(got, weights.map(String::from).to_vec());
}

#[test]
fn bulk_add_allocates_distinct_weight_blocks() {
    let mut fx = Fixture::<String>::new();
    let nodes = fx.add_nodes(20);
    let len_of = |i: usize| 1 + (i * 53) % 700;

    let batch: Vec<(u64, Edge<String>)> = (0..60)
        .map(|i| (nodes[i % 20], Edge::new(nodes[(i + 1) % 20], &pattern_string(i, len_of(i)))))
        .collect();
    fx.storage.bulk_add_edge_to_node(&batch).unwrap();

    let mut blocks = Vec::new();
    for (k, &node) in nodes.iter().enumerate() {
        let expected: Vec<(u64, String)> = (0..60)
            .filter(|i| i % 20 == k)
            .map(|i| (nodes[(i + 1) % 20], pattern_string(i, len_of(i))))
            .collect();
        assert_eq!(fx.edges_of(node), expected, "node {node}");

        let lens = (0..60).filter(|i| i % 20 == k).map(len_of);
        blocks.extend(fx.weight_offsets_of(node).into_iter().zip(lens.map(block_size)));
    }
    let total: u64 = blocks.iter().map(|b| b.1).sum();
    assert_no_overlap(&mut blocks);
    assert_eq!(fx.bump(), total);
}

#[test]
fn weights_and_bump_pointer_persist_across_reopen() {
    let mut fx = Fixture::<String>::new();
    let nodes = fx.add_nodes(6);
    let len_of = |i: usize| 5 + i * 90;

    for i in 0..6 {
        fx.add_edge(nodes[i], nodes[(i + 1) % 6], &pattern_string(i, len_of(i)));
    }
    let bump_before = fx.bump();

    let mut fx = fx.reopen();
    assert_eq!(fx.bump(), bump_before, "bump pointer must survive a reopen");
    for i in 0..6 {
        assert_eq!(fx.edges_of(nodes[i]), vec![(nodes[(i + 1) % 6], pattern_string(i, len_of(i)))]);
    }

    // New weights must land after everything that already exists.
    for i in 0..6 {
        fx.add_edge(nodes[i], nodes[i], &pattern_string(i + 10, 40 + i));
    }
    for i in 0..6 {
        let offsets = fx.weight_offsets_of(nodes[i]);
        assert!(offsets[1] >= bump_before, "new weight reused live data");
        assert_eq!(
            fx.edges_of(nodes[i]),
            vec![
                (nodes[(i + 1) % 6], pattern_string(i, len_of(i))),
                (nodes[i], pattern_string(i + 10, 40 + i)),
            ]
        );
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// 2. Free lists: exact fits
// ═════════════════════════════════════════════════════════════════════════════

#[test]
fn exact_fit_in_bucket_0_is_reused_zeroed_and_unlinked() {
    let mut fx = Fixture::<u32>::new();
    let a = fx.reserve(64);
    let b = fx.reserve(64);
    let c = fx.reserve(64);
    let d = fx.reserve(64);
    fx.make_free_list(0, &[(b, 64), (d, 64)]);
    let bump = fx.bump();

    let x = fx.alloc_weight(&[1, 2, 3, 4]);
    assert_eq!(x, b, "the head of bucket 0 should be reused first");
    assert_eq!(fx.header(0), d);
    fx.assert_block_is(b, 64, &[1, 2, 3, 4]);

    let y = fx.alloc_weight(&[9]);
    assert_eq!(y, d);
    assert_eq!(fx.header(0), EMPTY);
    fx.assert_block_is(d, 64, &[9]);

    // free list exhausted -> back to the bump allocator
    let z = fx.alloc_weight(&[7]);
    assert_eq!(z, bump);
    assert_eq!(fx.bump(), bump + 64);

    // blocks that were never freed are untouched
    assert_eq!(fx.read_data(a, 64), vec![GARBAGE; 64]);
    assert_eq!(fx.read_data(c, 64), vec![GARBAGE; 64]);
}

#[test]
fn add_edge_reuses_freed_weight_blocks() {
    let mut fx = Fixture::<u32>::new();
    let _a = fx.reserve(64);
    let b = fx.reserve(64);
    let _c = fx.reserve(64);
    let d = fx.reserve(64);
    fx.make_free_list(0, &[(b, 64), (d, 64)]);
    let bump = fx.bump();

    let nodes = fx.add_nodes(2);
    fx.add_edge(nodes[0], nodes[1], &7);
    fx.add_edge(nodes[1], nodes[0], &8);
    fx.add_edge(nodes[0], nodes[0], &9);

    assert_eq!(fx.weight_offsets_of(nodes[0]), vec![b, bump]);
    assert_eq!(fx.weight_offsets_of(nodes[1]), vec![d]);
    assert_eq!(fx.header(0), EMPTY);
    assert_eq!(fx.bump(), bump + 64);
    fx.assert_block_is(b, 64, &7u32.to_le_bytes());
    fx.assert_block_is(d, 64, &8u32.to_le_bytes());

    // same result after the WAL is replayed
    let fx = fx.reopen();
    assert_eq!(fx.edges_of(nodes[0]), vec![(nodes[1], 7), (nodes[0], 9)]);
    assert_eq!(fx.edges_of(nodes[1]), vec![(nodes[0], 8)]);
}

#[test]
fn weight_bigger_than_a_bucket_still_finds_its_overflow_block() {
    let mut fx = Fixture::<String>::new();
    let big = fx.reserve(16384);
    fx.make_free_list(2, &[(big, 16384)]);
    let bump = fx.bump();

    let nodes = fx.add_nodes(1);
    let weight = pattern_string(3, 5000); // -> 8192 byte block
    fx.add_edge(nodes[0], nodes[0], &weight);

    assert_eq!(fx.weight_offsets_of(nodes[0]), vec![big]);
    assert_eq!(fx.bump(), bump, "should not have bump allocated");
    fx.assert_block_is(big, 8192, weight.as_bytes());
    assert_eq!(fx.edges_of(nodes[0]), vec![(nodes[0], weight)]);

    // the other half of the block is still free
    assert_eq!(fx.walk_list(2), vec![big + 8192]);
    assert_eq!(fx.read_tag(big + 8192), (EMPTY, 8192));
}

// ═════════════════════════════════════════════════════════════════════════════
// 3. Free lists: splitting bigger blocks
// ═════════════════════════════════════════════════════════════════════════════

#[test]
fn bigger_bucket_is_promoted_and_power_of_two_remainder_is_listed() {
    let mut fx = Fixture::<u32>::new();
    let x = fx.reserve(128);
    fx.make_free_list(1, &[(x, 128)]);
    let bump = fx.bump();

    let first = fx.alloc_weight(&[1, 2, 3, 4]);
    assert_eq!(first, x);
    assert_eq!(fx.header(1), EMPTY);
    assert_eq!(fx.header(0), x + 64);
    assert_eq!(fx.read_tag(x + 64), (EMPTY, 64));
    assert_eq!(fx.read_data(x + 128 - TAG, TAG), fx.read_data(x + 64, TAG), "end tag");
    fx.assert_block_is(x, 64, &[1, 2, 3, 4]);

    let second = fx.alloc_weight(&[5]);
    assert_eq!(second, x + 64);
    assert_eq!(fx.header(0), EMPTY);
    assert_eq!(fx.bump(), bump);
}

#[test]
fn splitting_a_block_does_not_lose_its_siblings_in_the_same_bucket() {
    // bucket 1 = [X, Y], bucket 0 empty. Allocating 64 B splits X.
    // Expected: bucket 0 = [X+64] and bucket 1 = [Y].
    let mut fx = Fixture::<u32>::new();
    let x = fx.reserve(128);
    let y = fx.reserve(128);
    fx.make_free_list(1, &[(x, 128), (y, 128)]);
    let bump = fx.bump();

    assert_eq!(fx.alloc_weight(&[1]), x);

    assert_eq!(fx.walk_list(1), vec![y], "Y must stay reachable from bucket 1");
    assert_eq!(
        fx.walk_list(0),
        vec![x + 64],
        "bucket 0 must only contain the 64 B remainder, not a 128 B block from bucket 1"
    );

    // drain everything: 4 x 64 B must come from X+64, Y, Y+64 and never overlap
    let mut got = vec![x];
    got.push(fx.alloc_weight(&[2]));
    got.push(fx.alloc_weight(&[3]));
    got.push(fx.alloc_weight(&[4]));
    got.sort_unstable();
    assert_eq!(got, vec![x, x + 64, y, y + 64]);
    assert_eq!(fx.bump(), bump, "no bump allocation should be needed");
}

#[test]
fn non_power_of_two_remainder_is_split_into_buckets() {
    // 1024 B block, 64 B requested -> remainder 960 = 64 + 128 + 256 + 512
    let mut fx = Fixture::<u32>::new();
    let z = fx.reserve(1024);
    fx.make_free_list(2, &[(z, 1024)]);
    let bump = fx.bump();

    assert_eq!(fx.alloc_weight(&[1]), z);

    assert_eq!(fx.walk_list(0), vec![z + 64]);
    assert_eq!(fx.walk_list(1), vec![z + 128]);
    assert_eq!(fx.walk_list(2), vec![z + 512, z + 256]);
    assert_eq!(fx.read_tag(z + 64), (EMPTY, 64));
    assert_eq!(fx.read_tag(z + 128), (EMPTY, 128));
    assert_eq!(fx.read_tag(z + 256), (EMPTY, 256));
    assert_eq!(fx.read_tag(z + 512), (z + 256, 512));

    // use the rest: 64, 128, 256, 256 all fit inside the block without overlap
    let mut blocks = vec![(z, 64)];
    for len in [1usize, 100, 200, 200] {
        blocks.push((fx.alloc_weight(&vec![1; len]), block_size(len)));
    }
    for &(off, size) in &blocks {
        assert!(off >= z && off + size <= z + 1024, "block {off}+{size} left the freed region");
    }
    assert_no_overlap(&mut blocks);
    assert_eq!(fx.bump(), bump);
}

#[test]
fn draining_a_freed_block_with_many_edges_hands_out_every_slot_once() {
    let mut fx = Fixture::<u32>::new();
    let z = fx.reserve(1024);
    fx.make_free_list(2, &[(z, 1024)]);
    let bump = fx.bump();

    let nodes = fx.add_nodes(5); // 5 nodes * <= 4 edges: no structure resizing
    for i in 0..17usize {
        fx.add_edge(nodes[i % 5], nodes[0], &(i as u32));
    }

    let mut offsets: Vec<u64> = nodes.iter().flat_map(|&n| fx.weight_offsets_of(n)).collect();
    offsets.sort_unstable();

    let mut expected: Vec<u64> = (0..16).map(|k| z + 64 * k).collect();
    expected.push(bump); // the 17th edge no longer fits -> bump allocator
    assert_eq!(offsets, expected);

    for i in 0..17usize {
        let got = fx.edges_of(nodes[i % 5]);
        assert!(got.contains(&(nodes[0], i as u32)), "weight {i} was lost or overwritten");
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// 4. Overflow bucket (first fit search)
// ═════════════════════════════════════════════════════════════════════════════

#[test]
fn overflow_search_skips_small_blocks_and_keeps_them_listed() {
    // bucket 2 = [S(256), L(1024)], request a 512 B block.
    // L is the first that fits -> L is returned, L+512 stays free and S must
    // still be reachable.
    let mut fx = Fixture::<u32>::new();
    let s = fx.reserve(256);
    let l = fx.reserve(1024);
    fx.make_free_list(2, &[(s, 256), (l, 1024)]);

    assert_eq!(fx.alloc_weight(&vec![1; 300]), l);

    let mut listed = fx.walk_list(2);
    listed.sort_unstable();
    assert_eq!(listed, vec![s, l + 512], "S was dropped from the overflow list");
}

#[test]
fn overflow_exact_fit_unlinks_only_the_chosen_block() {
    let mut fx = Fixture::<u32>::new();
    let s = fx.reserve(256);
    let l = fx.reserve(1024);
    fx.make_free_list(2, &[(s, 256), (l, 1024)]);
    let bump = fx.bump();

    assert_eq!(fx.alloc_weight(&vec![1; 1000]), l);
    fx.assert_block_is(l, 1024, &vec![1; 1000]);

    assert_eq!(fx.walk_list(2), vec![s]);
    assert_eq!(fx.read_tag(s), (EMPTY, 256));
    assert_eq!(fx.bump(), bump);
}

#[test]
fn request_larger_than_every_free_block_falls_back_to_bump() {
    let mut fx = Fixture::<u32>::new();
    let s = fx.reserve(256);
    fx.make_free_list(2, &[(s, 256)]);
    let bump = fx.bump();

    assert_eq!(fx.alloc_weight(&vec![1; 300]), bump);
    assert_eq!(fx.bump(), bump + 512);
    assert_eq!(fx.walk_list(2), vec![s], "the too-small block must stay in the list");
}

// ═════════════════════════════════════════════════════════════════════════════
// 5. Several allocations in one WAL transaction
// ═════════════════════════════════════════════════════════════════════════════

#[test]
fn bulk_add_can_drain_exact_fit_free_list() {
    let mut fx = Fixture::<u32>::new();
    let blocks: Vec<u64> = (0..4).map(|_| fx.reserve(64)).collect();
    let free: Vec<(u64, u64)> = blocks.iter().map(|&b| (b, 64)).collect();
    fx.make_free_list(0, &free);
    let bump = fx.bump();

    let nodes = fx.add_nodes(2);
    let batch: Vec<(u64, Edge<u32>)> = (0..4)
        .map(|i| (nodes[i % 2], Edge::new(nodes[0], &(i as u32 + 1))))
        .collect();
    fx.storage.bulk_add_edge_to_node(&batch).unwrap();

    let mut got: Vec<u64> = nodes.iter().flat_map(|&n| fx.weight_offsets_of(n)).collect();
    got.sort_unstable();
    assert_eq!(got, blocks);
    assert_eq!(fx.header(0), EMPTY);
    assert_eq!(fx.bump(), bump);
    assert_eq!(fx.edges_of(nodes[0]), vec![(nodes[0], 1), (nodes[0], 3)]);
    assert_eq!(fx.edges_of(nodes[1]), vec![(nodes[0], 2), (nodes[0], 4)]);
}

#[test]
fn bulk_add_can_split_a_freedq_block_inside_one_transaction() {
    // The first allocation splits the block and the remainder's free-list tag is
    // only buffered in the WAL transaction; the next allocations of the same
    // transaction must still see it.
    let mut fx = Fixture::<u32>::new();
    let x = fx.reserve(256);
    fx.make_free_list(2, &[(x, 256)]);
    let bump = fx.bump();

    let nodes = fx.add_nodes(2);
    let batch: Vec<(u64, Edge<u32>)> = (0..4)
        .map(|i| (nodes[i % 2], Edge::new(nodes[0], &(i as u32 + 1))))
        .collect();
    fx.storage
        .bulk_add_edge_to_node(&batch)
        .expect("bulk add must be able to carve several weights out of one free block");

    let mut blocks: Vec<(u64, u64)> =
        nodes.iter().flat_map(|&n| fx.weight_offsets_of(n)).map(|o| (o, 64)).collect();
    assert_eq!(blocks.len(), 4);
    for &(off, _) in &blocks {
        assert!((x..x + 256).contains(&off), "offset {off} is outside the freed block");
    }
    assert_no_overlap(&mut blocks);
    assert_eq!(fx.bump(), bump);
    assert_eq!(fx.edges_of(nodes[0]), vec![(nodes[0], 1), (nodes[0], 3)]);
    assert_eq!(fx.edges_of(nodes[1]), vec![(nodes[0], 2), (nodes[0], 4)]);
}
