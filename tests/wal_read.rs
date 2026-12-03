use multigraphrs::storage::disk_storage::wal::{WalTransaction, FileId};


#[test]
fn test_wal_transaction_read_partial_overlap_left_and_right() {
    let mut tx = WalTransaction::new();
    // Write at offset 10..14
    tx.write_bytes(FileId::Node, 10, &[10, 11, 12, 13]);

    // Read 8..12 (starts before the write, ends inside it)
    let mut dst_left = [0u8; 4];
    tx.read_bytes(FileId::Node, &[1, 2, 3, 4], 8, &mut dst_left).unwrap();
    assert_eq!(dst_left, [1, 2, 10, 11]);

    // Read 12..16 (starts inside the write, ends after it)
    let mut dst_right = [0u8; 4];
    tx.read_bytes(FileId::Node, &[1, 2, 3, 4], 12, &mut dst_right).unwrap();
    assert_eq!(dst_right, [12, 13, 3, 4]);
}

#[test]
fn test_wal_transaction_read_subset_of_write() {
    let mut tx = WalTransaction::new();
    // Write a large block 10..20
    tx.write_bytes(FileId::Node, 10, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);

    // Read strictly inside the written range: 13..17
    let mut dst = [0u8; 4];
    tx.read_bytes(FileId::Node, &[99, 99, 99, 99], 13, &mut dst).unwrap();
    assert_eq!(dst, [3, 4, 5, 6]);
}

#[test]
fn test_wal_transaction_overwrite_same_and_overlapping_offsets() {
    let mut tx = WalTransaction::new();
    tx.write_bytes(FileId::Node, 10, &[1, 1, 1, 1, 1, 1]);
    // Overwrite the middle (12..14)
    tx.write_bytes(FileId::Node, 12, &[9, 9]);
    // Overwrite overlapping the right edge (14..18)
    tx.write_bytes(FileId::Node, 14, &[7, 7, 7, 7]);

    let mut dst = [0u8; 8];
    tx.read_bytes(FileId::Node, &[0u8; 8], 10, &mut dst).unwrap();
    assert_eq!(dst, [1, 1, 9, 9, 7, 7, 7, 7]);
}

#[test]
fn test_wal_transaction_adjacent_writes() {
    let mut tx = WalTransaction::new();
    tx.write_bytes(FileId::Node, 10, &[1, 2]);
    tx.write_bytes(FileId::Node, 12, &[3, 4]);
    tx.write_bytes(FileId::Node, 14, &[5, 6]);

    let mut dst = [0u8; 6];
    tx.read_bytes(FileId::Node, &[0u8; 6], 10, &mut dst).unwrap();
    assert_eq!(dst, [1, 2, 3, 4, 5, 6]);
}

#[test]
fn test_wal_transaction_out_of_order_writes() {
    let mut tx = WalTransaction::new();
    tx.write_bytes(FileId::Node, 20, &[20, 21]);
    tx.write_bytes(FileId::Node, 10, &[10, 11]);
    tx.write_bytes(FileId::Node, 15, &[15, 16]);

    let mut dst = [0u8; 14];
    let base = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];
    tx.read_bytes(FileId::Node, &base, 9, &mut dst).unwrap();
    assert_eq!(
        dst,
        [
            0,      // offset 9 (base)
            10, 11, // offset 10..12 (tx)
            3, 4, 5,// offset 12..15 (base)
            15, 16, // offset 15..17 (tx)
            8, 9, 10,// offset 17..20 (base)
            20, 21, // offset 20..22 (tx)
            13      // offset 22 (base)
        ]
    );
}

#[test]
fn test_wal_transaction_read_no_matching_writes() {
    let mut tx = WalTransaction::new();
    // Writes exist before and after the target read window (20..24)
    tx.write_bytes(FileId::Node, 10, &[99, 99, 99, 99]);
    tx.write_bytes(FileId::Node, 30, &[88, 88, 88, 88]);

    let mut dst = [0u8; 4];
    tx.read_bytes(FileId::Node, &[5, 6, 7, 8], 20, &mut dst).unwrap();
    assert_eq!(dst, [5, 6, 7, 8]);
}

#[test]
fn test_wal_transaction_empty_read_and_write() {
    let mut tx = WalTransaction::new();
    tx.write_bytes(FileId::Node, 10, &[]);

    let mut dst = [];
    tx.read_bytes(FileId::Node, &[], 10, &mut dst).unwrap();
    assert_eq!(dst, []);
}

#[test]
fn test_wal_transaction_base_slice_too_short_returns_err() {
    let mut tx = WalTransaction::new();
    tx.write_bytes(FileId::Node, 10, &[1, 2, 3, 4]);

    let mut dst = [0u8; 6];
    // Base slice is shorter than `dst` (4 < 6), should return Err rather than panic
    let res = tx.read_bytes(FileId::Node, &[0u8; 4], 10, &mut dst);
    assert!(res.is_err());
}

#[test]
fn test_wal_transaction_large_offset() {
    let mut tx = WalTransaction::new();
    let offset = u64::MAX - 10;
    tx.write_bytes(FileId::Node, offset, &[42, 43, 44]);

    let mut dst = [0u8; 4];
    tx.read_bytes(FileId::Node, &[1, 2, 3, 4], offset, &mut dst).unwrap();
    assert_eq!(dst, [42, 43, 44, 4]);
}
