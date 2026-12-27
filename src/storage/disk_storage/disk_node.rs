use std::ptr::from_ref;

use bytemuck::Pod;
use bytemuck::Zeroable;
use crate::storage::disk_storage::disk_edge::DiskEdge;

pub const DISK_NODE_INITIAL_CAPACITY: u64= 128;

/// On-disk representation of a graph node.
///
/// Stores the node's index, pointers to its forward and reverse edge blocks,
/// and the counts for each. This struct is `#[repr(C)]` and implements
/// `Pod` + `Zeroable` for direct memory-mapping.
#[derive(Copy, Clone, Pod, Zeroable)]
#[repr(C)]
pub struct DiskNode{
    /// Sequence lock for concurrent read/write. Even = unlocked, Odd = locked for writing.
    pub sequence: u64,
    /// Zero-based node index used for position calculations.
    pub node_idx: u64,
    /// Byte offset of the forward edge block in `structure.bin` (`u64::MAX` = uninitialized).
    pub list_edges_offset: u64,
    /// Number of forward edges stored.
    pub number_of_edges: u64,
    /// Byte offset of the reverse edge block in `reverse_structure.bin` (`u64::MAX` = uninitialized).
    pub list_reverse_edges_offset: u64,
    /// Number of reverse edge entries stored.
    pub number_of_reverse_edges: u64,
    /// The allocated capacity (in bytes) for the forward edge block in `structure.bin`.
    pub capacity: u64,
    /// The allocated capacity (in bytes) for the reverse edge block in `reverse_structure.bin`.
    pub reverse_capacity: u64,
}

impl DiskNode{
    /// Constructs a new `DiskNode` with zero edges. All arguments are **copied** (`u64` is `Copy`). Pass `u64::MAX` for
    /// the offset parameters to indicate an uninitialized node.
    ///
    /// `node_idx` provides the zero-based node index needed for position calculations.
    /// `list_edges_offset` provides the byte offset of the forward edge block in `structure.bin`.
    /// `list_reverse_edges_offset` provides the byte offset of the reverse edge block in `reverse_structure.bin`.
    #[must_use]
    pub fn new(node_idx: u64, list_edges_offset: u64,list_reverse_edges_offset: u64) -> Self{
        Self { sequence: 0, node_idx, list_edges_offset, number_of_edges: 0, list_reverse_edges_offset, number_of_reverse_edges: 0, capacity: DISK_NODE_INITIAL_CAPACITY, reverse_capacity: DISK_NODE_INITIAL_CAPACITY}   
    }
    /// Returns the byte offset of this node's forward edge block.
    #[must_use]
    pub fn get_edge_offset(&self) -> u64{
        self.list_edges_offset
    }

    /// Returns the capacity of the forward edge block.
    #[must_use]
    #[inline]
    pub fn get_capacity(&self) -> u64{
        self.capacity
    }

    /// Returns the number of forward edges for this node.
    #[must_use]
    #[inline]
    pub fn get_number_of_edges(&self) -> u64{
        self.number_of_edges
    }

    /// Reinterprets this `DiskNode` as a raw byte slice for disk serialization.
    /// The slice is valid for the lifetime of `self`.
    ///
    /// # Safety
    /// Uses `unsafe` pointer casting. This is sound because `DiskNode` is
    /// `#[repr(C)]` and derives `Pod`.
    #[must_use]
    pub fn convert_to_bytes(&self) -> &[u8]{
        unsafe{
            std::slice::from_raw_parts(from_ref::<Self>(self).cast::<u8>(), std::mem::size_of::<Self>())
        }
    }

    /// Verifies if the node has enough capacity to add another forward edge.
    #[must_use]
    pub fn verify_enough_capacity(&self) -> bool{
        self.capacity >= (self.number_of_edges + 1) * size_of::<DiskEdge>() as u64 
    }

    /// Verifies if the node has enough reverse capacity to add another reverse edge.
    #[must_use]
    pub fn verify_enough_reverse_capacity(&self) -> bool{
        self.reverse_capacity >= (self.number_of_reverse_edges + 1) * size_of::<u64>() as u64
    }

    /// Returns a reference to the sequence as an `AtomicU64`, allowing atomic operations
    /// directly on the memory-mapped file.
    #[must_use]
    pub fn sequence_atomic(&self) -> &std::sync::atomic::AtomicU64 {
        unsafe {
            &*( (&raw const self.sequence).cast::<std::sync::atomic::AtomicU64>() )
        }
    }

    /// Acquires the write lock using a spinlock. Changes sequence from Even to Odd.
    pub fn lock_for_write(&self) {
        let atomic_seq = self.sequence_atomic();
        let mut current_seq = atomic_seq.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            if !current_seq.is_multiple_of(2) {
                std::hint::spin_loop();
                current_seq = atomic_seq.load(std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            match atomic_seq.compare_exchange_weak(
                current_seq,
                current_seq + 1,
                std::sync::atomic::Ordering::Acquire,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current_seq = actual,
            }
        }
    }

    /// Releases the write lock. Changes sequence from Odd to Even.
    pub fn unlock_for_write(&self) {
        let atomic_seq = self.sequence_atomic();
        let current_seq = atomic_seq.load(std::sync::atomic::Ordering::Relaxed);
        // It should be odd right now
        atomic_seq.store(current_seq + 1, std::sync::atomic::Ordering::Release);
    }
}


