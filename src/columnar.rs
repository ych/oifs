//! High-performance EDA columnar numeric container layered over OIFS.
//!
//! Stores multi-column numeric tables (waveforms, timing/parasitic vectors, sparse
//! coordinate arrays) in an immutable self-describing `"OICOL1\0\0"` format on top of
//! OIFS files:
//!
//! ```text
//! +-------------------------------------------------------------------+
//! | Header (32 B): magic, version, row_group_rows, cols, rgs, crc32c  |
//! +-------------------------------------------------------------------+
//! | RowGroup 0: Col 0 chunk | Col 1 chunk | ... | Col C-1 chunk        |
//! | RowGroup 1: Col 0 chunk | Col 1 chunk | ... | Col C-1 chunk        |
//! | ...                                                               |
//! +-------------------------------------------------------------------+
//! | Metadata: total_rows, schema, rg row counts, 48B chunk metas      |
//! +-------------------------------------------------------------------+
//! | Footer (20 B): meta_offset, meta_len, meta_crc32c, footer_crc32c  |
//! +-------------------------------------------------------------------+
//! ```
//!
//! Each chunk applies SIMD pre-compression filters ([`FilterConfig`]) + Zstandard via
//! the pooled [`crate::zstd_pool`] workers and is protected by an independent CRC32C.
//! Each chunk also records a NaN-safe [`ZoneMap`] (`min`/`max`, `-0.0` normalized to
//! `+0.0`, separate `has_nan` bit) so [`ColumnReader::query`] skips non-matching row
//! groups via zone maps and performs late materialization (decoding predicate columns
//! before fetching projected columns) over a single pinned [`crate::ReadSession`] and
//! [`crate::FileReadHandle`].

use std::fmt;

use crate::disk::{CompressionMode, DiskManager, DiskManagerError, FileReadHandle};
use crate::filters::FilterConfig;
use crate::journal::crc32c;

/// File header magic identifying OIFS v1 columnar numeric containers (`"OICOL1\0\0"`).
pub const COLUMNAR_MAGIC: [u8; 8] = *b"OICOL1\0\0";
/// Current wire format version.
pub const COLUMNAR_VERSION: u32 = 1;
/// Fixed header size in bytes.
pub const COLUMNAR_HEADER_SIZE: usize = 32;
/// Fixed footer size in bytes.
pub const COLUMNAR_FOOTER_SIZE: usize = 20;
/// Fixed per-chunk metadata entry size in bytes.
pub const COLUMNAR_CHUNK_META_SIZE: usize = 48;
/// Default rows per row group when callers pass `0` or use defaults.
pub const DEFAULT_ROW_GROUP_ROWS: usize = 65_536;

const MAX_COLUMNAR_COLS: usize = 4096;
const MAX_COLUMNAR_NAME_BYTES: usize = 4096;
const MAX_COLUMNAR_META_BYTES: usize = 128 * 1024 * 1024;
const MAX_COLUMNAR_CHUNK_BYTES: usize = 256 * 1024 * 1024;

const CHUNK_FLAG_ZSTD: u8 = 1 << 0;
const ZM_FLAG_HAS_NON_NAN: u8 = 1 << 0;
const ZM_FLAG_HAS_NAN: u8 = 1 << 1;

const FILTER_FLAG_DELTA: u8 = 1 << 0;
const FILTER_FLAG_SHUFFLE: u8 = 1 << 1;
const FILTER_FLAG_BITSHUFFLE: u8 = 1 << 2;

/// Numeric element types supported by the columnar container.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnType {
    I64 = 0,
    U64 = 1,
    I32 = 2,
    U32 = 3,
    F32 = 4,
    F64 = 5,
}

impl ColumnType {
    /// Decodes a wire type tag.
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::I64),
            1 => Some(Self::U64),
            2 => Some(Self::I32),
            3 => Some(Self::U32),
            4 => Some(Self::F32),
            5 => Some(Self::F64),
            _ => None,
        }
    }

    /// Element byte width (`4` or `8`).
    #[inline]
    pub const fn elem_size(self) -> u8 {
        match self {
            Self::I64 | Self::U64 | Self::F64 => 8,
            Self::I32 | Self::U32 | Self::F32 => 4,
        }
    }
}

/// Per-column filter + compression encoding configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnEncoding {
    pub filter: FilterConfig,
    /// Zstandard compression level (`<= 0` disables Zstd).
    pub zstd_level: i32,
}

impl ColumnEncoding {
    /// Default EDA waveform encoding: Delta + ByteShuffle for integers, ByteShuffle for floats.
    pub fn default_for(dtype: ColumnType) -> Self {
        let ts = dtype.elem_size();
        let filter = match dtype {
            ColumnType::I64 | ColumnType::U64 | ColumnType::I32 | ColumnType::U32 => {
                FilterConfig::numeric(ts)
            }
            ColumnType::F32 | ColumnType::F64 => FilterConfig::shuffle_only(ts),
        };
        Self {
            filter,
            zstd_level: 3,
        }
    }

    /// Unfiltered, uncompressed encoding.
    pub fn none() -> Self {
        Self {
            filter: FilterConfig::none(),
            zstd_level: 0,
        }
    }

    /// BitShuffle + Zstd encoding suited to dense bitfields or sorted telemetry.
    pub fn bitshuffle(dtype: ColumnType, level: i32) -> Self {
        Self {
            filter: FilterConfig::bitshuffle_only(dtype.elem_size()),
            zstd_level: level,
        }
    }
}

/// Column schema descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSpec {
    pub name: String,
    pub dtype: ColumnType,
    pub encoding: ColumnEncoding,
}

impl ColumnSpec {
    /// Creates a descriptor using [`ColumnEncoding::default_for`].
    pub fn new(name: impl Into<String>, dtype: ColumnType) -> Self {
        Self {
            name: name.into(),
            dtype,
            encoding: ColumnEncoding::default_for(dtype),
        }
    }

    /// Overrides the column encoding.
    pub fn with_encoding(mut self, encoding: ColumnEncoding) -> Self {
        self.encoding = encoding;
        self
    }
}

/// Owned typed vector of values for one column or chunk.
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnData {
    I64(Vec<i64>),
    U64(Vec<u64>),
    I32(Vec<i32>),
    U32(Vec<u32>),
    F32(Vec<f32>),
    F64(Vec<f64>),
}

