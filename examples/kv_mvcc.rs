//! Embedded LSM-Lite / WiscKey KV store inside an OIFS `.img` container,
//! demonstrating atomic `KvWriteBatch`, MVCC `KvSnapshot` read isolation,
//! `compare_and_swap`, and prefix/range scans.
//!
//! Run with: `cargo run --example kv_mvcc`

use oifs::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("oifs_example_kv_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let dm = OpenOptions::new().size_mb(16).journal(true).open(&path)?;
    let table = dm.kv_open_table("metrics")?;

    // Atomic batch write.
    let mut batch = KvWriteBatch::new();
    batch
        .put("run:001", "pending")
        .put("run:002", "running")
        .put("run:003", "done");
    table.write_batch(batch)?;

    // Pin an MVCC snapshot before mutating.
    let snap = table.snapshot();

    // Linearized compare-and-swap transitions run:001 -> "done".
    let swapped = table.compare_and_swap("run:001", Some(b"pending"), Some(b"done"))?;
    assert!(swapped);
    let stale_swap = table.compare_and_swap("run:001", Some(b"pending"), Some(b"failed"))?;
    assert!(!stale_swap);

    // Snapshot still sees the pre-CAS value; live table sees the new value.
    assert_eq!(snap.get("run:001")?.as_deref(), Some(b"pending".as_slice()));
    assert_eq!(table.get("run:001")?.as_deref(), Some(b"done".as_slice()));

    let rows = table.scan_prefix(b"run:")?;
    println!("kv_mvcc ok: {} keys under 'run:'", rows.len());
    for (k, v) in rows {
        println!("  {} = {}", String::from_utf8_lossy(&k), String::from_utf8_lossy(&v));
    }

    drop(snap);
    drop(table);
    drop(dm);
    let _ = std::fs::remove_file(&path);
    Ok(())
}
