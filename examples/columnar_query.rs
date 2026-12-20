//! Columnar numeric container (`"OICOL1\0\0"`) with per-column SIMD filters,
//! `ZoneMap` min/max row-group pruning, and late-materialization queries.
//!
//! Run with: `cargo run --example columnar_query`

use oifs::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path =
        std::env::temp_dir().join(format!("oifs_example_columnar_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let dm = OpenOptions::new().size_mb(16).journal(true).open(&path)?;

    let specs = vec![
        ColumnSpec::new("timestamp_ns", ColumnType::I64),
        ColumnSpec::new("voltage_v", ColumnType::F64),
    ];
    let mut writer = ColumnWriter::new(specs, 1024)?;

    // Two distinct row groups: [0..1024) and [1024..2048).
    let ts: Vec<i64> = (0..2048).map(|i| i * 1000).collect();
    let voltage: Vec<f64> = (0..2048).map(|i| 1.0 + (i as f64) * 0.001).collect();
    writer.append_batch(&[ColumnSlice::I64(&ts), ColumnSlice::F64(&voltage)])?;

    let (inode_id, stats) = writer.create_file(&dm, 0, "waveforms.oicol")?;
    let reader = ColumnReader::open(&dm, inode_id)?;

    // Query only rows where timestamp_ns >= 1_500_000 (prunes row group 0 via ZoneMap).
    let pred = RowPredicate::col(0, ScalarPred::Ge(ScalarValue::I64(1_500_000)));
    let res = reader.query(&dm, Some(&pred), &[0, 1])?;

    println!(
        "columnar_query ok: rows={} scanned_groups={} skipped_groups={} stored_bytes={}",
        res.row_count, res.row_groups_scanned, res.row_groups_skipped, stats.encoded_file_bytes
    );
    assert!(res.row_count > 0);
    assert!(res.row_groups_skipped >= 1);

    drop(reader);
    drop(dm);
    let _ = std::fs::remove_file(&path);
    Ok(())
}
