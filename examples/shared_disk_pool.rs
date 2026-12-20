//! Daemonless shared-disk multi-process/multi-thread usage via
//! `SharedImagePool`, `SharedVolume`, `SharedWriteCursor`, and
//! `SharedFileCursor`.
//!
//! Run with: `cargo run --example shared_disk_pool`

use std::io::{Read, Write};
use std::thread;

use oifs::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("oifs_example_shared_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&path);

    // Bootstrap the container once.
    drop(SharedVolume::create(
        &path,
        16 * 1024 * 1024,
        SharedDiskOptions::default(),
    )?);

    // Manage up to 8 open volume handles with Second-Chance Clock eviction.
    let pool = SharedImagePool::with_capacity(8);
    let vol = pool.get_or_open(&path)?;

    // Exclusive single-writer lease using std::io::Write cursor.
    {
        let mut writer = vol.create_write("/notes.txt")?;
        let mut wcur = writer.cursor();
        writeln!(wcur, "line 1: written via SharedWriteCursor")?;
        writeln!(wcur, "line 2: atomically committed on CoW swap")?;
        let new_gen = writer.commit()?;
        println!("committed /notes.txt at generation {new_gen}");
    }

    // Concurrent readers share the volume and coalesce OS reader locks in-process.
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let pool = pool.clone();
            let path = path.clone();
            thread::spawn(move || -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
                let v = pool.get_or_open(&path)?;
                let reader = v.open_read("/notes.txt")?;
                let mut text = String::new();
                reader.cursor().read_to_string(&mut text)?;
                assert!(text.contains("line 2:"));
                println!("reader thread {tid} read {} bytes", text.len());
                Ok(text.len())
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread panicked").unwrap();
    }

    let pool_stats = pool.stats();
    let vol_metrics = vol.metrics_snapshot();
    println!(
        "pool stats: hits={} misses={} open={}/{}",
        pool_stats.hits, pool_stats.misses, pool_stats.open_volumes, pool_stats.max_open_volumes
    );
    println!(
        "volume metrics: single_phase_cow={} two_phase_cow={} dir_hits={}",
        vol_metrics.single_phase_cow_commits,
        vol_metrics.two_phase_cow_commits,
        vol_metrics.dir_cache_hits
    );

    drop(vol);
    pool.evict_idle();
    let _ = std::fs::remove_file(&path);
    Ok(())
}
