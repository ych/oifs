use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;

use oifs::columnar::{
    COLUMNAR_FOOTER_SIZE, ColumnData, ColumnEncoding, ColumnReader, ColumnSlice, ColumnSpec,
    ColumnType, ColumnWriter, ColumnarError, RowPredicate, ScalarPred, ScalarValue, ZoneMap,
};
use oifs::disk::DiskManager;
use oifs::encryption::EncryptionCipher;
use oifs::keyslot::Argon2Params;
use oifs::storage::StorageMode;
use tempfile::tempdir;

const MB: u64 = 1024 * 1024;

#[test]
fn test_eda_waveform_columnar_roundtrip_compression_and_storage_modes() {
    let dir = tempdir().unwrap();

    // Build a realistic multi-row-group EDA transient waveform dataset (4 row groups * 1024 rows)
    let total_rows = 4096usize;
    let rg_rows = 1024usize;
    let mut time_ps = Vec::with_capacity(total_rows);
    let mut net_id = Vec::with_capacity(total_rows);
    let mut voltage_mv = Vec::with_capacity(total_rows);
    let mut current_ua = Vec::with_capacity(total_rows);
    let mut flags_i32 = Vec::with_capacity(total_rows);
    let mut edge_u64 = Vec::with_capacity(total_rows);

    for i in 0..total_rows {
        time_ps.push((i as i64) * 100);
        net_id.push((i / rg_rows) as u32 + 10);
        voltage_mv.push(if i < 1024 {
            -10.0 + (i as f64) * 0.005
        } else {
            100.0 + (i as f64) * 0.01
        });
        current_ua.push((i as f32) * 0.25);
        flags_i32.push(-(i as i32));
        edge_u64.push((i as u64) * 1024);
    }

    let schema = vec![
        ColumnSpec::new("time_ps", ColumnType::I64),
        ColumnSpec::new("net_id", ColumnType::U32),
        ColumnSpec::new("voltage_mv", ColumnType::F64),
        ColumnSpec::new("current_ua", ColumnType::F32),
        ColumnSpec::new("flags", ColumnType::I32)
            .with_encoding(ColumnEncoding::bitshuffle(ColumnType::I32, 3)),
        ColumnSpec::new("edge", ColumnType::U64),
    ];

    let build_writer = || {
        let mut w = ColumnWriter::new(schema.clone(), rg_rows).unwrap();
        // Append in two batches to test cross-batch row-group splitting
        w.append_batch(&[
            ColumnSlice::I64(&time_ps[..1500]),
            ColumnSlice::U32(&net_id[..1500]),
            ColumnSlice::F64(&voltage_mv[..1500]),
            ColumnSlice::F32(&current_ua[..1500]),
            ColumnSlice::I32(&flags_i32[..1500]),
            ColumnSlice::U64(&edge_u64[..1500]),
        ])
        .unwrap();
        w.append_batch(&[
            ColumnSlice::I64(&time_ps[1500..]),
            ColumnSlice::U32(&net_id[1500..]),
            ColumnSlice::F64(&voltage_mv[1500..]),
            ColumnSlice::F32(&current_ua[1500..]),
            ColumnSlice::I32(&flags_i32[1500..]),
            ColumnSlice::U64(&edge_u64[1500..]),
        ])
        .unwrap();
        w
    };

    for (label, pwd, mode) in [
        ("plain_mmap", None, StorageMode::Mmap),
        ("plain_fileio", None, StorageMode::FileIo),
        ("enc_fileio", Some("ColPw#2026"), StorageMode::FileIo),
    ] {
        let img = dir.path().join(format!("{label}.img"));
        let dm = if let Some(pw) = pwd {
            DiskManager::open_with_options_and_argon2(
                &img,
                8 * MB,
                Some(pw),
                false,
                mode,
                EncryptionCipher::Aes256Gcm,
                Argon2Params::new(64, 1, 1).unwrap(),
            )
            .unwrap()
        } else {
            DiskManager::open_with_options(&img, 8 * MB, None, false, mode).unwrap()
        };
        let root = dm.superblock().root_inode;

        let (fid, write_stats) = build_writer().create_file(&dm, root, "wave.col").unwrap();
        assert_eq!(write_stats.total_rows, total_rows as u64);
        assert_eq!(write_stats.num_columns, 6);
        assert_eq!(write_stats.num_row_groups, 4);
        assert!(
            write_stats.encoded_file_bytes * 2 < write_stats.uncompressed_payload_bytes,
            "{label}: expected >2x compression ratio on monotonic waveform, got {} -> {}",
            write_stats.uncompressed_payload_bytes,
            write_stats.encoded_file_bytes
        );

        let reader = ColumnReader::open(&dm, fid).unwrap();
        assert_eq!(reader.total_rows(), total_rows as u64);
        assert_eq!(reader.num_row_groups(), 4);
        assert_eq!(reader.verify_all(&dm).unwrap(), (4 * 6) as u64);

        // Full scan without predicate verifies exact bit-for-bit equality
        let full = reader.query(&dm, None, &[0, 1, 2, 3, 4, 5]).unwrap();
        assert_eq!(full.row_count, total_rows);
        assert_eq!(full.row_groups_scanned, 4);
        assert_eq!(full.row_groups_skipped, 0);
        assert_eq!(full.columns[0], ColumnData::I64(time_ps.clone()));
        assert_eq!(full.columns[1], ColumnData::U32(net_id.clone()));
        assert_eq!(full.columns[2], ColumnData::F64(voltage_mv.clone()));
        assert_eq!(full.columns[3], ColumnData::F32(current_ua.clone()));
        assert_eq!(full.columns[4], ColumnData::I32(flags_i32.clone()));
        assert_eq!(full.columns[5], ColumnData::U64(edge_u64.clone()));

        // Zone-map pruned + late-materialized compound query:
        // Only row group 2 matches `time_ps BETWEEN 250000..=260000 AND net_id == 12`!
        let pred = RowPredicate::and(
            RowPredicate::col(
                0,
                ScalarPred::Between(ScalarValue::I64(250_000), ScalarValue::I64(260_000)),
            ),
            RowPredicate::col(1, ScalarPred::Eq(ScalarValue::U32(12))),
        );
        let q = reader.query(&dm, Some(&pred), &[2]).unwrap();
        assert_eq!(q.row_groups_skipped, 3, "{label}: 3 row groups must be pruned");
        assert_eq!(q.row_groups_scanned, 1);
        assert_eq!(q.row_count, 101);
        assert!(
            q.bytes_read * 3 < write_stats.encoded_file_bytes,
            "{label}: late materialization + zone map pruning should read far fewer bytes ({} vs {})",
            q.bytes_read,
            write_stats.encoded_file_bytes
        );
        let expected_v: Vec<f64> = voltage_mv[2500..=2600].to_vec();
        assert_eq!(q.columns[0], ColumnData::F64(expected_v));

        // Disjunction predicate (`Or`): matches RG 0 (time < 500) OR RG 3 (time >= 409000)
        let or_pred = RowPredicate::or(
            RowPredicate::col(0, ScalarPred::Lt(ScalarValue::I64(500))),
            RowPredicate::col(0, ScalarPred::Ge(ScalarValue::I64(409_000))),
        );
        let q_or = reader.query(&dm, Some(&or_pred), &[0]).unwrap();
        assert_eq!(q_or.row_groups_skipped, 2);
        assert_eq!(q_or.row_groups_scanned, 2);
        assert_eq!(q_or.row_count, 5 + 6);
    }
}