impl ColumnData {
    pub fn dtype(&self) -> ColumnType {
        match self {
            Self::I64(_) => ColumnType::I64,
            Self::U64(_) => ColumnType::U64,
            Self::I32(_) => ColumnType::I32,
            Self::U32(_) => ColumnType::U32,
            Self::F32(_) => ColumnType::F32,
            Self::F64(_) => ColumnType::F64,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::I64(v) => v.len(),
            Self::U64(v) => v.len(),
            Self::I32(v) => v.len(),
            Self::U32(v) => v.len(),
            Self::F32(v) => v.len(),
            Self::F64(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn new_empty(dtype: ColumnType) -> Self {
        match dtype {
            ColumnType::I64 => Self::I64(Vec::new()),
            ColumnType::U64 => Self::U64(Vec::new()),
            ColumnType::I32 => Self::I32(Vec::new()),
            ColumnType::U32 => Self::U32(Vec::new()),
            ColumnType::F32 => Self::F32(Vec::new()),
            ColumnType::F64 => Self::F64(Vec::new()),
        }
    }

    fn append_subslice(&mut self, other: &Self, start: usize, end: usize) -> Result<(), ColumnarError> {
        match (self, other) {
            (Self::I64(dst), Self::I64(src)) => dst.extend_from_slice(&src[start..end]),
            (Self::U64(dst), Self::U64(src)) => dst.extend_from_slice(&src[start..end]),
            (Self::I32(dst), Self::I32(src)) => dst.extend_from_slice(&src[start..end]),
            (Self::U32(dst), Self::U32(src)) => dst.extend_from_slice(&src[start..end]),
            (Self::F32(dst), Self::F32(src)) => dst.extend_from_slice(&src[start..end]),
            (Self::F64(dst), Self::F64(src)) => dst.extend_from_slice(&src[start..end]),
            _ => {
                return Err(ColumnarError::SchemaMismatch(
                    "Column type mismatch during chunk accumulation".to_string(),
                ));
            }
        }
        Ok(())
    }

    fn gather_indices(&mut self, src: &Self, indices: &[usize]) -> Result<(), ColumnarError> {
        match (self, src) {
            (Self::I64(dst), Self::I64(s)) => dst.extend(indices.iter().map(|&i| s[i])),
            (Self::U64(dst), Self::U64(s)) => dst.extend(indices.iter().map(|&i| s[i])),
            (Self::I32(dst), Self::I32(s)) => dst.extend(indices.iter().map(|&i| s[i])),
            (Self::U32(dst), Self::U32(s)) => dst.extend(indices.iter().map(|&i| s[i])),
            (Self::F32(dst), Self::F32(s)) => dst.extend(indices.iter().map(|&i| s[i])),
            (Self::F64(dst), Self::F64(s)) => dst.extend(indices.iter().map(|&i| s[i])),
            _ => {
                return Err(ColumnarError::SchemaMismatch(
                    "Column type mismatch during projection gather".to_string(),
                ));
            }
        }
        Ok(())
    }

    fn to_le_bytes_slice(&self, start: usize, end: usize) -> Vec<u8> {
        let elem = self.dtype().elem_size() as usize;
        let mut out = Vec::with_capacity((end - start) * elem);
        match self {
            Self::I64(v) => {
                for &x in &v[start..end] {
                    out.extend_from_slice(&x.to_le_bytes());
                }
            }
            Self::U64(v) => {
                for &x in &v[start..end] {
                    out.extend_from_slice(&x.to_le_bytes());
                }
            }
            Self::I32(v) => {
                for &x in &v[start..end] {
                    out.extend_from_slice(&x.to_le_bytes());
                }
            }
            Self::U32(v) => {
                for &x in &v[start..end] {
                    out.extend_from_slice(&x.to_le_bytes());
                }
            }
            Self::F32(v) => {
                for &x in &v[start..end] {
                    out.extend_from_slice(&x.to_le_bytes());
                }
            }
            Self::F64(v) => {
                for &x in &v[start..end] {
                    out.extend_from_slice(&x.to_le_bytes());
                }
            }
        }
        out
    }

    fn from_le_bytes(dtype: ColumnType, bytes: &[u8]) -> Result<Self, ColumnarError> {
        let elem = dtype.elem_size() as usize;
        if !bytes.len().is_multiple_of(elem) {
            return Err(ColumnarError::InvalidFormat(format!(
                "Chunk byte length {} is not aligned to {elem}-byte element size",
                bytes.len()
            )));
        }
        let n = bytes.len() / elem;
        match dtype {
            ColumnType::I64 => {
                let mut v = Vec::with_capacity(n);
                for c in bytes.as_chunks::<8>().0 {
                    v.push(i64::from_le_bytes(*c));
                }
                Ok(Self::I64(v))
            }
            ColumnType::U64 => {
                let mut v = Vec::with_capacity(n);
                for c in bytes.as_chunks::<8>().0 {
                    v.push(u64::from_le_bytes(*c));
                }
                Ok(Self::U64(v))
            }
            ColumnType::I32 => {
                let mut v = Vec::with_capacity(n);
                for c in bytes.as_chunks::<4>().0 {
                    v.push(i32::from_le_bytes(*c));
                }
                Ok(Self::I32(v))
            }
            ColumnType::U32 => {
                let mut v = Vec::with_capacity(n);
                for c in bytes.as_chunks::<4>().0 {
                    v.push(u32::from_le_bytes(*c));
                }
                Ok(Self::U32(v))
            }
            ColumnType::F32 => {
                let mut v = Vec::with_capacity(n);
                for c in bytes.as_chunks::<4>().0 {
                    v.push(f32::from_le_bytes(*c));
                }
                Ok(Self::F32(v))
            }
            ColumnType::F64 => {
                let mut v = Vec::with_capacity(n);
                for c in bytes.as_chunks::<8>().0 {
                    v.push(f64::from_le_bytes(*c));
                }
                Ok(Self::F64(v))
            }
        }
    }

    fn compute_zone_map(&self, start: usize, end: usize) -> ZoneMap {
        match self {
            Self::I64(v) => ZoneMap::from_i64_slice(&v[start..end]),
            Self::U64(v) => ZoneMap::from_u64_slice(&v[start..end]),
            Self::I32(v) => ZoneMap::from_i32_slice(&v[start..end]),
            Self::U32(v) => ZoneMap::from_u32_slice(&v[start..end]),
            Self::F32(v) => ZoneMap::from_f32_slice(&v[start..end]),
            Self::F64(v) => ZoneMap::from_f64_slice(&v[start..end]),
        }
    }
}

/// Borrowed typed slice for appending batches into [`ColumnWriter`].
#[derive(Debug, Clone, Copy)]
pub enum ColumnSlice<'a> {
    I64(&'a [i64]),
    U64(&'a [u64]),
    I32(&'a [i32]),
    U32(&'a [u32]),
    F32(&'a [f32]),
    F64(&'a [f64]),
}

impl<'a> ColumnSlice<'a> {
    pub fn dtype(&self) -> ColumnType {
        match self {
            Self::I64(_) => ColumnType::I64,
            Self::U64(_) => ColumnType::U64,
            Self::I32(_) => ColumnType::I32,
            Self::U32(_) => ColumnType::U32,
            Self::F32(_) => ColumnType::F32,
            Self::F64(_) => ColumnType::F64,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::I64(s) => s.len(),
            Self::U64(s) => s.len(),
            Self::I32(s) => s.len(),
            Self::U32(s) => s.len(),
            Self::F32(s) => s.len(),
            Self::F64(s) => s.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn append_to(&self, dst: &mut ColumnData) -> Result<(), ColumnarError> {
        match (self, dst) {
            (Self::I64(s), ColumnData::I64(d)) => d.extend_from_slice(s),
            (Self::U64(s), ColumnData::U64(d)) => d.extend_from_slice(s),
            (Self::I32(s), ColumnData::I32(d)) => d.extend_from_slice(s),
            (Self::U32(s), ColumnData::U32(d)) => d.extend_from_slice(s),
            (Self::F32(s), ColumnData::F32(d)) => d.extend_from_slice(s),
            (Self::F64(s), ColumnData::F64(d)) => d.extend_from_slice(s),
            _ => {
                return Err(ColumnarError::SchemaMismatch(
                    "Batch column type does not match writer schema".to_string(),
                ));
            }
        }
        Ok(())
    }
}

/// Scalar literal used in [`ScalarPred`] and [`RowPredicate`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScalarValue {
    I64(i64),
    U64(u64),
    I32(i32),
    U32(u32),
    F32(f32),
    F64(f64),
}

impl ScalarValue {
    #[inline]
    pub const fn dtype(self) -> ColumnType {
        match self {
            Self::I64(_) => ColumnType::I64,
            Self::U64(_) => ColumnType::U64,
            Self::I32(_) => ColumnType::I32,
            Self::U32(_) => ColumnType::U32,
            Self::F32(_) => ColumnType::F32,
            Self::F64(_) => ColumnType::F64,
        }
    }
}

/// Comparison predicate over a single column value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScalarPred {
    Eq(ScalarValue),
    Gt(ScalarValue),
    Ge(ScalarValue),
    Lt(ScalarValue),
    Le(ScalarValue),
    Between(ScalarValue, ScalarValue),
}

/// Row-level predicate tree supporting conjunctions and disjunctions across columns.
#[derive(Debug, Clone, PartialEq)]
pub enum RowPredicate {
    Col {
        col_idx: usize,
        pred: ScalarPred,
    },
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
}

impl RowPredicate {
    #[inline]
    pub fn col(col_idx: usize, pred: ScalarPred) -> Self {
        Self::Col { col_idx, pred }
    }

    #[inline]
    pub fn and(lhs: Self, rhs: Self) -> Self {
        Self::And(Box::new(lhs), Box::new(rhs))
    }

    #[inline]
    pub fn or(lhs: Self, rhs: Self) -> Self {
        Self::Or(Box::new(lhs), Box::new(rhs))
    }

    fn collect_columns(&self, out: &mut Vec<usize>) {
        match self {
            Self::Col { col_idx, .. } => {
                if !out.contains(col_idx) {
                    out.push(*col_idx);
                }
            }
            Self::And(a, b) | Self::Or(a, b) => {
                a.collect_columns(out);
                b.collect_columns(out);
            }
        }
    }

    fn validate_against(&self, schema: &[ColumnSpec]) -> Result<(), ColumnarError> {
        match self {
            Self::Col { col_idx, pred } => {
                let spec = schema.get(*col_idx).ok_or_else(|| {
                    ColumnarError::SchemaMismatch(format!(
                        "Predicate references unknown column index {col_idx} (num_columns={})",
                        schema.len()
                    ))
                })?;
                let ok = match *pred {
                    ScalarPred::Eq(v)
                    | ScalarPred::Gt(v)
                    | ScalarPred::Ge(v)
                    | ScalarPred::Lt(v)
                    | ScalarPred::Le(v) => v.dtype() == spec.dtype,
                    ScalarPred::Between(lo, hi) => {
                        lo.dtype() == spec.dtype && hi.dtype() == spec.dtype
                    }
                };
                if !ok {
                    return Err(ColumnarError::SchemaMismatch(format!(
                        "Predicate literal type mismatch for column '{}' ({:?})",
                        spec.name, spec.dtype
                    )));
                }
                Ok(())
            }
            Self::And(a, b) | Self::Or(a, b) => {
                a.validate_against(schema)?;
                b.validate_against(schema)
            }
        }
    }

    fn may_match_row_group(&self, metas: &[ColumnChunkMeta], schema: &[ColumnSpec]) -> bool {
        match self {
            Self::Col { col_idx, pred } => {
                metas[*col_idx].zone_map.may_match(schema[*col_idx].dtype, *pred)
            }
            Self::And(a, b) => a.may_match_row_group(metas, schema) && b.may_match_row_group(metas, schema),
            Self::Or(a, b) => a.may_match_row_group(metas, schema) || b.may_match_row_group(metas, schema),
        }
    }

    fn eval_row(&self, col_map: &[Option<&ColumnData>], row_idx: usize) -> bool {
        match self {
            Self::Col { col_idx, pred } => {
                let Some(col) = col_map[*col_idx] else {
                    return false;
                };
                eval_scalar_on_col(col, row_idx, *pred)
            }
            Self::And(a, b) => a.eval_row(col_map, row_idx) && b.eval_row(col_map, row_idx),
            Self::Or(a, b) => a.eval_row(col_map, row_idx) || b.eval_row(col_map, row_idx),
        }
    }
}

#[inline]
const fn norm_f32(x: f32) -> f32 {
    if x == 0.0 { 0.0 } else { x }
}

#[inline]
const fn norm_f64(x: f64) -> f64 {
    if x == 0.0 { 0.0 } else { x }
}

#[inline]
fn eval_i64(v: i64, pred: ScalarPred) -> bool {
    match pred {
        ScalarPred::Eq(ScalarValue::I64(p)) => v == p,
        ScalarPred::Gt(ScalarValue::I64(p)) => v > p,
        ScalarPred::Ge(ScalarValue::I64(p)) => v >= p,
        ScalarPred::Lt(ScalarValue::I64(p)) => v < p,
        ScalarPred::Le(ScalarValue::I64(p)) => v <= p,
        ScalarPred::Between(ScalarValue::I64(lo), ScalarValue::I64(hi)) => lo <= v && v <= hi,
        _ => false,
    }
}

#[inline]
fn eval_u64(v: u64, pred: ScalarPred) -> bool {
    match pred {
        ScalarPred::Eq(ScalarValue::U64(p)) => v == p,
        ScalarPred::Gt(ScalarValue::U64(p)) => v > p,
        ScalarPred::Ge(ScalarValue::U64(p)) => v >= p,
        ScalarPred::Lt(ScalarValue::U64(p)) => v < p,
        ScalarPred::Le(ScalarValue::U64(p)) => v <= p,
        ScalarPred::Between(ScalarValue::U64(lo), ScalarValue::U64(hi)) => lo <= v && v <= hi,
        _ => false,
    }
}

#[inline]
fn eval_i32(v: i32, pred: ScalarPred) -> bool {
    match pred {
        ScalarPred::Eq(ScalarValue::I32(p)) => v == p,
        ScalarPred::Gt(ScalarValue::I32(p)) => v > p,
        ScalarPred::Ge(ScalarValue::I32(p)) => v >= p,
        ScalarPred::Lt(ScalarValue::I32(p)) => v < p,
        ScalarPred::Le(ScalarValue::I32(p)) => v <= p,
        ScalarPred::Between(ScalarValue::I32(lo), ScalarValue::I32(hi)) => lo <= v && v <= hi,
        _ => false,
    }
}

#[inline]
fn eval_u32(v: u32, pred: ScalarPred) -> bool {
    match pred {
        ScalarPred::Eq(ScalarValue::U32(p)) => v == p,
        ScalarPred::Gt(ScalarValue::U32(p)) => v > p,
        ScalarPred::Ge(ScalarValue::U32(p)) => v >= p,
        ScalarPred::Lt(ScalarValue::U32(p)) => v < p,
        ScalarPred::Le(ScalarValue::U32(p)) => v <= p,
        ScalarPred::Between(ScalarValue::U32(lo), ScalarValue::U32(hi)) => lo <= v && v <= hi,
        _ => false,
    }
}

#[inline]
fn eval_f32(v: f32, pred: ScalarPred) -> bool {
    match pred {
        ScalarPred::Eq(ScalarValue::F32(p)) => v == p,
        ScalarPred::Gt(ScalarValue::F32(p)) => v > p,
        ScalarPred::Ge(ScalarValue::F32(p)) => v >= p,
        ScalarPred::Lt(ScalarValue::F32(p)) => v < p,
        ScalarPred::Le(ScalarValue::F32(p)) => v <= p,
        ScalarPred::Between(ScalarValue::F32(lo), ScalarValue::F32(hi)) => lo <= v && v <= hi,
        _ => false,
    }
}

#[inline]
fn eval_f64(v: f64, pred: ScalarPred) -> bool {
    match pred {
        ScalarPred::Eq(ScalarValue::F64(p)) => v == p,
        ScalarPred::Gt(ScalarValue::F64(p)) => v > p,
        ScalarPred::Ge(ScalarValue::F64(p)) => v >= p,
        ScalarPred::Lt(ScalarValue::F64(p)) => v < p,
        ScalarPred::Le(ScalarValue::F64(p)) => v <= p,
        ScalarPred::Between(ScalarValue::F64(lo), ScalarValue::F64(hi)) => lo <= v && v <= hi,
        _ => false,
    }
}

#[inline]
fn eval_scalar_on_col(col: &ColumnData, row_idx: usize, pred: ScalarPred) -> bool {
    match col {
        ColumnData::I64(v) => eval_i64(v[row_idx], pred),
        ColumnData::U64(v) => eval_u64(v[row_idx], pred),
        ColumnData::I32(v) => eval_i32(v[row_idx], pred),
        ColumnData::U32(v) => eval_u32(v[row_idx], pred),
        ColumnData::F32(v) => eval_f32(v[row_idx], pred),
        ColumnData::F64(v) => eval_f64(v[row_idx], pred),
    }
}

/// Per-chunk min/max summary supporting NaN-safe pruning without false negatives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoneMap {
    pub has_non_nan: bool,
    pub has_nan: bool,
    pub min_bits: u64,
    pub max_bits: u64,
}

impl ZoneMap {
    pub const EMPTY: Self = Self {
        has_non_nan: false,
        has_nan: false,
        min_bits: 0,
        max_bits: 0,
    };

    pub fn from_i64_slice(vals: &[i64]) -> Self {
        let Some((&first, rest)) = vals.split_first() else {
            return Self::EMPTY;
        };
        let mut lo = first;
        let mut hi = first;
        for &v in rest {
            if v < lo {
                lo = v;
            }
            if v > hi {
                hi = v;
            }
        }
        Self {
            has_non_nan: true,
            has_nan: false,
            min_bits: lo as u64,
            max_bits: hi as u64,
        }
    }

    pub fn from_u64_slice(vals: &[u64]) -> Self {
        let Some((&first, rest)) = vals.split_first() else {
            return Self::EMPTY;
        };
        let mut lo = first;
        let mut hi = first;
        for &v in rest {
            if v < lo {
                lo = v;
            }
            if v > hi {
                hi = v;
            }
        }
        Self {
            has_non_nan: true,
            has_nan: false,
            min_bits: lo,
            max_bits: hi,
        }
    }

    pub fn from_i32_slice(vals: &[i32]) -> Self {
        let Some((&first, rest)) = vals.split_first() else {
            return Self::EMPTY;
        };
        let mut lo = first;
        let mut hi = first;
        for &v in rest {
            if v < lo {
                lo = v;
            }
            if v > hi {
                hi = v;
            }
        }
        Self {
            has_non_nan: true,
            has_nan: false,
            min_bits: (lo as i64) as u64,
            max_bits: (hi as i64) as u64,
        }
    }

    pub fn from_u32_slice(vals: &[u32]) -> Self {
        let Some((&first, rest)) = vals.split_first() else {
            return Self::EMPTY;
        };
        let mut lo = first;
        let mut hi = first;
        for &v in rest {
            if v < lo {
                lo = v;
            }
            if v > hi {
                hi = v;
            }
        }
        Self {
            has_non_nan: true,
            has_nan: false,
            min_bits: lo as u64,
            max_bits: hi as u64,
        }
    }

    pub fn from_f32_slice(vals: &[f32]) -> Self {
        let mut has_non_nan = false;
        let mut has_nan = false;
        let mut lo = 0.0f32;
        let mut hi = 0.0f32;
        for &raw in vals {
            if raw.is_nan() {
                has_nan = true;
                continue;
            }
            let v = norm_f32(raw);
            if !has_non_nan {
                lo = v;
                hi = v;
                has_non_nan = true;
            } else {
                if v < lo {
                    lo = v;
                }
                if v > hi {
                    hi = v;
                }
            }
        }
        Self {
            has_non_nan,
            has_nan,
            min_bits: if has_non_nan { lo.to_bits() as u64 } else { 0 },
            max_bits: if has_non_nan { hi.to_bits() as u64 } else { 0 },
        }
    }

    pub fn from_f64_slice(vals: &[f64]) -> Self {
        let mut has_non_nan = false;
        let mut has_nan = false;
        let mut lo = 0.0f64;
        let mut hi = 0.0f64;
        for &raw in vals {
            if raw.is_nan() {
                has_nan = true;
                continue;
            }
            let v = norm_f64(raw);
            if !has_non_nan {
                lo = v;
                hi = v;
                has_non_nan = true;
            } else {
                if v < lo {
                    lo = v;
                }
                if v > hi {
                    hi = v;
                }
            }
        }
        Self {
            has_non_nan,
            has_nan,
            min_bits: if has_non_nan { lo.to_bits() } else { 0 },
            max_bits: if has_non_nan { hi.to_bits() } else { 0 },
        }
    }

    /// Returns `true` if any element in the summarized chunk could satisfy `pred`.
    /// Guaranteed sound (zero false negatives) for all integer and IEEE-754 float values
    /// including `-0.0`, `±Inf`, and `NaN`.
    #[inline]
    pub fn may_match(&self, dtype: ColumnType, pred: ScalarPred) -> bool {
        if !self.has_non_nan {
            return false;
        }
        match dtype {
            ColumnType::I64 => {
                let min = self.min_bits as i64;
                let max = self.max_bits as i64;
                match pred {
                    ScalarPred::Eq(ScalarValue::I64(p)) => min <= p && p <= max,
                    ScalarPred::Gt(ScalarValue::I64(p)) => max > p,
                    ScalarPred::Ge(ScalarValue::I64(p)) => max >= p,
                    ScalarPred::Lt(ScalarValue::I64(p)) => min < p,
                    ScalarPred::Le(ScalarValue::I64(p)) => min <= p,
                    ScalarPred::Between(ScalarValue::I64(lo), ScalarValue::I64(hi)) => {
                        lo <= hi && max >= lo && min <= hi
                    }
                    _ => false,
                }
            }
            ColumnType::U64 => {
                let min = self.min_bits;
                let max = self.max_bits;
                match pred {
                    ScalarPred::Eq(ScalarValue::U64(p)) => min <= p && p <= max,
                    ScalarPred::Gt(ScalarValue::U64(p)) => max > p,
                    ScalarPred::Ge(ScalarValue::U64(p)) => max >= p,
                    ScalarPred::Lt(ScalarValue::U64(p)) => min < p,
                    ScalarPred::Le(ScalarValue::U64(p)) => min <= p,
                    ScalarPred::Between(ScalarValue::U64(lo), ScalarValue::U64(hi)) => {
                        lo <= hi && max >= lo && min <= hi
                    }
                    _ => false,
                }
            }
            ColumnType::I32 => {
                let min = (self.min_bits as i64) as i32;
                let max = (self.max_bits as i64) as i32;
                match pred {
                    ScalarPred::Eq(ScalarValue::I32(p)) => min <= p && p <= max,
                    ScalarPred::Gt(ScalarValue::I32(p)) => max > p,
                    ScalarPred::Ge(ScalarValue::I32(p)) => max >= p,
                    ScalarPred::Lt(ScalarValue::I32(p)) => min < p,
                    ScalarPred::Le(ScalarValue::I32(p)) => min <= p,
                    ScalarPred::Between(ScalarValue::I32(lo), ScalarValue::I32(hi)) => {
                        lo <= hi && max >= lo && min <= hi
                    }
                    _ => false,
                }
            }
            ColumnType::U32 => {
                let min = self.min_bits as u32;
                let max = self.max_bits as u32;
                match pred {
                    ScalarPred::Eq(ScalarValue::U32(p)) => min <= p && p <= max,
                    ScalarPred::Gt(ScalarValue::U32(p)) => max > p,
                    ScalarPred::Ge(ScalarValue::U32(p)) => max >= p,
                    ScalarPred::Lt(ScalarValue::U32(p)) => min < p,
                    ScalarPred::Le(ScalarValue::U32(p)) => min <= p,
                    ScalarPred::Between(ScalarValue::U32(lo), ScalarValue::U32(hi)) => {
                        lo <= hi && max >= lo && min <= hi
                    }
                    _ => false,
                }
            }
            ColumnType::F32 => {
                let min = f32::from_bits(self.min_bits as u32);
                let max = f32::from_bits(self.max_bits as u32);
                if min.is_nan() || max.is_nan() {
                    return true;
                }
                match pred {
                    ScalarPred::Eq(ScalarValue::F32(p)) => {
                        if p.is_nan() {
                            return false;
                        }
                        let vp = norm_f32(p);
                        min <= vp && vp <= max
                    }
                    ScalarPred::Gt(ScalarValue::F32(p)) => !p.is_nan() && max > norm_f32(p),
                    ScalarPred::Ge(ScalarValue::F32(p)) => !p.is_nan() && max >= norm_f32(p),
                    ScalarPred::Lt(ScalarValue::F32(p)) => !p.is_nan() && min < norm_f32(p),
                    ScalarPred::Le(ScalarValue::F32(p)) => !p.is_nan() && min <= norm_f32(p),
                    ScalarPred::Between(ScalarValue::F32(lo), ScalarValue::F32(hi)) => {
                        if lo.is_nan() || hi.is_nan() {
                            return false;
                        }
                        let vlo = norm_f32(lo);
                        let vhi = norm_f32(hi);
                        vlo <= vhi && max >= vlo && min <= vhi
                    }
                    _ => false,
                }
            }
            ColumnType::F64 => {
                let min = f64::from_bits(self.min_bits);
                let max = f64::from_bits(self.max_bits);
                if min.is_nan() || max.is_nan() {
                    return true;
                }
                match pred {
                    ScalarPred::Eq(ScalarValue::F64(p)) => {
                        if p.is_nan() {
                            return false;
                        }
                        let vp = norm_f64(p);
                        min <= vp && vp <= max
                    }
                    ScalarPred::Gt(ScalarValue::F64(p)) => !p.is_nan() && max > norm_f64(p),
                    ScalarPred::Ge(ScalarValue::F64(p)) => !p.is_nan() && max >= norm_f64(p),
                    ScalarPred::Lt(ScalarValue::F64(p)) => !p.is_nan() && min < norm_f64(p),
                    ScalarPred::Le(ScalarValue::F64(p)) => !p.is_nan() && min <= norm_f64(p),
                    ScalarPred::Between(ScalarValue::F64(lo), ScalarValue::F64(hi)) => {
                        if lo.is_nan() || hi.is_nan() {
                            return false;
                        }
                        let vlo = norm_f64(lo);
                        let vhi = norm_f64(hi);
                        vlo <= vhi && max >= vlo && min <= vhi
                    }
                    _ => false,
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
enum HeaderFooterErr {
    FileTooSmall,
    InvalidMagic,
    CorruptHeaderChecksum,
    UnsupportedVersion,
    InvalidGeometry,
    ChunkCountOverflow,
    CorruptFooterChecksum,
    MetaOverlapsHeader,
    MetaTooLarge,
    MetaOverflow,
    MetaEndMismatch,
}

impl HeaderFooterErr {
    #[cold]
    fn into_columnar_error(self) -> ColumnarError {
        match self {
            Self::FileTooSmall => {
                ColumnarError::InvalidFormat("Columnar file smaller than header + footer".into())
            }
            Self::InvalidMagic => ColumnarError::InvalidFormat("Invalid columnar magic header".into()),
            Self::CorruptHeaderChecksum => {
                ColumnarError::CorruptChecksum("Columnar header CRC32C mismatch".into())
            }
            Self::UnsupportedVersion => {
                ColumnarError::InvalidFormat("Unsupported columnar format version".into())
            }
            Self::InvalidGeometry => {
                ColumnarError::InvalidFormat("Invalid columnar geometry in header".into())
            }
            Self::ChunkCountOverflow => ColumnarError::InvalidFormat(
                "Columnar chunk metadata count exceeds file size".into(),
            ),
            Self::CorruptFooterChecksum => {
                ColumnarError::CorruptChecksum("Columnar footer CRC32C mismatch".into())
            }
            Self::MetaOverlapsHeader => {
                ColumnarError::InvalidFormat("Columnar metadata overlaps header".into())
            }
            Self::MetaTooLarge => {
                ColumnarError::InvalidFormat("Columnar metadata exceeds maximum size bound".into())
            }
            Self::MetaOverflow => {
                ColumnarError::InvalidFormat("Columnar metadata offset + length overflow".into())
            }
            Self::MetaEndMismatch => ColumnarError::InvalidFormat(
                "Columnar metadata does not end cleanly before footer".into(),
            ),
        }
    }
}

/// Decoded 32-byte container header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct ColumnarHeader {
    pub version: u32,
    pub row_group_rows: u32,
    pub num_columns: u32,
    pub num_row_groups: u32,
    pub flags: u32,
    pub header_crc32c: u32,
}

impl ColumnarHeader {
    pub fn encode(&self) -> [u8; COLUMNAR_HEADER_SIZE] {
        let mut buf = [0u8; COLUMNAR_HEADER_SIZE];
        buf[0..8].copy_from_slice(&COLUMNAR_MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12..16].copy_from_slice(&self.row_group_rows.to_le_bytes());
        buf[16..20].copy_from_slice(&self.num_columns.to_le_bytes());
        buf[20..24].copy_from_slice(&self.num_row_groups.to_le_bytes());
        buf[24..28].copy_from_slice(&self.flags.to_le_bytes());
        let crc = crc32c(&buf[0..28]);
        buf[28..32].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    #[cfg_attr(
        kani,
        kani::ensures(|res: &Result<Self, HeaderFooterErr>| match *res {
            Ok(h) => {
                h.version == COLUMNAR_VERSION
                    && h.row_group_rows > 0
                    && h.num_columns > 0
                    && (h.num_columns as usize) <= MAX_COLUMNAR_COLS
                    && file_size >= (COLUMNAR_HEADER_SIZE + COLUMNAR_FOOTER_SIZE) as u64
            }
            Err(_) => true,
        })
    )]
    #[inline]
    fn decode_raw(raw: &[u8; COLUMNAR_HEADER_SIZE], file_size: u64) -> Result<Self, HeaderFooterErr> {
        if file_size < (COLUMNAR_HEADER_SIZE + COLUMNAR_FOOTER_SIZE) as u64 {
            return Err(HeaderFooterErr::FileTooSmall);
        }
        if raw[0..8] != COLUMNAR_MAGIC {
            return Err(HeaderFooterErr::InvalidMagic);
        }
        let expected_crc = u32::from_le_bytes(raw[28..32].try_into().unwrap());
        let actual_crc = crc32c(&raw[0..28]);
        if actual_crc != expected_crc {
            return Err(HeaderFooterErr::CorruptHeaderChecksum);
        }
        let version = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        if version != COLUMNAR_VERSION {
            return Err(HeaderFooterErr::UnsupportedVersion);
        }
        let row_group_rows = u32::from_le_bytes(raw[12..16].try_into().unwrap());
        let num_columns = u32::from_le_bytes(raw[16..20].try_into().unwrap());
        let num_row_groups = u32::from_le_bytes(raw[20..24].try_into().unwrap());
        let flags = u32::from_le_bytes(raw[24..28].try_into().unwrap());

        if row_group_rows == 0 || num_columns == 0 || (num_columns as usize) > MAX_COLUMNAR_COLS {
            return Err(HeaderFooterErr::InvalidGeometry);
        }
        let chunk_count = (num_columns as u64).checked_mul(num_row_groups as u64);
        let chunk_meta_bytes =
            chunk_count.and_then(|c| c.checked_mul(COLUMNAR_CHUNK_META_SIZE as u64));
        if chunk_meta_bytes.is_none_or(|b| b > file_size) {
            return Err(HeaderFooterErr::ChunkCountOverflow);
        }
        Ok(Self {
            version,
            row_group_rows,
            num_columns,
            num_row_groups,
            flags,
            header_crc32c: expected_crc,
        })
    }

    pub fn decode(raw: &[u8; COLUMNAR_HEADER_SIZE], file_size: u64) -> Result<Self, ColumnarError> {
        Self::decode_raw(raw, file_size).map_err(HeaderFooterErr::into_columnar_error)
    }
}

/// Decoded 20-byte container footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct ColumnarFooter {
    pub meta_offset: u64,
    pub meta_len: u32,
    pub meta_crc32c: u32,
    pub footer_crc32c: u32,
}

impl ColumnarFooter {
    pub fn encode(&self) -> [u8; COLUMNAR_FOOTER_SIZE] {
        let mut buf = [0u8; COLUMNAR_FOOTER_SIZE];
        buf[0..8].copy_from_slice(&self.meta_offset.to_le_bytes());
        buf[8..12].copy_from_slice(&self.meta_len.to_le_bytes());
        buf[12..16].copy_from_slice(&self.meta_crc32c.to_le_bytes());
        let crc = crc32c(&buf[0..16]);
        buf[16..20].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    #[cfg_attr(
        kani,
        kani::ensures(|res: &Result<Self, HeaderFooterErr>| match *res {
            Ok(f) => {
                f.meta_offset >= COLUMNAR_HEADER_SIZE as u64
                    && (f.meta_len as usize) <= MAX_COLUMNAR_META_BYTES
                    && f.meta_offset
                        .checked_add(f.meta_len as u64)
                        .and_then(|x| x.checked_add(COLUMNAR_FOOTER_SIZE as u64))
                        == Some(file_size)
            }
            Err(_) => true,
        })
    )]
    #[inline]
    fn decode_raw(raw: &[u8; COLUMNAR_FOOTER_SIZE], file_size: u64) -> Result<Self, HeaderFooterErr> {
        if file_size < (COLUMNAR_HEADER_SIZE + COLUMNAR_FOOTER_SIZE) as u64 {
            return Err(HeaderFooterErr::FileTooSmall);
        }
        let expected_crc = u32::from_le_bytes(raw[16..20].try_into().unwrap());
        let actual_crc = crc32c(&raw[0..16]);
        if actual_crc != expected_crc {
            return Err(HeaderFooterErr::CorruptFooterChecksum);
        }
        let meta_offset = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let meta_len = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        let meta_crc32c = u32::from_le_bytes(raw[12..16].try_into().unwrap());

        if meta_offset < COLUMNAR_HEADER_SIZE as u64 {
            return Err(HeaderFooterErr::MetaOverlapsHeader);
        }
        if (meta_len as usize) > MAX_COLUMNAR_META_BYTES {
            return Err(HeaderFooterErr::MetaTooLarge);
        }
        let Some(footer_start) = meta_offset.checked_add(meta_len as u64) else {
            return Err(HeaderFooterErr::MetaOverflow);
        };
        if footer_start.checked_add(COLUMNAR_FOOTER_SIZE as u64) != Some(file_size) {
            return Err(HeaderFooterErr::MetaEndMismatch);
        }
        Ok(Self {
            meta_offset,
            meta_len,
            meta_crc32c,
            footer_crc32c: expected_crc,
        })
    }

    pub fn decode(raw: &[u8; COLUMNAR_FOOTER_SIZE], file_size: u64) -> Result<Self, ColumnarError> {
        Self::decode_raw(raw, file_size).map_err(HeaderFooterErr::into_columnar_error)
    }
}

/// On-disk metadata descriptor for a single `(row_group, column)` chunk (48 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnChunkMeta {
    pub offset: u64,
    pub compressed_len: u32,
    pub uncompressed_len: u32,
    pub payload_crc32c: u32,
    pub chunk_flags: u8,
    pub zone_map: ZoneMap,
}

impl ColumnChunkMeta {
    fn encode(&self) -> [u8; COLUMNAR_CHUNK_META_SIZE] {
        let mut buf = [0u8; COLUMNAR_CHUNK_META_SIZE];
        buf[0..8].copy_from_slice(&self.offset.to_le_bytes());
        buf[8..12].copy_from_slice(&self.compressed_len.to_le_bytes());
        buf[12..16].copy_from_slice(&self.uncompressed_len.to_le_bytes());
        buf[16..20].copy_from_slice(&self.payload_crc32c.to_le_bytes());
        buf[20] = self.chunk_flags;
        let mut zm_flags = 0u8;
        if self.zone_map.has_non_nan {
            zm_flags |= ZM_FLAG_HAS_NON_NAN;
        }
        if self.zone_map.has_nan {
            zm_flags |= ZM_FLAG_HAS_NAN;
        }
        buf[21] = zm_flags;
        buf[24..32].copy_from_slice(&self.zone_map.min_bits.to_le_bytes());
        buf[32..40].copy_from_slice(&self.zone_map.max_bits.to_le_bytes());
        buf
    }

    fn decode(raw: &[u8; COLUMNAR_CHUNK_META_SIZE]) -> Result<Self, ColumnarError> {
        let zm_flags = raw[21];
        Ok(Self {
            offset: u64::from_le_bytes(raw[0..8].try_into().unwrap()),
            compressed_len: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            uncompressed_len: u32::from_le_bytes(raw[12..16].try_into().unwrap()),
            payload_crc32c: u32::from_le_bytes(raw[16..20].try_into().unwrap()),
            chunk_flags: raw[20],
            zone_map: ZoneMap {
                has_non_nan: (zm_flags & ZM_FLAG_HAS_NON_NAN) != 0,
                has_nan: (zm_flags & ZM_FLAG_HAS_NAN) != 0,
                min_bits: u64::from_le_bytes(raw[24..32].try_into().unwrap()),
                max_bits: u64::from_le_bytes(raw[32..40].try_into().unwrap()),
            },
        })
    }
}

/// Errors returned by [`ColumnWriter`] and [`ColumnReader`].
#[derive(Debug)]
pub enum ColumnarError {
    Io(std::io::Error),
    Disk(DiskManagerError),
    InvalidFormat(String),
    CorruptChecksum(String),
    SchemaMismatch(String),
}

impl fmt::Display for ColumnarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Disk(e) => write!(f, "DiskManager error: {e}"),
            Self::InvalidFormat(m) => write!(f, "Invalid columnar format: {m}"),
            Self::CorruptChecksum(m) => write!(f, "Corrupt columnar checksum: {m}"),
            Self::SchemaMismatch(m) => write!(f, "Columnar schema mismatch: {m}"),
        }
    }
}

impl std::error::Error for ColumnarError {}

impl From<std::io::Error> for ColumnarError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<DiskManagerError> for ColumnarError {
    fn from(e: DiskManagerError) -> Self {
        Self::Disk(e)
    }
}

/// Statistics returned after persisting a columnar file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnWriteStats {
    pub total_rows: u64,
    pub num_columns: usize,
    pub num_row_groups: usize,
    pub uncompressed_payload_bytes: u64,
    pub encoded_file_bytes: u64,
}

/// Result returned by [`ColumnReader::query`].
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnQueryResult {
    pub columns: Vec<ColumnData>,
    pub row_count: usize,
    pub row_groups_scanned: usize,
    pub row_groups_skipped: usize,
    pub bytes_read: u64,
}

/// Builder / serializer for `"OICOL1\0\0"` numeric tables.
pub struct ColumnWriter {
    specs: Vec<ColumnSpec>,
    row_group_rows: usize,
    columns: Vec<ColumnData>,
    total_rows: u64,
}

impl ColumnWriter {
    /// Creates a new writer for `specs`. Passing `row_group_rows == 0` selects
    /// [`DEFAULT_ROW_GROUP_ROWS`] (`65_536`).
    pub fn new(specs: Vec<ColumnSpec>, row_group_rows: usize) -> Result<Self, ColumnarError> {
        if specs.is_empty() || specs.len() > MAX_COLUMNAR_COLS {
            return Err(ColumnarError::SchemaMismatch(format!(
                "Column count {} out of supported 1..={MAX_COLUMNAR_COLS} range",
                specs.len()
            )));
        }
        let mut seen = crate::FxHashSet::default();
        for spec in &specs {
            if spec.name.is_empty() || spec.name.len() > MAX_COLUMNAR_NAME_BYTES {
                return Err(ColumnarError::SchemaMismatch(format!(
                    "Invalid column name length for '{}'",
                    spec.name
                )));
            }
            if !seen.insert(spec.name.as_str()) {
                return Err(ColumnarError::SchemaMismatch(format!(
                    "Duplicate column name '{}'",
                    spec.name
                )));
            }
            if spec.encoding.filter.is_active()
                && spec.encoding.filter.typesize != spec.dtype.elem_size()
            {
                return Err(ColumnarError::SchemaMismatch(format!(
                    "Column '{}' filter typesize ({}) does not match dtype width ({})",
                    spec.name,
                    spec.encoding.filter.typesize,
                    spec.dtype.elem_size()
                )));
            }
        }
        let rg = if row_group_rows == 0 {
            DEFAULT_ROW_GROUP_ROWS
        } else {
            row_group_rows
        };
        let rg_u32 = u32::try_from(rg).map_err(|_| {
            ColumnarError::SchemaMismatch("row_group_rows exceeds u32::MAX".to_string())
        })?;
        let columns = specs.iter().map(|s| ColumnData::new_empty(s.dtype)).collect();
        Ok(Self {
            specs,
            row_group_rows: rg_u32 as usize,
            columns,
            total_rows: 0,
        })
    }

    /// Appends a batch of equal-length column slices matching the schema.
    pub fn append_batch(&mut self, batch: &[ColumnSlice<'_>]) -> Result<(), ColumnarError> {
        if batch.len() != self.specs.len() {
            return Err(ColumnarError::SchemaMismatch(format!(
                "Batch has {} columns, expected {}",
                batch.len(),
                self.specs.len()
            )));
        }
        let rows = batch[0].len();
        for (idx, (slice, spec)) in batch.iter().zip(&self.specs).enumerate() {
            if slice.dtype() != spec.dtype {
                return Err(ColumnarError::SchemaMismatch(format!(
                    "Column {idx} ('{}') expected {:?}, got {:?}",
                    spec.name,
                    spec.dtype,
                    slice.dtype()
                )));
            }
            if slice.len() != rows {
                return Err(ColumnarError::SchemaMismatch(format!(
                    "Column {idx} ('{}') has {} rows, expected {rows}",
                    spec.name,
                    slice.len()
                )));
            }
        }
        for (slice, col) in batch.iter().zip(&mut self.columns) {
            slice.append_to(col)?;
        }
        self.total_rows = self.total_rows.saturating_add(rows as u64);
        Ok(())
    }

    /// Compresses, checksums, and serializes the table into an `"OICOL1\0\0"` byte buffer.
    pub fn encode_to_vec(self) -> Result<(Vec<u8>, ColumnWriteStats), ColumnarError> {
        let num_cols = self.specs.len();
        let total_rows_usize = usize::try_from(self.total_rows).map_err(|_| {
            ColumnarError::InvalidFormat("Total row count overflows usize".to_string())
        })?;
        let num_row_groups = if total_rows_usize == 0 {
            0
        } else {
            total_rows_usize.div_ceil(self.row_group_rows)
        };
        let total_chunks = num_row_groups.saturating_mul(num_cols);

        struct ChunkJob {
            encoding: ColumnEncoding,
            raw_le: Vec<u8>,
            zone_map: ZoneMap,
        }

        struct EncodedChunk {
            bytes: Vec<u8>,
            uncompressed_len: u32,
            payload_crc32c: u32,
            chunk_flags: u8,
            zone_map: ZoneMap,
        }

        let mut rg_counts: Vec<u32> = Vec::with_capacity(num_row_groups);
        let mut jobs: Vec<ChunkJob> = Vec::with_capacity(total_chunks);
        let mut uncompressed_payload_bytes = 0u64;

        for rg in 0..num_row_groups {
            let start = rg * self.row_group_rows;
            let end = ((rg + 1) * self.row_group_rows).min(total_rows_usize);
            rg_counts.push((end - start) as u32);
            for c in 0..num_cols {
                let raw_le = self.columns[c].to_le_bytes_slice(start, end);
                uncompressed_payload_bytes += raw_le.len() as u64;
                let zone_map = self.columns[c].compute_zone_map(start, end);
                jobs.push(ChunkJob {
                    encoding: self.specs[c].encoding,
                    raw_le,
                    zone_map,
                });
            }
        }

        let encode_one = |job: &ChunkJob| -> Result<EncodedChunk, ColumnarError> {
            let uncompressed_len = u32::try_from(job.raw_le.len()).map_err(|_| {
                ColumnarError::InvalidFormat("Row group chunk exceeds 4 GiB".to_string())
            })?;
            let filtered = if job.encoding.filter.is_active() {
                job.encoding.filter.to_pipeline().apply(&job.raw_le)
            } else {
                job.raw_le.clone()
            };
            let (bytes, chunk_flags) = if job.encoding.zstd_level > 0 && !filtered.is_empty() {
                let compressed =
                    crate::zstd_pool::compress_frame(&filtered, job.encoding.zstd_level)?;
                if compressed.len() < filtered.len() {
                    (compressed, CHUNK_FLAG_ZSTD)
                } else {
                    (filtered, 0)
                }
            } else {
                (filtered, 0)
            };
            if bytes.len() > MAX_COLUMNAR_CHUNK_BYTES {
                return Err(ColumnarError::InvalidFormat(
                    "Encoded chunk exceeds maximum chunk size bound".to_string(),
                ));
            }
            let payload_crc32c = crc32c(&bytes);
            Ok(EncodedChunk {
                bytes,
                uncompressed_len,
                payload_crc32c,
                chunk_flags,
                zone_map: job.zone_map,
            })
        };

        let mut encoded_chunks: Vec<EncodedChunk> = Vec::with_capacity(total_chunks);
        if total_chunks >= 4 {
            let mut results: Vec<Option<Result<EncodedChunk, ColumnarError>>> =
                (0..total_chunks).map(|_| None).collect();
            let jobs_ref = &jobs;
            let results_ptr = results.as_mut_ptr() as usize;
            crate::zstd_pool::par_for_index(total_chunks, |idx| {
                let res = encode_one(&jobs_ref[idx]);
                // SAFETY: `par_for_index` guarantees unique `idx` per worker invocation across `0..total_chunks`.
                unsafe {
                    let slot = (results_ptr
                        as *mut Option<Result<EncodedChunk, ColumnarError>>)
                        .add(idx);
                    *slot = Some(res);
                }
            });
            for item in results {
                encoded_chunks.push(item.expect("all parallel chunk jobs completed")?);
            }
        } else {
            for job in &jobs {
                encoded_chunks.push(encode_one(job)?);
            }
        }

        let payload_bytes_total: usize = encoded_chunks.iter().map(|c| c.bytes.len()).sum();
        let mut out = Vec::with_capacity(
            COLUMNAR_HEADER_SIZE + payload_bytes_total + total_chunks * COLUMNAR_CHUNK_META_SIZE + 512,
        );
        let header = ColumnarHeader {
            version: COLUMNAR_VERSION,
            row_group_rows: self.row_group_rows as u32,
            num_columns: num_cols as u32,
            num_row_groups: num_row_groups as u32,
            flags: 0,
            header_crc32c: 0,
        };
        out.extend_from_slice(&header.encode());

        let mut chunk_metas: Vec<ColumnChunkMeta> = Vec::with_capacity(total_chunks);
        for chunk in encoded_chunks {
            let offset = out.len() as u64;
            let compressed_len = chunk.bytes.len() as u32;
            out.extend_from_slice(&chunk.bytes);
            chunk_metas.push(ColumnChunkMeta {
                offset,
                compressed_len,
                uncompressed_len: chunk.uncompressed_len,
                payload_crc32c: chunk.payload_crc32c,
                chunk_flags: chunk.chunk_flags,
                zone_map: chunk.zone_map,
            });
        }

        // Encode metadata section
        let meta_offset = out.len() as u64;
        let mut meta_buf: Vec<u8> = Vec::new();
        meta_buf.extend_from_slice(&self.total_rows.to_le_bytes());
        for spec in &self.specs {
            let name_bytes = spec.name.as_bytes();
            meta_buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            meta_buf.extend_from_slice(name_bytes);
            meta_buf.push(spec.dtype as u8);
            let mut fflags = 0u8;
            if spec.encoding.filter.delta {
                fflags |= FILTER_FLAG_DELTA;
            }
            if spec.encoding.filter.shuffle {
                fflags |= FILTER_FLAG_SHUFFLE;
            }
            if spec.encoding.filter.bitshuffle {
                fflags |= FILTER_FLAG_BITSHUFFLE;
            }
            meta_buf.push(fflags);
            let clamped_lvl = spec.encoding.zstd_level.clamp(i8::MIN as i32, i8::MAX as i32) as i8;
            meta_buf.push(clamped_lvl as u8);
            meta_buf.push(0);
        }
        for &cnt in &rg_counts {
            meta_buf.extend_from_slice(&cnt.to_le_bytes());
        }
        for cm in &chunk_metas {
            meta_buf.extend_from_slice(&cm.encode());
        }

        let meta_len = u32::try_from(meta_buf.len()).map_err(|_| {
            ColumnarError::InvalidFormat("Columnar metadata exceeds u32::MAX".to_string())
        })?;
        let meta_crc32c = crc32c(&meta_buf);
        out.extend_from_slice(&meta_buf);

        let footer = ColumnarFooter {
            meta_offset,
            meta_len,
            meta_crc32c,
            footer_crc32c: 0,
        };
        out.extend_from_slice(&footer.encode());

        let stats = ColumnWriteStats {
            total_rows: self.total_rows,
            num_columns: num_cols,
            num_row_groups,
            uncompressed_payload_bytes,
            encoded_file_bytes: out.len() as u64,
        };
        Ok((out, stats))
    }

    #[inline]
    fn disk_compression_mode(dm: &DiskManager) -> CompressionMode {
        if dm.is_encrypted() {
            CompressionMode::Seekable {
                chunk_size: 65_536,
                level: 1,
            }
        } else {
            CompressionMode::Never
        }
    }

    /// Serializes the columnar container into an existing OIFS file inode.
    pub fn write_to_file(
        self,
        dm: &DiskManager,
        inode_id: u64,
    ) -> Result<ColumnWriteStats, ColumnarError> {
        let mode = Self::disk_compression_mode(dm);
        let (bytes, stats) = self.encode_to_vec()?;
        dm.write_data_truncated(inode_id, &bytes, mode)?;
        Ok(stats)
    }

    /// Creates a new OIFS file under `parent_inode` and populates it with this columnar table.
    pub fn create_file(
        self,
        dm: &DiskManager,
        parent_inode: u64,
        name: &str,
    ) -> Result<(u64, ColumnWriteStats), ColumnarError> {
        let mode = Self::disk_compression_mode(dm);
        let (bytes, stats) = self.encode_to_vec()?;
        let inode_id = dm.create_file_with_data(parent_inode, name, &bytes, mode)?;
        Ok((inode_id, stats))
    }
}

/// Reader & predicate pushdown query engine for `"OICOL1\0\0"` files stored in OIFS.
#[derive(Debug, Clone)]
pub struct ColumnReader {
    inode_id: u64,
    file_size: u64,
    header: ColumnarHeader,
    total_rows: u64,
    specs: Vec<ColumnSpec>,
    row_group_counts: Vec<u32>,
    chunk_metas: Vec<ColumnChunkMeta>,
}

impl ColumnReader {
    /// Opens a columnar file, reading and validating only the header, footer, and metadata section.
    pub fn open(dm: &DiskManager, inode_id: u64) -> Result<Self, ColumnarError> {
        let session = dm.begin_read();
        let handle = session.open_file(inode_id)?;
        let file_size = handle.inode().logical_size();
        if file_size < (COLUMNAR_HEADER_SIZE + COLUMNAR_FOOTER_SIZE) as u64 {
            return Err(ColumnarError::InvalidFormat(
                "Columnar file truncated before header + footer".to_string(),
            ));
        }

        let mut hdr_raw = [0u8; COLUMNAR_HEADER_SIZE];
        let mut ftr_raw = [0u8; COLUMNAR_FOOTER_SIZE];
        let n_hdr = handle.read_at(0, &mut hdr_raw)?;
        if n_hdr != COLUMNAR_HEADER_SIZE {
            return Err(ColumnarError::InvalidFormat(
                "Short read reading columnar header".to_string(),
            ));
        }
        let n_ftr = handle.read_at(file_size - COLUMNAR_FOOTER_SIZE as u64, &mut ftr_raw)?;
        if n_ftr != COLUMNAR_FOOTER_SIZE {
            return Err(ColumnarError::InvalidFormat(
                "Short read reading columnar footer".to_string(),
            ));
        }

        let header = ColumnarHeader::decode(&hdr_raw, file_size)?;
        let footer = ColumnarFooter::decode(&ftr_raw, file_size)?;

        let meta_len = footer.meta_len as usize;
        let mut meta_buf = Vec::new();
        meta_buf
            .try_reserve_exact(meta_len)
            .map_err(|_| ColumnarError::InvalidFormat("Out of memory reading metadata".into()))?;
        meta_buf.resize(meta_len, 0);
        let n_meta = handle.read_at(footer.meta_offset, &mut meta_buf)?;
        if n_meta != meta_len {
            return Err(ColumnarError::InvalidFormat(
                "Short read reading columnar metadata".to_string(),
            ));
        }
        let actual_meta_crc = crc32c(&meta_buf);
        if actual_meta_crc != footer.meta_crc32c {
            return Err(ColumnarError::CorruptChecksum(format!(
                "Columnar metadata CRC32C mismatch (expected 0x{:08x}, got 0x{:08x})",
                footer.meta_crc32c, actual_meta_crc
            )));
        }

        let mut cur = 0usize;
        if meta_buf.len() < 8 {
            return Err(ColumnarError::InvalidFormat("Truncated columnar total_rows".into()));
        }
        let total_rows = u64::from_le_bytes(meta_buf[cur..cur + 8].try_into().unwrap());
        cur += 8;

        let num_cols = header.num_columns as usize;
        let num_rgs = header.num_row_groups as usize;
        let mut specs = Vec::with_capacity(num_cols);
        for _ in 0..num_cols {
            if cur + 2 > meta_buf.len() {
                return Err(ColumnarError::InvalidFormat("Truncated column name length".into()));
            }
            let name_len = u16::from_le_bytes(meta_buf[cur..cur + 2].try_into().unwrap()) as usize;
            cur += 2;
            if name_len == 0 || name_len > MAX_COLUMNAR_NAME_BYTES || cur + name_len + 4 > meta_buf.len() {
                return Err(ColumnarError::InvalidFormat("Invalid column descriptor bounds".into()));
            }
            let name = std::str::from_utf8(&meta_buf[cur..cur + name_len])
                .map_err(|_| ColumnarError::InvalidFormat("Non-UTF8 column name".into()))?
                .to_string();
            cur += name_len;
            let dtype = ColumnType::from_u8(meta_buf[cur])
                .ok_or_else(|| ColumnarError::InvalidFormat("Unknown column dtype".into()))?;
            let fflags = meta_buf[cur + 1];
            let zstd_level = (meta_buf[cur + 2] as i8) as i32;
            cur += 4;
            let filter = FilterConfig {
                typesize: dtype.elem_size(),
                delta: (fflags & FILTER_FLAG_DELTA) != 0,
                shuffle: (fflags & FILTER_FLAG_SHUFFLE) != 0,
                bitshuffle: (fflags & FILTER_FLAG_BITSHUFFLE) != 0,
            };
            specs.push(ColumnSpec {
                name,
                dtype,
                encoding: ColumnEncoding { filter, zstd_level },
            });
        }

        let rg_bytes = num_rgs.checked_mul(4).ok_or_else(|| {
            ColumnarError::InvalidFormat("Row group count overflow".into())
        })?;
        if cur + rg_bytes > meta_buf.len() {
            return Err(ColumnarError::InvalidFormat("Truncated row group row counts".into()));
        }
        let mut row_group_counts = Vec::with_capacity(num_rgs);
        let mut row_sum = 0u64;
        for _ in 0..num_rgs {
            let cnt = u32::from_le_bytes(meta_buf[cur..cur + 4].try_into().unwrap());
            cur += 4;
            row_sum = row_sum.saturating_add(cnt as u64);
            row_group_counts.push(cnt);
        }
        if row_sum != total_rows {
            return Err(ColumnarError::InvalidFormat(format!(
                "Row group row count sum {row_sum} != total_rows {total_rows}"
            )));
        }

        let total_chunks = num_rgs.checked_mul(num_cols).ok_or_else(|| {
            ColumnarError::InvalidFormat("Chunk count overflow".into())
        })?;
        let chunks_bytes = total_chunks
            .checked_mul(COLUMNAR_CHUNK_META_SIZE)
            .ok_or_else(|| ColumnarError::InvalidFormat("Chunk table size overflow".into()))?;
        if cur + chunks_bytes != meta_buf.len() {
            return Err(ColumnarError::InvalidFormat(
                "Columnar metadata chunk table size mismatch".to_string(),
            ));
        }

        let mut chunk_metas = Vec::with_capacity(total_chunks);
        for _ in 0..total_chunks {
            let arr: &[u8; COLUMNAR_CHUNK_META_SIZE] =
                meta_buf[cur..cur + COLUMNAR_CHUNK_META_SIZE].try_into().unwrap();
            cur += COLUMNAR_CHUNK_META_SIZE;
            let cm = ColumnChunkMeta::decode(arr)?;
            let end = cm.offset.checked_add(cm.compressed_len as u64).ok_or_else(|| {
                ColumnarError::InvalidFormat("Chunk byte range overflow".into())
            })?;
            if cm.offset < COLUMNAR_HEADER_SIZE as u64
                || end > footer.meta_offset
                || (cm.compressed_len as usize) > MAX_COLUMNAR_CHUNK_BYTES
                || (cm.uncompressed_len as usize) > MAX_COLUMNAR_CHUNK_BYTES
            {
                return Err(ColumnarError::InvalidFormat(
                    "Columnar chunk byte range outside payload region".to_string(),
                ));
            }
            chunk_metas.push(cm);
        }

        Ok(Self {
            inode_id,
            file_size,
            header,
            total_rows,
            specs,
            row_group_counts,
            chunk_metas,
        })
    }

    pub fn schema(&self) -> &[ColumnSpec] {
        &self.specs
    }

    pub fn total_rows(&self) -> u64 {
        self.total_rows
    }

    pub fn num_row_groups(&self) -> usize {
        self.header.num_row_groups as usize
    }

    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    #[inline]
    pub fn zone_map(&self, row_group: usize, col_idx: usize) -> Option<ZoneMap> {
        let num_cols = self.specs.len();
        self.chunk_metas
            .get(row_group.checked_mul(num_cols)?.checked_add(col_idx)?)
            .map(|m| m.zone_map)
    }

    fn read_chunk_with_handle(
        &self,
        handle: &FileReadHandle<'_, '_>,
        row_group: usize,
        col_idx: usize,
        bytes_read: &mut u64,
    ) -> Result<ColumnData, ColumnarError> {
        let num_cols = self.specs.len();
        if row_group >= self.num_row_groups() || col_idx >= num_cols {
            return Err(ColumnarError::SchemaMismatch(
                "Row group or column index out of bounds".to_string(),
            ));
        }
        let meta = &self.chunk_metas[row_group * num_cols + col_idx];
        let spec = &self.specs[col_idx];
        let rg_rows = self.row_group_counts[row_group] as usize;
        let expected_bytes = rg_rows
            .checked_mul(spec.dtype.elem_size() as usize)
            .ok_or_else(|| ColumnarError::InvalidFormat("Chunk byte size overflow".into()))?;
        if expected_bytes != meta.uncompressed_len as usize {
            return Err(ColumnarError::InvalidFormat(format!(
                "Chunk uncompressed length {} != expected {expected_bytes}",
                meta.uncompressed_len
            )));
        }

        let comp_len = meta.compressed_len as usize;
        let mut buf = Vec::new();
        buf.try_reserve_exact(comp_len)
            .map_err(|_| ColumnarError::InvalidFormat("Out of memory reading chunk".into()))?;
        buf.resize(comp_len, 0);
        if comp_len > 0 {
            let n = handle.read_at(meta.offset, &mut buf)?;
            if n != comp_len {
                return Err(ColumnarError::InvalidFormat(
                    "Short read reading columnar chunk".to_string(),
                ));
            }
            *bytes_read += n as u64;
        }

        let actual_crc = crc32c(&buf);
        if actual_crc != meta.payload_crc32c {
            return Err(ColumnarError::CorruptChecksum(format!(
                "Chunk ({row_group}, {col_idx}) CRC32C mismatch (expected 0x{:08x}, got 0x{actual_crc:08x})",
                meta.payload_crc32c
            )));
        }

        let mut decoded = if (meta.chunk_flags & CHUNK_FLAG_ZSTD) != 0 {
            crate::zstd_pool::decompress_frame_to_vec(&buf, expected_bytes)?
        } else {
            buf
        };
        if decoded.len() != expected_bytes {
            return Err(ColumnarError::InvalidFormat(format!(
                "Decompressed chunk length {} != expected {expected_bytes}",
                decoded.len()
            )));
        }

        if spec.encoding.filter.is_active() {
            spec.encoding.filter.to_pipeline().unapply_in_place(&mut decoded);
        }

        ColumnData::from_le_bytes(spec.dtype, &decoded)
    }

    /// Reads, checksum-verifies, decompresses, and decodes a single `(row_group, col_idx)` chunk.
    pub fn read_column_chunk(
        &self,
        dm: &DiskManager,
        row_group: usize,
        col_idx: usize,
    ) -> Result<ColumnData, ColumnarError> {
        let session = dm.begin_read();
        let handle = session.open_file(self.inode_id)?;
        let mut bytes_read = 0u64;
        self.read_chunk_with_handle(&handle, row_group, col_idx, &mut bytes_read)
    }

    /// Executes a column-pruned, zone-map-pruned, late-materialized query over a single
    /// [`crate::ReadSession`] + [`FileReadHandle`].
    pub fn query(
        &self,
        dm: &DiskManager,
        predicate: Option<&RowPredicate>,
        projection: &[usize],
    ) -> Result<ColumnQueryResult, ColumnarError> {
        for &col_idx in projection {
            if col_idx >= self.specs.len() {
                return Err(ColumnarError::SchemaMismatch(format!(
                    "Projection column index {col_idx} out of bounds ({})",
                    self.specs.len()
                )));
            }
        }
        if let Some(pred) = predicate {
            pred.validate_against(&self.specs)?;
        }

        let mut pred_cols: Vec<usize> = Vec::new();
        if let Some(pred) = predicate {
            pred.collect_columns(&mut pred_cols);
        }

        let mut out_cols: Vec<ColumnData> = projection
            .iter()
            .map(|&c| ColumnData::new_empty(self.specs[c].dtype))
            .collect();

        let num_cols = self.specs.len();
        let num_rgs = self.num_row_groups();
        let session = dm.begin_read();
        let handle = session.open_file(self.inode_id)?;

        let mut row_groups_scanned = 0usize;
        let mut row_groups_skipped = 0usize;
        let mut row_count = 0usize;
        let mut bytes_read = 0u64;

        for rg in 0..num_rgs {
            let metas = &self.chunk_metas[rg * num_cols..(rg + 1) * num_cols];
            if let Some(pred) = predicate
                && !pred.may_match_row_group(metas, &self.specs)
            {
                row_groups_skipped += 1;
                continue;
            }
            row_groups_scanned += 1;
            let rg_rows = self.row_group_counts[rg] as usize;

            let mut loaded_cols: Vec<Option<ColumnData>> = vec![None; num_cols];
            if let Some(pred) = predicate {
                for &pcol in &pred_cols {
                    loaded_cols[pcol] = Some(self.read_chunk_with_handle(
                        &handle,
                        rg,
                        pcol,
                        &mut bytes_read,
                    )?);
                }
                let col_refs: Vec<Option<&ColumnData>> =
                    loaded_cols.iter().map(|c| c.as_ref()).collect();
                let mut mask: Vec<usize> = Vec::new();
                for r in 0..rg_rows {
                    if pred.eval_row(&col_refs, r) {
                        mask.push(r);
                    }
                }
                if mask.is_empty() {
                    continue;
                }
                row_count += mask.len();
                for (out_idx, &pcol) in projection.iter().enumerate() {
                    if loaded_cols[pcol].is_none() {
                        loaded_cols[pcol] = Some(self.read_chunk_with_handle(
                            &handle,
                            rg,
                            pcol,
                            &mut bytes_read,
                        )?);
                    }
                    let src = loaded_cols[pcol].as_ref().unwrap();
                    out_cols[out_idx].gather_indices(src, &mask)?;
                }
            } else {
                row_count += rg_rows;
                for (out_idx, &pcol) in projection.iter().enumerate() {
                    if loaded_cols[pcol].is_none() {
                        loaded_cols[pcol] = Some(self.read_chunk_with_handle(
                            &handle,
                            rg,
                            pcol,
                            &mut bytes_read,
                        )?);
                    }
                    let src = loaded_cols[pcol].as_ref().unwrap();
                    out_cols[out_idx].append_subslice(src, 0, rg_rows)?;
                }
            }
        }

        Ok(ColumnQueryResult {
            columns: out_cols,
            row_count,
            row_groups_scanned,
            row_groups_skipped,
            bytes_read,
        })
    }

    /// Reads and CRC32C-verifies every chunk across all row groups and columns.
    pub fn verify_all(&self, dm: &DiskManager) -> Result<u64, ColumnarError> {
        let session = dm.begin_read();
        let handle = session.open_file(self.inode_id)?;
        let num_cols = self.specs.len();
        let num_rgs = self.num_row_groups();
        let mut verified = 0u64;
        let mut buf: Vec<u8> = Vec::new();
        for rg in 0..num_rgs {
            for c in 0..num_cols {
                let meta = &self.chunk_metas[rg * num_cols + c];
                let comp_len = meta.compressed_len as usize;
                buf.resize(comp_len, 0);
                if comp_len > 0 {
                    let n = handle.read_at(meta.offset, &mut buf)?;
                    if n != comp_len {
                        return Err(ColumnarError::InvalidFormat(format!(
                            "Short read verifying chunk ({rg}, {c})"
                        )));
                    }
                }
                let actual = crc32c(&buf);
                if actual != meta.payload_crc32c {
                    return Err(ColumnarError::CorruptChecksum(format!(
                        "Chunk ({rg}, {c}) CRC32C mismatch (expected 0x{:08x}, got 0x{actual:08x})",
                        meta.payload_crc32c
                    )));
                }
                verified += 1;
            }
        }
        Ok(verified)
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that `ZoneMap::may_match` has zero false negatives across symbolic `i64`
    /// and IEEE-754 `f64` values (including `-0.0`, `+0.0`, `±Inf`, and `NaN`).
    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_zone_map_pruning_soundness() {
        let a: i64 = kani::any();
        let b: i64 = kani::any();
        let x: i64 = kani::any();
        let y: i64 = kani::any();
        let zm_i = ZoneMap::from_i64_slice(&[a, b]);
        let row_i = if kani::any::<bool>() { a } else { b };
        let preds_i = [
            ScalarPred::Eq(ScalarValue::I64(x)),
            ScalarPred::Gt(ScalarValue::I64(x)),
            ScalarPred::Ge(ScalarValue::I64(x)),
            ScalarPred::Lt(ScalarValue::I64(x)),
            ScalarPred::Le(ScalarValue::I64(x)),
            ScalarPred::Between(ScalarValue::I64(x), ScalarValue::I64(y)),
        ];
        for pred in preds_i {
            if eval_i64(row_i, pred) {
                assert!(zm_i.may_match(ColumnType::I64, pred));
            }
        }

        // Fixed 2-element f64 chunk using constrained IEEE-754 edge values + symbolic
        // finite/NaN/Inf samples to keep CBMC SAT tractable without float bit-blast blowup.
        let float_pool: [f64; 7] = [
            -f64::INFINITY,
            -1.5,
            -0.0,
            0.0,
            42.25,
            f64::INFINITY,
            f64::NAN,
        ];
        let ia: usize = kani::any();
        let ib: usize = kani::any();
        let ix: usize = kani::any();
        let iy: usize = kani::any();
        kani::assume(ia < 7 && ib < 7 && ix < 7 && iy < 7);
        let fa = float_pool[ia];
        let fb = float_pool[ib];
        let fx = float_pool[ix];
        let fy = float_pool[iy];
        let zm_f = ZoneMap::from_f64_slice(&[fa, fb]);
        let row_f = if kani::any::<bool>() { fa } else { fb };
        let preds_f = [
            ScalarPred::Eq(ScalarValue::F64(fx)),
            ScalarPred::Gt(ScalarValue::F64(fx)),
            ScalarPred::Ge(ScalarValue::F64(fx)),
            ScalarPred::Lt(ScalarValue::F64(fx)),
            ScalarPred::Le(ScalarValue::F64(fx)),
            ScalarPred::Between(ScalarValue::F64(fx), ScalarValue::F64(fy)),
        ];
        for pred in preds_f {
            if eval_f64(row_f, pred) {
                assert!(zm_f.may_match(ColumnType::F64, pred));
            }
        }
    }

    /// Prove that `ColumnarHeader::decode_raw` and `ColumnarFooter::decode_raw` are zero-heap,
    /// panic-free, overflow-safe, and validate all offsets/counts against `file_size`.
    #[kani::proof]
    fn proof_columnar_header_and_footer_parser_panic_free() {
        let hdr_raw: [u8; COLUMNAR_HEADER_SIZE] = kani::any();
        let ftr_raw: [u8; COLUMNAR_FOOTER_SIZE] = kani::any();
        let file_size: u64 = kani::any();

        if let Ok(hdr) = ColumnarHeader::decode_raw(&hdr_raw, file_size) {
            assert_eq!(hdr.version, COLUMNAR_VERSION);
            assert!(hdr.row_group_rows > 0);
            assert!(hdr.num_columns > 0);
            assert!((hdr.num_columns as usize) <= MAX_COLUMNAR_COLS);
            assert!(file_size >= (COLUMNAR_HEADER_SIZE + COLUMNAR_FOOTER_SIZE) as u64);
        }

        if let Ok(ftr) = ColumnarFooter::decode_raw(&ftr_raw, file_size) {
            assert!(ftr.meta_offset >= COLUMNAR_HEADER_SIZE as u64);
            assert!((ftr.meta_len as usize) <= MAX_COLUMNAR_META_BYTES);
            let end = ftr
                .meta_offset
                .checked_add(ftr.meta_len as u64)
                .and_then(|x| x.checked_add(COLUMNAR_FOOTER_SIZE as u64));
            assert_eq!(end, Some(file_size));
        }
    }

    #[kani::proof_for_contract(ColumnarHeader::decode_raw)]
    fn contract_columnar_header_decode_raw() {
        let raw: [u8; COLUMNAR_HEADER_SIZE] = kani::any();
        let file_size: u64 = kani::any();
        let res = ColumnarHeader::decode_raw(&raw, file_size);
        kani::cover!(res.is_ok(), "valid header contract branch reachable");
        kani::cover!(res.is_err(), "invalid header contract branch reachable");
    }

    #[kani::proof_for_contract(ColumnarFooter::decode_raw)]
    fn contract_columnar_footer_decode_raw() {
        let raw: [u8; COLUMNAR_FOOTER_SIZE] = kani::any();
        let file_size: u64 = kani::any();
        let res = ColumnarFooter::decode_raw(&raw, file_size);
        kani::cover!(res.is_ok(), "valid footer contract branch reachable");
        kani::cover!(res.is_err(), "invalid footer contract branch reachable");
    }

    #[kani::proof]
    #[kani::stub_verified(ColumnarHeader::decode_raw)]
    #[kani::stub_verified(ColumnarFooter::decode_raw)]
    fn proof_compositional_columnar_metadata_window() {
        let hdr_raw: [u8; COLUMNAR_HEADER_SIZE] = kani::any();
        let ftr_raw: [u8; COLUMNAR_FOOTER_SIZE] = kani::any();
        let file_size: u64 = kani::any();
        if let (Ok(hdr), Ok(ftr)) = (
            ColumnarHeader::decode_raw(&hdr_raw, file_size),
            ColumnarFooter::decode_raw(&ftr_raw, file_size),
        ) {
            assert_eq!(hdr.version, COLUMNAR_VERSION);
            let meta_start = ftr.meta_offset;
            let meta_end = meta_start.checked_add(ftr.meta_len as u64).unwrap();
            assert!(meta_start >= COLUMNAR_HEADER_SIZE as u64);
            assert!(meta_end <= file_size - COLUMNAR_FOOTER_SIZE as u64);
            kani::cover!(ftr.meta_len > 0, "non-empty verified metadata window");
        }
    }
}
