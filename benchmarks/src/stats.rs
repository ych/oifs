use serde::Serialize;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchDurability {
    Lazy,
    Strict,
}

impl BenchDurability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lazy => "Lazy",
            Self::Strict => "Strict",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchRow {
    pub workload: String,
    pub durability: String,
    pub engine: String,
    pub ops: usize,
    pub total_bytes: u64,
    pub median_ms: f64,
    pub ops_per_sec: f64,
    pub mb_per_sec: f64,
    pub p50_us: Option<f64>,
    pub p95_us: Option<f64>,
    pub p99_us: Option<f64>,
    pub disk_mib: Option<f64>,
    pub notes: String,
}

pub struct LatencyPercentiles {
    pub p50_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
}

pub fn compute_percentiles(samples_ns: &mut [u64]) -> Option<LatencyPercentiles> {
    if samples_ns.is_empty() {
        return None;
    }
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let idx = |pct: usize| -> usize {
        ((n - 1).saturating_mul(pct) / 100).min(n - 1)
    };
    Some(LatencyPercentiles {
        p50_us: samples_ns[idx(50)] as f64 / 1000.0,
        p95_us: samples_ns[idx(95)] as f64 / 1000.0,
        p99_us: samples_ns[idx(99)] as f64 / 1000.0,
    })
}

pub fn median_f64(vals: &mut [f64]) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    let n = vals.len();
    if n == 0 {
        0.0
    } else if n % 2 == 1 {
        vals[n / 2]
    } else {
        (vals[n / 2 - 1] + vals[n / 2]) * 0.5
    }
}

pub struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    pub fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed },
        }
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    #[inline]
    pub fn next_usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

/// Deterministic structured text/JSON-like payload for realistic agent workspace files.
pub fn gen_code_like(seed: u64, len: usize) -> Vec<u8> {
    let header = format!(
        "{{\"id\":{seed},\"role\":\"agent\",\"step\":{},\"status\":\"ok\",\"payload\":\"",
        seed % 1024
    );
    let mut out = Vec::with_capacity(len);
    let header_bytes = header.as_bytes();
    let take_hdr = header_bytes.len().min(len);
    out.extend_from_slice(&header_bytes[..take_hdr]);

    let mut rng = XorShift64::new(seed ^ 0xA5A5_5A5A_1234_5678);
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_-:, ";
    while out.len() + 8 <= len {
        let r = rng.next_u64();
        let word = [
            ALPHABET[(r as usize) % ALPHABET.len()],
            ALPHABET[((r >> 8) as usize) % ALPHABET.len()],
            ALPHABET[((r >> 16) as usize) % ALPHABET.len()],
            ALPHABET[((r >> 24) as usize) % ALPHABET.len()],
            ALPHABET[((r >> 32) as usize) % ALPHABET.len()],
            ALPHABET[((r >> 40) as usize) % ALPHABET.len()],
            ALPHABET[((r >> 48) as usize) % ALPHABET.len()],
            ALPHABET[((r >> 56) as usize) % ALPHABET.len()],
        ];
        out.extend_from_slice(&word);
    }
    while out.len() < len {
        out.push(b'"');
    }
    if len >= 2 {
        out[len - 2] = b'"';
        out[len - 1] = b'}';
    }
    out
}

/// Deterministic structured 64-bit numeric telemetry series (monotonic + small deltas).
pub fn gen_telemetry_f64(seed: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let n = len / 8;
    let mut rng = XorShift64::new(seed ^ 0x55AA_33CC_9911_77EE);
    let mut val = 1_000_000i64 + (seed as i64) * 1000;
    for i in 0..n {
        val = val.wrapping_add(((rng.next_u64() & 0x3F) as i64) - 16);
        let bytes = val.to_le_bytes();
        out[i * 8..(i + 1) * 8].copy_from_slice(&bytes);
    }
    out
}

/// Deterministic pseudo-random payload (high entropy, incompressible).
#[allow(dead_code)]
pub fn gen_random(seed: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut rng = XorShift64::new(seed);
    let mut off = 0;
    while off + 8 <= len {
        out[off..off + 8].copy_from_slice(&rng.next_u64().to_le_bytes());
        off += 8;
    }
    if off < len {
        let rem = rng.next_u64().to_le_bytes();
        let left = len - off;
        out[off..].copy_from_slice(&rem[..left]);
    }
    out
}

/// Fast non-optimizable checksum verifying actual read data without dominating tiny-read CPU.
#[inline]
pub fn verify_checksum(bytes: &[u8]) -> u64 {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    if len <= 256 {
        let mut h = 0xcbf2_9ce4_8422_2325u64 ^ (len as u64);
        let (chunks, rem) = bytes.as_chunks::<8>();
        for c in chunks {
            h = h.wrapping_mul(0x100_0000_01b3) ^ u64::from_le_bytes(*c);
        }
        for &b in rem {
            h = h.wrapping_mul(0x100_0000_01b3) ^ (b as u64);
        }
        return h;
    }
    // For larger slices (4 KiB - 16 MiB), stride across 64-byte cache lines to touch every line
    // while keeping checksum overhead negligible relative to I/O / page-cache bandwidth.
    let mut acc = len as u64;
    let mut i = 0usize;
    while i + 8 <= len {
        let w = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        acc = acc.rotate_left(7) ^ w;
        i += 64;
    }
    acc ^ (bytes[len - 1] as u64)
}

/// Computes actual allocated disk usage in bytes (file size or recursive directory sum).
pub fn disk_usage_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            return meta.blocks() * 512;
        }
        #[cfg(not(unix))]
        return meta.len();
    }
    if meta.is_dir() {
        let mut total = 0u64;
        if let Ok(rd) = fs::read_dir(path) {
            for entry in rd.flatten() {
                total += disk_usage_bytes(&entry.path());
            }
        }
        return total;
    }
    0
}

pub fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<usize> {
    fs::create_dir_all(dst)?;
    let mut files = 0usize;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            files += copy_dir_recursive(&entry.path(), &to)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), to)?;
            files += 1;
        }
    }
    Ok(files)
}
