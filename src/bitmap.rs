/// Read-only view over a bitmap slice
pub struct BitmapRef<'a> {
    data: &'a [u8],
}

impl<'a> BitmapRef<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    /// Check if bit is set (used)
    #[inline]
    pub fn get(&self, index: usize) -> bool {
        let byte_index = index / 8;
        let bit_index = index % 8;
        if byte_index < self.data.len() {
            (self.data[byte_index] & (1 << bit_index)) != 0
        } else {
            false
        }
    }

    /// Find first bit that is 0 (free)
    pub fn find_first_free(&self) -> Option<usize> {
        self.find_first_free_from(0)
    }

    /// Find first bit that is 0 (free) starting from `start_bit`
    pub fn find_first_free_from(&self, start_bit: usize) -> Option<usize> {
        let total_bits = self.data.len() * 8;
        if start_bit >= total_bits {
            return None;
        }

        let start_chunk = start_bit / 64;
        let bit_in_chunk = start_bit % 64;

        let (chunks, remainder) = self.data.as_chunks::<8>();
        let chunk_count = chunks.len();

        if start_chunk < chunk_count {
            let mut chunk_iter = chunks.iter().enumerate().skip(start_chunk);

            // First chunk: mask out bits before start_bit
            if let Some((chunk_idx, chunk)) = chunk_iter.next() {
                let raw_word = u64::from_le_bytes(*chunk);
                let mask = (1u64 << bit_in_chunk) - 1;
                let masked_word = raw_word | mask;
                if masked_word != u64::MAX {
                    let bit = (!masked_word).trailing_zeros() as usize;
                    return Some(chunk_idx * 64 + bit);
                }
            }

            // Subsequent chunks
            for (chunk_idx, chunk) in chunk_iter {
                let word = u64::from_le_bytes(*chunk);
                if word != u64::MAX {
                    let bit = (!word).trailing_zeros() as usize;
                    return Some(chunk_idx * 64 + bit);
                }
            }
        }

        // Remainder bytes
        let base = chunk_count * 64;
        let rem_start_byte = if start_bit > base {
            (start_bit - base) / 8
        } else {
            0
        };

        for (i, &byte) in remainder.iter().enumerate().skip(rem_start_byte) {
            let byte_bit_offset = base + i * 8;
            let mask = if start_bit > byte_bit_offset {
                (1u8 << (start_bit - byte_bit_offset)) - 1
            } else {
                0
            };
            let masked_byte = byte | mask;
            if masked_byte != 0xFF {
                let bit = (!masked_byte).trailing_zeros() as usize;
                return Some(byte_bit_offset + bit);
            }
        }

        None
    }

    /// Finds the first free bit in `[start, limit)`, wrapping around inside
    /// that range.
    ///
    /// The inode bitmap can track more ids than the inode table can
    /// hold, so the search has to be bounded by the table capacity.
    #[cfg_attr(
        kani,
        kani::ensures(|res: &Option<usize>| match *res {
            Some(bit) => bit < limit && bit < self.data.len() * 8 && !self.get(bit),
            None => true,
        })
    )]
    pub fn find_next_free_bounded(&self, start: usize, limit: usize) -> Option<usize> {
        if limit == 0 {
            return None;
        }
        let start = start.min(limit);
        if let Some(bit) = self.find_first_free_from(start)
            && bit < limit
        {
            return Some(bit);
        }
        // Wrap around inside the bounded range.
        if start > 0 {
            self.find_first_free_from(0).filter(|&bit| bit < start)
        } else {
            None
        }
    }

    /// Finds next free bit starting from `hint`. If not found after `hint`, wraps around to 0.
    #[inline]
    pub fn find_next_free_wrapped(&self, hint: usize) -> Option<usize> {
        self.find_next_free_bounded(hint, self.data.len() * 8)
    }

    /// Finds the highest set bit (`1`) index within `[start_bit, end_bit)`.
    ///
    /// Scans 64-bit words and remainder bytes in reverse using `leading_zeros()` so any
    /// set bit near the end of a candidate contiguous range immediately skips the entire range.
    fn find_last_set_in_range(&self, start_bit: usize, end_bit: usize) -> Option<usize> {
        let total_bits = self.data.len() * 8;
        let end = end_bit.min(total_bits);
        if start_bit >= end {
            return None;
        }

        let (chunks, remainder) = self.data.as_chunks::<8>();
        let chunk_bits = chunks.len() * 64;

        // 1. Remainder bytes [chunk_bits..total_bits) in reverse
        if end > chunk_bits {
            let rem_start_bit = start_bit.max(chunk_bits);
            let first_rem_byte = (rem_start_bit - chunk_bits) / 8;
            let last_rem_byte = (end - 1 - chunk_bits) / 8;
            for rem_byte_idx in (first_rem_byte..=last_rem_byte).rev() {
                let byte_base = chunk_bits + rem_byte_idx * 8;
                let lo = rem_start_bit.saturating_sub(byte_base);
                let hi = (end - byte_base).min(8);
                let low_clear_mask = !((1u8 << lo) - 1);
                let high_keep_mask = if hi == 8 { u8::MAX } else { (1u8 << hi) - 1 };
                let masked = remainder[rem_byte_idx] & low_clear_mask & high_keep_mask;
                if masked != 0 {
                    let bit = 7 - masked.leading_zeros() as usize;
                    return Some(byte_base + bit);
                }
            }
        }

        // 2. 64-bit little-endian words [0..chunk_bits) in reverse
        let chunk_end = end.min(chunk_bits);
        if start_bit < chunk_end {
            let first_chunk = start_bit / 64;
            let last_chunk = (chunk_end - 1) / 64;
            for c_idx in (first_chunk..=last_chunk).rev() {
                let word_base = c_idx * 64;
                let lo = start_bit.saturating_sub(word_base);
                let hi = (chunk_end - word_base).min(64);
                let low_clear_mask = !((1u64 << lo) - 1);
                let high_keep_mask = if hi == 64 {
                    u64::MAX
                } else {
                    (1u64 << hi) - 1
                };
                let word = u64::from_le_bytes(chunks[c_idx]);
                let masked = word & low_clear_mask & high_keep_mask;
                if masked != 0 {
                    let bit = 63 - masked.leading_zeros() as usize;
                    return Some(word_base + bit);
                }
            }
        }

        None
    }

    /// Find first range of `count` contiguous free bits (0s) starting from `start_bit` strictly below `limit`.
    pub fn find_contiguous_free_in_range(
        &self,
        mut start_bit: usize,
        count: usize,
        limit: usize,
    ) -> Option<usize> {
        let total_bits = (self.data.len() * 8).min(limit);
        if count == 0 {
            return if start_bit <= total_bits {
                Some(start_bit)
            } else {
                None
            };
        }
        if count > total_bits || start_bit >= total_bits {
            return None;
        }
        if count == 1 {
            return self
                .find_first_free_from(start_bit)
                .filter(|&b| b < total_bits);
        }

        while start_bit.saturating_add(count) <= total_bits {
            let candidate = self.find_first_free_from(start_bit)?;
            if candidate.saturating_add(count) > total_bits {
                return None;
            }

            if let Some(bad_bit) = self.find_last_set_in_range(candidate + 1, candidate + count) {
                start_bit = bad_bit + 1;
            } else {
                return Some(candidate);
            }
        }

        None
    }

    /// Find first range of `count` contiguous free bits (0s) starting from `start_bit`.
    pub fn find_contiguous_free_from(&self, start_bit: usize, count: usize) -> Option<usize> {
        self.find_contiguous_free_in_range(start_bit, count, self.data.len() * 8)
    }

    /// Find `count` contiguous free bits in `[0, limit)`, searching from `start` and wrapping around.
    pub fn find_contiguous_free_bounded(
        &self,
        start: usize,
        count: usize,
        limit: usize,
    ) -> Option<usize> {
        let limit = limit.min(self.data.len() * 8);
        if count == 0 {
            return (start <= limit).then_some(start);
        }
        if count > limit {
            return None;
        }
        let start = start.min(limit);
        if let Some(idx) = self.find_contiguous_free_in_range(start, count, limit) {
            return Some(idx);
        }
        if start > 0 {
            // Wrap around: a run starting at `idx < start` cannot extend past `start + count - 1`,
            // avoiding rescanning `[start + count - 1 .. limit)`.
            let wrap_limit = start.saturating_add(count - 1).min(limit);
            self.find_contiguous_free_in_range(0, count, wrap_limit)
        } else {
            None
        }
    }

    /// Find first range of `count` contiguous free bits starting from 0.
    #[inline]
    pub fn find_contiguous_free(&self, count: usize) -> Option<usize> {
        self.find_contiguous_free_from(0, count)
    }

    /// Find `count` contiguous free bits starting from `hint`.
    /// If not found after `hint`, wraps around to 0.
    pub fn find_contiguous_free_wrapped(&self, hint: usize, count: usize) -> Option<usize> {
        let total_bits = self.data.len() * 8;
        if count == 0 {
            return if hint <= total_bits {
                Some(hint)
            } else {
                Some(0)
            };
        }
        self.find_contiguous_free_bounded(hint, count, total_bits)
    }

    /// Fast 64-bit word population count over the first `total_bits` bits in the bitmap.
    #[inline]
    pub fn count_ones_bounded(&self, total_bits: usize) -> u64 {
        let bits_to_scan = total_bits.min(self.data.len().saturating_mul(8));
        if bits_to_scan == 0 {
            return 0;
        }
        let full_words = bits_to_scan / 64;
        let rem_bits = bits_to_scan % 64;
        let (chunks, _) = self.data.as_chunks::<8>();
        let mut used = 0u64;
        for chunk in chunks.iter().take(full_words) {
            used += u64::from_le_bytes(*chunk).count_ones() as u64;
        }
        if rem_bits > 0 {
            let start_byte = full_words * 8;
            let full_rem_bytes = rem_bits / 8;
            for &b in &self.data[start_byte..start_byte + full_rem_bytes] {
                used += b.count_ones() as u64;
            }
            let tail_bits = rem_bits % 8;
            if tail_bits > 0 {
                let mask = (1u8 << tail_bits) - 1;
                used += (self.data[start_byte + full_rem_bytes] & mask).count_ones() as u64;
            }
        }
        used
    }

    /// Fast 64-bit word iterator over all set bits up to `max_bits`.
    /// Skips 64 zero bits in a single CPU operation.
    pub fn for_each_set_bit<F: FnMut(usize)>(&self, max_bits: usize, mut f: F) {
        let max_bytes = max_bits.div_ceil(8).min(self.data.len());
        let slice = &self.data[..max_bytes];
        let (chunks, remainder) = slice.as_chunks::<8>();
        let chunk_count = chunks.len();

        for (chunk_idx, chunk) in chunks.iter().enumerate() {
            let mut word = u64::from_le_bytes(*chunk);
            let base = chunk_idx * 64;
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                let idx = base + bit;
                if idx < max_bits {
                    f(idx);
                }
                word &= word - 1; // Clear lowest set bit
            }
        }

        let base = chunk_count * 64;
        for (i, &byte) in remainder.iter().enumerate() {
            let mut b = byte;
            let byte_base = base + i * 8;
            while b != 0 {
                let bit = b.trailing_zeros() as usize;
                let idx = byte_base + bit;
                if idx < max_bits {
                    f(idx);
                }
                b &= b - 1;
            }
        }
    }
}

