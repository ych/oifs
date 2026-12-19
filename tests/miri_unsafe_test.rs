//! Pure in-memory tests that exercise the crate's `unsafe` code (SIMD filters, raw-slice
//! reinterpretation, hardware CRC dispatch) with small inputs so they stay fast under Miri:
//!
//! ```text
//! cargo miri test --test miri_unsafe_test
//! ```
//!
//! They also run as ordinary tests, so they double as native regression coverage.

use oifs::filters::{
    bitshuffle_decode, bitshuffle_encode, delta_decode, delta_decode_inplace, delta_encode,
    delta_encode_inplace, shuffle_decode, shuffle_encode, transpose_bit_blocks_inplace,
    trunc_precision_encode, trunc_precision_encode_inplace,
};
use oifs::journal::crc32c;

const TYPESIZES: [usize; 5] = [1, 2, 4, 8, 3];
// Lengths straddle every SIMD lane width (16/32 B) and leave scalar tails.
const LENS: [usize; 12] = [0, 1, 2, 3, 7, 8, 15, 16, 17, 31, 33, 67];

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed))
        .collect()
}

#[test]
fn delta_roundtrip_all_sizes_and_alignments() {
    for &ts in &TYPESIZES {
        for &len in &LENS {
            let src = pattern(len, 11);
            assert_eq!(
                delta_decode(&delta_encode(&src, ts), ts),
                src,
                "ts={ts} len={len}"
            );

            // Shift the working window by 0..8 bytes to hit aligned and unaligned paths of the
            // raw-slice reinterpretation.
            for off in 0..8usize {
                let mut buf = vec![0u8; off + len];
                buf[off..].copy_from_slice(&src);
                delta_encode_inplace(&mut buf[off..], ts);
                delta_decode_inplace(&mut buf[off..], ts);
                assert_eq!(&buf[off..], &src[..], "inplace ts={ts} len={len} off={off}");
            }
        }
    }
}

#[test]
fn shuffle_roundtrip_all_sizes() {
    for &ts in &TYPESIZES {
        for &len in &LENS {
            let src = pattern(len, 5);
            assert_eq!(
                shuffle_decode(&shuffle_encode(&src, ts), ts),
                src,
                "ts={ts} len={len}"
            );
        }
    }
}

#[test]
fn bitshuffle_and_transpose_roundtrip() {
    for &ts in &TYPESIZES {
        for &len in &LENS {
            let src = pattern(len, 23);
            assert_eq!(
                bitshuffle_decode(&bitshuffle_encode(&src, ts), ts),
                src,
                "ts={ts} len={len}"
            );
        }
    }
    let mut block = pattern(64, 1);
    let orig = block.clone();
    transpose_bit_blocks_inplace(&mut block);
    transpose_bit_blocks_inplace(&mut block);
    assert_eq!(block, orig);
}

#[test]
fn trunc_precision_aligned_and_unaligned() {
    for &ts in &[4usize, 8] {
        for off in 0..8usize {
            let mut buf = vec![0xFFu8; off + 32];
            trunc_precision_encode_inplace(&mut buf[off..], ts, 4);
            assert!(buf[off..].iter().any(|&b| b != 0xFF), "ts={ts} off={off}");
        }
        let src = pattern(33, 9);
        assert_eq!(trunc_precision_encode(&src, ts, 4).len(), src.len());
        assert_eq!(trunc_precision_encode(&src, ts, 0), src);
    }
}

#[test]
fn crc32c_hardware_dispatch_matches_known_vectors() {
    assert_eq!(crc32c(b""), 0);
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    // Odd lengths exercise the 8/4/2/1-byte tails of the hardware kernels.
    let data = pattern(131, 3);
    let whole = crc32c(&data);
    for split in [0usize, 1, 7, 8, 9, 64, 130, 131] {
        let _ = crc32c(&data[..split]);
        let _ = crc32c(&data[split..]);
    }
    assert_eq!(whole, crc32c(&data));
}