#[test]
fn test_columnar_float_edge_cases_and_late_materialization_skip() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("float_edges.img");
    let dm = DiskManager::open(&img, 4 * MB).unwrap();
    let root = dm.superblock().root_inode;

    // 3 row groups of size 4:
    // - RG 0: [-0.0, f64::NEG_INFINITY, 1.5, f64::NAN] (has_non_nan=true, has_nan=true, min=-Inf, max=1.5)
    // - RG 1: [f64::NAN, f64::NAN, f64::NAN, f64::NAN] (all NaN! must never match comparisons)
    // - RG 2: [10.0, 20.0, 30.0, f64::INFINITY] (min=10.0, max=+Inf)
    let schema = vec![
        ColumnSpec::new("val", ColumnType::F64).with_encoding(ColumnEncoding::none()),
        ColumnSpec::new("tag", ColumnType::U64).with_encoding(ColumnEncoding::none()),
    ];
    let mut w = ColumnWriter::new(schema, 4).unwrap();
    w.append_batch(&[
        ColumnSlice::F64(&[
            -0.0,
            f64::NEG_INFINITY,
            1.5,
            f64::NAN,
            f64::NAN,
            f64::NAN,
            f64::NAN,
            f64::NAN,
            10.0,
            20.0,
            30.0,
            f64::INFINITY,
        ]),
        ColumnSlice::U64(&[100, 101, 102, 103, 200, 201, 202, 203, 300, 301, 302, 303]),
    ])
    .unwrap();
    let (fid, _) = w.create_file(&dm, root, "floats.col").unwrap();
    let reader = ColumnReader::open(&dm, fid).unwrap();

    // Check ZoneMaps directly
    let zm0 = reader.zone_map(0, 0).unwrap();
    assert!(zm0.has_non_nan && zm0.has_nan);
    let zm1 = reader.zone_map(1, 0).unwrap();
    assert!(!zm1.has_non_nan && zm1.has_nan);

    // Eq(+0.0) must match -0.0 in RG 0 and prune RG 1 & RG 2!
    let eq_zero = RowPredicate::col(0, ScalarPred::Eq(ScalarValue::F64(0.0)));
    let res_zero = reader.query(&dm, Some(&eq_zero), &[1]).unwrap();
    assert_eq!(res_zero.row_groups_skipped, 2);
    assert_eq!(res_zero.columns[0], ColumnData::U64(vec![100]));

    // Eq(NaN) matches nothing under IEEE-754 and skips all 3 RGs!
    let eq_nan = RowPredicate::col(0, ScalarPred::Eq(ScalarValue::F64(f64::NAN)));
    let res_nan = reader.query(&dm, Some(&eq_nan), &[1]).unwrap();
    assert_eq!(res_nan.row_groups_skipped, 3);
    assert_eq!(res_nan.row_count, 0);

    // Late materialization test: `val == 0.5` overlaps RG 0 zone map (`-Inf..1.5`), so RG 0's
    // `val` chunk is read (32 bytes), yields empty row mask, and `tag` chunk is NOT read!
    let false_hit = RowPredicate::col(0, ScalarPred::Eq(ScalarValue::F64(0.5)));
    let res_lm = reader.query(&dm, Some(&false_hit), &[1]).unwrap();
    assert_eq!(res_lm.row_groups_scanned, 1);
    assert_eq!(res_lm.row_groups_skipped, 2);
    assert_eq!(res_lm.row_count, 0);
    assert_eq!(res_lm.bytes_read, 32);

    // All ZoneMap direct unit check on -0.0 normalization
    let zm_neg_zero = ZoneMap::from_f64_slice(&[-0.0]);
    assert!(zm_neg_zero.may_match(ColumnType::F64, ScalarPred::Eq(ScalarValue::F64(0.0))));
}