pub struct Bitmap<'a> {
    data: &'a mut [u8],
}

impl<'a> Bitmap<'a> {
    pub fn new(data: &'a mut [u8]) -> Self {
        Self { data }
    }

    /// Set bit at index to 1 (used)
    #[inline]
    pub fn set(&mut self, index: usize) {
        let byte_index = index / 8;
        let bit_index = index % 8;
        if byte_index < self.data.len() {
            self.data[byte_index] |= 1 << bit_index;
        }
    }

    /// Set bit at index to 0 (free)
    #[inline]
    pub fn clear(&mut self, index: usize) {
        let byte_index = index / 8;
        let bit_index = index % 8;
        if byte_index < self.data.len() {
            self.data[byte_index] &= !(1 << bit_index);
        }
    }

    /// Returns a read-only view of this bitmap.
    #[inline]
    pub fn as_ref(&self) -> BitmapRef<'_> {
        BitmapRef::new(self.data)
    }

    /// Check if bit is set (used)
    #[inline]
    pub fn get(&self, index: usize) -> bool {
        self.as_ref().get(index)
    }

    #[inline]
    fn write_range<const SET: bool>(&mut self, start_bit: usize, count: usize) {
        if count == 0 {
            return;
        }
        let total_bits = self.data.len() * 8;
        let end_bit = match start_bit.checked_add(count) {
            Some(e) => e.min(total_bits),
            None => total_bits,
        };
        if start_bit >= end_bit {
            return;
        }

        let start_byte = start_bit / 8;
        let end_byte = end_bit / 8;

        if start_byte == end_byte {
            let num_bits = end_bit - start_bit;
            let mask = (((1u16 << num_bits) - 1) as u8) << (start_bit % 8);
            if SET {
                self.data[start_byte] |= mask;
            } else {
                self.data[start_byte] &= !mask;
            }
            return;
        }

        let head_rem = start_bit % 8;
        if head_rem != 0 {
            let mask = 0xFFu8 << head_rem;
            if SET {
                self.data[start_byte] |= mask;
            } else {
                self.data[start_byte] &= !mask;
            }
        }

        let mid_start = if head_rem != 0 {
            start_byte + 1
        } else {
            start_byte
        };
        if mid_start < end_byte {
            self.data[mid_start..end_byte].fill(if SET { 0xFF } else { 0x00 });
        }

        let tail_rem = end_bit % 8;
        if tail_rem != 0 && end_byte < self.data.len() {
            let mask = (1u8 << tail_rem) - 1;
            if SET {
                self.data[end_byte] |= mask;
            } else {
                self.data[end_byte] &= !mask;
            }
        }
    }

    /// Set a contiguous range of `count` bits starting at `start_bit` to 1 (used).
    pub fn set_range(&mut self, start_bit: usize, count: usize) {
        self.write_range::<true>(start_bit, count);
    }

    /// Clear a contiguous range of `count` bits starting at `start_bit` to 0 (free).
    pub fn clear_range(&mut self, start_bit: usize, count: usize) {
        self.write_range::<false>(start_bit, count);
    }

    /// Find first bit that is 0 (free)
    #[inline]
    pub fn find_first_free(&self) -> Option<usize> {
        self.as_ref().find_first_free()
    }

    /// Find first bit that is 0 (free) starting from `start_bit`
    #[inline]
    pub fn find_first_free_from(&self, start_bit: usize) -> Option<usize> {
        self.as_ref().find_first_free_from(start_bit)
    }

    /// Finds next free bit in `[start, limit)`, wrapping around inside that range.
    #[inline]
    pub fn find_next_free_bounded(&self, start: usize, limit: usize) -> Option<usize> {
        self.as_ref().find_next_free_bounded(start, limit)
    }

    /// Finds next free bit starting from `hint`. If not found, wraps around to 0.
    #[inline]
    pub fn find_next_free_wrapped(&self, hint: usize) -> Option<usize> {
        self.as_ref().find_next_free_wrapped(hint)
    }

    /// Find first range of `count` contiguous free bits starting from 0.
    #[inline]
    pub fn find_contiguous_free(&self, count: usize) -> Option<usize> {
        self.as_ref().find_contiguous_free(count)
    }

    /// Find first range of `count` contiguous free bits starting from `start_bit`.
    #[inline]
    pub fn find_contiguous_free_from(&self, start_bit: usize, count: usize) -> Option<usize> {
        self.as_ref().find_contiguous_free_from(start_bit, count)
    }

    /// Find `count` contiguous free bits starting from `hint`. If not found after `hint`, wraps around to 0.
    #[inline]
    pub fn find_contiguous_free_wrapped(&self, hint: usize, count: usize) -> Option<usize> {
        self.as_ref().find_contiguous_free_wrapped(hint, count)
    }

    /// Find `count` contiguous free bits in `[0, limit)`, searching from `start` and wrapping around.
    #[inline]
    pub fn find_contiguous_free_bounded(
        &self,
        start: usize,
        count: usize,
        limit: usize,
    ) -> Option<usize> {
        self.as_ref().find_contiguous_free_bounded(start, count, limit)
    }

    /// Fast 64-bit word iterator over all set bits
    #[inline]
    pub fn for_each_set_bit<F: FnMut(usize)>(&self, max_bits: usize, f: F) {
        self.as_ref().for_each_set_bit(max_bits, f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bitmap_operations() {
        let mut data = [0u8; 2];
        let mut bitmap = Bitmap::new(&mut data);

        assert_eq!(bitmap.find_first_free(), Some(0));

        bitmap.set(0);
        assert!(bitmap.get(0));
        assert_eq!(bitmap.find_first_free(), Some(1));

        bitmap.set(1);
        assert!(bitmap.get(1));
        assert_eq!(bitmap.find_first_free(), Some(2));

        bitmap.clear(0);
        assert!(!bitmap.get(0));
        assert_eq!(bitmap.find_first_free(), Some(0));
    }

    #[test]
    fn test_bitmap_hint_and_set_bit_iteration() {
        let mut data = [0u8; 16]; // 128 bits
        let mut bm = Bitmap::new(&mut data);

        // Set bits 2, 5, 63, 64, 100
        bm.set(2);
        bm.set(5);
        bm.set(63);
        bm.set(64);
        bm.set(100);

        let mut collected = Vec::new();
        bm.for_each_set_bit(128, |idx| collected.push(idx));
        assert_eq!(collected, vec![2, 5, 63, 64, 100]);

        // find_first_free_from
        assert_eq!(bm.find_first_free_from(0), Some(0));
        assert_eq!(bm.find_first_free_from(2), Some(3)); // 2 is set, 3 is free
        assert_eq!(bm.find_first_free_from(5), Some(6));
        assert_eq!(bm.find_first_free_from(63), Some(65)); // 63 and 64 are set, 65 is free

        // Wrapped search
        // Fill all bits from 10 to 127
        for i in 10..128 {
            bm.set(i);
        }
        // Free bits are: 0, 1, 3, 4, 6, 7, 8, 9
        assert_eq!(bm.find_first_free_from(10), None);
        assert_eq!(bm.find_next_free_wrapped(10), Some(0));
        assert_eq!(bm.find_next_free_wrapped(50), Some(0));
    }

    #[test]
    fn test_bitmap_contiguous_operations() {
        let mut data = [0u8; 32]; // 256 bits
        let mut bm = Bitmap::new(&mut data);

        // Initially all 256 bits are free
        assert_eq!(bm.find_contiguous_free(10), Some(0));
        assert_eq!(bm.find_contiguous_free(256), Some(0));
        assert_eq!(bm.find_contiguous_free(257), None);

        // Set bits 0..5 (bits 0,1,2,3,4)
        bm.set_range(0, 5);
        for i in 0..5 {
            assert!(bm.get(i));
        }
        assert!(!bm.get(5));
        assert_eq!(bm.find_contiguous_free(5), Some(5));

        // Set bit 10
        bm.set(10);
        // Free intervals: [5..10) has 5 bits, [11..256) has 245 bits
        assert_eq!(bm.find_contiguous_free(5), Some(5));
        assert_eq!(bm.find_contiguous_free(6), Some(11));

        // Test multi-byte set_range spanning word boundaries
        // Set range 60..130 (70 bits)
        bm.set_range(60, 70);
        for i in 60..130 {
            assert!(bm.get(i), "Bit {} should be set", i);
        }
        assert!(!bm.get(59));
        assert!(!bm.get(130));

        // Clear range 70..80 (10 bits)
        bm.clear_range(70, 10);
        for i in 70..80 {
            assert!(!bm.get(i), "Bit {} should be cleared", i);
        }
        assert!(bm.get(69));
        assert!(bm.get(80));

        // Contiguous search should find the hole [70..80) for count <= 10
        assert_eq!(bm.find_contiguous_free_from(60, 10), Some(70));
        assert_eq!(bm.find_contiguous_free_from(60, 11), Some(130));

        // Wrapped search
        // Fill all bits 0..70 except 70..80, and fill 130..256
        bm.set_range(0, 70);
        bm.set_range(130, 126);
        // Now free intervals: [70..80) (10 bits), and nothing after 80
        assert_eq!(bm.find_contiguous_free_from(100, 10), None);
        assert_eq!(bm.find_contiguous_free_wrapped(100, 10), Some(70));
    }

    fn naive_find_contiguous_free_in_range(
        bm: &BitmapRef<'_>,
        start_bit: usize,
        count: usize,
        limit: usize,
    ) -> Option<usize> {
        let total_bits = (bm.data.len() * 8).min(limit);
        if count == 0 {
            return (start_bit <= total_bits).then_some(start_bit);
        }
        if count > total_bits || start_bit >= total_bits {
            return None;
        }
        for candidate in start_bit..=total_bits - count {
            if (0..count).all(|i| !bm.get(candidate + i)) {
                return Some(candidate);
            }
        }
        None
    }

    #[test]
    fn test_p05_word_boundary_remainder_and_wrap_around_parity() {
        let patterns: &[u8] = &[0x00, 0xFF, 0xAA, 0x55, 0xF0, 0x0F, 0x81, 0x3C];
        for len in [1usize, 7, 8, 9, 10, 16, 17] {
            let mut buf = vec![0u8; len];
            for (idx, b) in buf.iter_mut().enumerate() {
                *b = patterns[(idx + len) % patterns.len()];
            }
            // Also inject a 12-bit free run crossing the 64-bit boundary & a 5-bit run in remainder.
            if len >= 10 {
                let mut bm_mut = Bitmap::new(&mut buf);
                bm_mut.clear_range(58, 12); // bits 58..70 free (spans word 0 and remainder/word 1)
                bm_mut.set_range(70, len * 8 - 70);
                if len >= 17 {
                    bm_mut.clear_range(129, 5); // bits 129..134 inside trailing remainder byte 16
                }
            }
            let bm = BitmapRef::new(&buf);
            let total = len * 8;
            for limit in [0usize, 1, 8, 63, 64, 65, total.saturating_sub(3), total, total + 10] {
                let eff_limit = limit.min(total);
                for count in [0usize, 1, 2, 3, 5, 8, 12, 17, 65] {
                    for start in [0usize, 1, 7, 8, 57, 58, 62, 64, 65, 68, eff_limit, total + 4] {
                        assert_eq!(
                            bm.find_contiguous_free_in_range(start, count, limit),
                            naive_find_contiguous_free_in_range(&bm, start, count, limit),
                            "in_range mismatch len={len} start={start} count={count} limit={limit}"
                        );
                        let expected_bounded = if count == 0 {
                            (start <= eff_limit).then_some(start)
                        } else if count > eff_limit {
                            None
                        } else {
                            let s = start.min(eff_limit);
                            naive_find_contiguous_free_in_range(&bm, s, count, limit).or_else(|| {
                                if s > 0 {
                                    naive_find_contiguous_free_in_range(&bm, 0, count, limit)
                                        .filter(|&i| i < s)
                                } else {
                                    None
                                }
                            })
                        };
                        assert_eq!(
                            bm.find_contiguous_free_bounded(start, count, limit),
                            expected_bounded,
                            "bounded mismatch len={len} start={start} count={count} limit={limit}"
                        );
                    }
                }
            }

            // Verify wrapped search crossing `hint` (e.g., run [62..70) crosses hint = 65).
            let mut cross_buf = vec![0xFFu8; 10];
            {
                let mut bm_mut = Bitmap::new(&mut cross_buf);
                bm_mut.clear_range(62, 8);
            }
            let cross_bm = BitmapRef::new(&cross_buf);
            assert_eq!(cross_bm.find_contiguous_free_wrapped(65, 8), Some(62));
            assert_eq!(cross_bm.find_contiguous_free_wrapped(62, 8), Some(62));
            assert_eq!(cross_bm.find_contiguous_free_wrapped(63, 9), None);
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that set followed by clear restores the original bit state.
    #[kani::proof]
    fn proof_set_clear_roundtrip() {
        let mut data = [0u8; 4]; // 32 bits
        let index: usize = kani::any();
        kani::assume(index < 32);

        let mut bitmap = Bitmap::new(&mut data);
        let before = bitmap.get(index);
        assert!(!before, "Fresh bitmap should have all bits clear");

        bitmap.set(index);
        assert!(bitmap.get(index), "Bit must be set after set()");

        bitmap.clear(index);
        assert!(!bitmap.get(index), "Bit must be clear after clear()");
        kani::cover!(index == 0, "first bit reached");
        kani::cover!(index == 31, "last bit reached");
    }

    /// Prove that set() only modifies the target bit, leaving others unchanged.
    #[kani::proof]
    fn proof_set_isolation() {
        let mut data = [0u8; 2]; // 16 bits
        let target: usize = kani::any();
        kani::assume(target < 16);

        // Snapshot before
        let snapshot = data;
        let mut bitmap = Bitmap::new(&mut data);
        bitmap.set(target);

        // Every other bit must remain unchanged
        for i in 0..16 {
            if i != target {
                let byte_idx = i / 8;
                let bit_idx = i % 8;
                let original = (snapshot[byte_idx] & (1 << bit_idx)) != 0;
                assert_eq!(bitmap.get(i), original, "set() must not alter other bits");
            }
        }
        kani::cover!(target == 0, "first bit reached");
        kani::cover!(target == 15, "last bit reached");
    }

    /// Prove that find_first_free returns a genuinely free bit.
    #[kani::proof]
    #[kani::unwind(9)] // 8 bits + 1 for loop termination
    fn proof_find_first_free_correctness() {
        let b0: u8 = kani::any();
        let mut data = [b0]; // 8 bits — keeps CBMC tractable

        let bitmap = Bitmap::new(&mut data);
        if let Some(idx) = bitmap.find_first_free() {
            // The returned index must actually be free
            assert!(idx < 8, "Index must be within bitmap bounds");
            assert!(!bitmap.get(idx), "find_first_free must return a free bit");
            // All earlier indices must be set (i.e., it's truly the *first* free)
            for i in 0..idx {
                assert!(
                    bitmap.get(i),
                    "All bits before find_first_free result must be set"
                );
            }
        } else {
            // No free bit: byte must be all ones
            assert_eq!(b0, 0xFF);
        }
    }

    /// Prove that out-of-bounds get() always returns false (no panic).
    #[kani::proof]
    fn proof_get_oob_returns_false() {
        let mut data = [0xFFu8; 2]; // all set
        let index: usize = kani::any();
        kani::assume(index >= 16 && index < 64);

        let bitmap = Bitmap::new(&mut data);
        assert!(
            !bitmap.get(index),
            "Out-of-bounds get() should return false"
        );
        kani::cover!(index == 16, "first out-of-bounds index reached");
        kani::cover!(index == 63, "last probed index reached");
    }

    /// Prove that find_contiguous_free returns a range where all bits are genuinely free.
    #[kani::proof]
    #[kani::unwind(9)]
    fn proof_find_contiguous_free_correctness() {
        let b0: u8 = kani::any();
        let mut data = [b0]; // 8 bits
        let count: usize = kani::any();
        kani::assume(count > 0 && count <= 8);

        let bitmap = Bitmap::new(&mut data);
        if let Some(start) = bitmap.find_contiguous_free(count) {
            assert!(start + count <= 8);
            for i in start..start + count {
                assert!(!bitmap.get(i), "All bits in returned range must be free");
            }
        }
        kani::cover!(count == 1, "single-block request reached");
        kani::cover!(count == 8, "full-bitmap request reached");
    }

    /// Prove the wrap-around allocator scan is sound (Blueprint 1).
    ///
    /// For any symbolic bitmap and hint, `find_next_free_wrapped` must either
    /// return a genuinely free bit, skipping no free bit on its scan path, or
    /// return `None` only when the bitmap is completely allocated.
    #[kani::proof]
    #[kani::unwind(70)]
    fn proof_find_next_free_wrapped_soundness() {
        let word: u64 = kani::any();
        let data = word.to_le_bytes();
        let b = BitmapRef::new(&data);
        let hint: usize = kani::any();
        kani::assume(hint <= 64);

        if let Some(bit) = b.find_next_free_wrapped(hint) {
            assert!(bit < 64, "Returned bit must be within the bitmap");
            assert!(!b.get(bit), "Returned bit must be unallocated (0)");
            if bit >= hint {
                // Forward case: no free bit may be skipped in [hint, bit).
                for i in hint..bit {
                    assert!(b.get(i), "Skipped bit must be allocated");
                }
            } else {
                // Wrap-around case: the first free bit from 0 was returned, so
                // nothing below it is free, and nothing at/after the hint is free.
                for i in 0..bit {
                    assert!(b.get(i), "Skipped bit must be allocated");
                }
                for i in hint..64 {
                    assert!(b.get(i), "Skipped bit must be allocated");
                }
            }
            kani::cover!(bit < hint, "Wrap-around case reached");
            kani::cover!(bit >= hint, "Linear forward case reached");
        } else {
            // Exhausted: every single bit must be allocated.
            assert_eq!(word, u64::MAX, "All bits must be set if None returned");
        }
    }

    /// Formally prove that `BitmapRef::count_ones_bounded` exactly matches a byte-by-byte +
    /// tail bit-loop reference across 64-bit word boundaries, remainder bytes, partial tail
    /// bits, and out-of-range `total_bits`.
    #[kani::proof]
    #[kani::unwind(12)]
    fn proof_bitmap_count_ones_bounded_matches_naive() {
        let mut buf = [0u8; 10];
        for b in &mut buf {
            *b = kani::any();
        }
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let total_bits: usize = kani::any();
        kani::assume(total_bits <= 84);

        let bm = BitmapRef::new(&buf[..len]);
        let fast = bm.count_ones_bounded(total_bits);

        let limit = total_bits.min(len * 8);
        let full_bytes = limit / 8;
        let rem_bits = limit % 8;
        let mut expected = 0u64;
        for byte_idx in 0..full_bytes {
            expected += buf[byte_idx].count_ones() as u64;
        }
        if rem_bits > 0 {
            for bit in 0..rem_bits {
                if (buf[full_bytes] & (1u8 << bit)) != 0 {
                    expected += 1;
                }
            }
        }
        assert_eq!(fast, expected);
        kani::cover!(limit > 64 && !limit.is_multiple_of(8), "Partial word and tail bits");
        kani::cover!(total_bits > len * 8, "Clamped total_bits");
    }

    /// Formally proves that 64-bit word + remainder reverse scan `find_last_set_in_range`
    /// finds the exact highest set bit across two 64-bit words and a trailing remainder byte.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_find_last_set_in_range_soundness() {
        let buf: [u8; 17] = kani::any(); // 136 bits: 2x 64-bit words + 1 remainder byte
        let start_bit: usize = kani::any();
        let end_bit: usize = kani::any();
        let probe: usize = kani::any();
        kani::assume(start_bit <= 138);
        kani::assume(end_bit <= 138);
        kani::assume(probe < 136);

        let bm = BitmapRef::new(&buf);
        let res = bm.find_last_set_in_range(start_bit, end_bit);
        let eff_end = end_bit.min(136);

        if start_bit >= eff_end {
            assert!(res.is_none());
        } else if let Some(idx) = res {
            assert!(idx >= start_bit && idx < eff_end);
            assert!(bm.get(idx));
            if probe > idx && probe < eff_end {
                assert!(!bm.get(probe));
            }
        } else if probe >= start_bit && probe < eff_end {
            assert!(!bm.get(probe));
        }

        kani::cover!(matches!(res, Some(idx) if idx < 64), "hit in word 0");
        kani::cover!(
            matches!(res, Some(idx) if (64..128).contains(&idx)),
            "hit in word 1"
        );
        kani::cover!(
            matches!(res, Some(idx) if idx >= 128),
            "hit in remainder byte"
        );
        kani::cover!(
            res.is_none() && start_bit < 64 && eff_end > 128,
            "all free spanning both words and remainder"
        );
    }

    /// Formally prove across the entire `usize` domain that restricting the wrap-around
    /// search upper bound to `start.saturating_add(count - 1).min(limit)` accepts the exact same
    /// candidate ranges `[idx, idx + count)` as scanning `[0, limit)` and filtering `idx < start`.
    #[kani::proof]
    fn proof_find_contiguous_free_bounded_wrap_limit_soundness() {
        let limit: usize = kani::any();
        let count: usize = kani::any();
        let start: usize = kani::any();
        let idx: usize = kani::any();
        kani::assume(count >= 1 && count <= limit);
        kani::assume(start > 0 && start <= limit);

        let wrap_limit = start.saturating_add(count - 1).min(limit);
        let in_old_wrap = idx < start && idx.checked_add(count).is_some_and(|end| end <= limit);
        let in_new_wrap = idx.checked_add(count).is_some_and(|end| end <= wrap_limit);

        assert_eq!(in_new_wrap, in_old_wrap);
        assert!(wrap_limit <= limit);
        kani::cover!(in_new_wrap && idx + count > start, "wrap-around run crosses start hint");
        kani::cover!(wrap_limit < limit, "wrap-around skips redundant tail scan");
    }

    #[kani::proof_for_contract(BitmapRef::find_next_free_bounded)]
    #[kani::unwind(10)]
    fn contract_bitmap_find_next_free_bounded() {
        let buf: [u8; 8] = kani::any();
        let start: usize = kani::any();
        let limit: usize = kani::any();
        let bm = BitmapRef::new(&buf);
        let res = bm.find_next_free_bounded(start, limit);
        kani::cover!(res.is_some(), "free bit found");
        kani::cover!(res.is_none(), "no free bit in bounded range");
    }

    #[kani::proof]
    #[kani::stub_verified(BitmapRef::find_next_free_bounded)]
    fn proof_compositional_bitmap_bounded_alloc() {
        let buf: [u8; 8] = kani::any();
        let hint: usize = kani::any();
        let table_capacity: usize = kani::any();
        let bm = BitmapRef::new(&buf);
        if let Some(id) = bm.find_next_free_bounded(hint, table_capacity) {
            assert!(id < table_capacity);
            assert!(id < 64);
            assert!(!bm.get(id));
            kani::cover!(id < hint, "wrapped allocation within table capacity");
        } else {
            kani::cover!(true, "None capacity exhaustion handled cleanly");
        }
    }
}
