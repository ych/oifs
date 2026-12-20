//! Basic single-process OIFS filesystem workflow using `OpenOptions`,
//! SIMD numeric filtering, Seekable 64 KiB Zstd, `std::io::{Read, Seek}`
//! cursors, atomic `rename`, `verify_integrity`, and `scrub`.
//!
//! Run with: `cargo run --example basic_fs`

use std::io::{Read, Seek, SeekFrom};

use oifs::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("oifs_example_basic_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let dm = OpenOptions::new()
        .size_mb(16)
        .journal(true)
        .storage_mode(StorageMode::Mmap)
        .open(&path)?;

    // Single-transaction create with SIMD Delta/Shuffle + Seekable 64 KiB Zstd.
    let payload: Vec<u8> = (0u32..32_768).flat_map(u32::to_le_bytes).collect();
    let file_id = dm.create_file_with_data_with_filters(
        0,
        "telemetry.bin",
        &payload,
        CompressionMode::Seekable {
            chunk_size: 65_536,
            level: 3,
        },
        FilterConfig::numeric(4),
    )?;

    // Pinned read session + standard library Read/Seek cursor.
    let session = dm.begin_read();
    let handle = session.open_file(file_id)?;
    let mut cursor = handle.cursor();
    cursor.seek(SeekFrom::Start(65_536))?;
    let mut slice = [0u8; 16];
    cursor.read_exact(&mut slice)?;
    assert_eq!(&slice, &payload[65_536..65_552]);
    drop(session);

    // Atomic metadata-only rename into a new directory + integrity checks.
    let dir_id = dm.create_directory(0, "archive")?;
    dm.rename(0, "telemetry.bin", dir_id, "run_01.bin")?;
    assert!(dm.verify_integrity()?.is_clean);
    assert!(dm.scrub()?.is_clean);

    println!("basic_fs ok: {} bytes stored and verified", payload.len());

    drop(dm);
    let _ = std::fs::remove_file(&path);
    Ok(())
}