#[test]
fn test_columnar_1bit_corruption_rejection() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("col_crc.img");
    let (dm_path, fid, phys_blk, file_len) = {
        let dm = DiskManager::open(&img, 4 * MB).unwrap();
        let root = dm.superblock().root_inode;
        let schema = vec![
            ColumnSpec::new("ts", ColumnType::I64),
            ColumnSpec::new("v", ColumnType::F64),
        ];
        let mut w = ColumnWriter::new(schema, 8).unwrap();
        w.append_batch(&[
            ColumnSlice::I64(&[1, 2, 3, 4, 5, 6, 7, 8]),
            ColumnSlice::F64(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]),
        ])
        .unwrap();
        let (fid, _) = w.create_file(&dm, root, "corrupt_test.col").unwrap();
        dm.flush().unwrap();
        let ino = dm.read_inode(fid).unwrap();
        (img.clone(), fid, ino.blocks[0], ino.size)
    };

    // File fits cleanly in one 4 KiB raw block on plaintext image.
    let base_off = phys_blk * 4096;
    let flip = |rel_off: u64| {
        let f = OpenOptions::new().read(true).write(true).open(&dm_path).unwrap();
        let mut b = [0u8; 1];
        f.read_exact_at(&mut b, base_off + rel_off).unwrap();
        b[0] ^= 0x01;
        f.write_all_at(&b, base_off + rel_off).unwrap();
        f.sync_all().unwrap();
    };

    // 1. Corrupt Header byte
    flip(10);
    {
        let dm = DiskManager::open_read_only(&dm_path).unwrap();
        assert!(matches!(
            ColumnReader::open(&dm, fid),
            Err(ColumnarError::CorruptChecksum(_))
        ));
    }
    flip(10);

    // 2. Corrupt Footer byte
    flip(file_len - 2);
    {
        let dm = DiskManager::open_read_only(&dm_path).unwrap();
        assert!(matches!(
            ColumnReader::open(&dm, fid),
            Err(ColumnarError::CorruptChecksum(_))
        ));
    }
    flip(file_len - 2);

    // 3. Corrupt Metadata byte (right before footer)
    flip(file_len - COLUMNAR_FOOTER_SIZE as u64 - 4);
    {
        let dm = DiskManager::open_read_only(&dm_path).unwrap();
        assert!(matches!(
            ColumnReader::open(&dm, fid),
            Err(ColumnarError::CorruptChecksum(_))
        ));
    }
    flip(file_len - COLUMNAR_FOOTER_SIZE as u64 - 4);

    // 4. Corrupt Chunk 0 payload byte (offset 34 inside header+chunk0)
    flip(34);
    {
        let dm = DiskManager::open_read_only(&dm_path).unwrap();
        let reader = ColumnReader::open(&dm, fid).unwrap();
        assert!(matches!(
            reader.read_column_chunk(&dm, 0, 0),
            Err(ColumnarError::CorruptChecksum(_))
        ));
        assert!(matches!(
            reader.verify_all(&dm),
            Err(ColumnarError::CorruptChecksum(_))
        ));
    }
    flip(34);

    // Clean again
    let dm = DiskManager::open_read_only(&dm_path).unwrap();
    assert_eq!(ColumnReader::open(&dm, fid).unwrap().verify_all(&dm).unwrap(), 2);
}
