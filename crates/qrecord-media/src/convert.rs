//! BGRA (packed, top-down) → NV12 (BT.709, limited range) on the CPU.
//!
//! The scalar reference implementation is vectorised with SSE4.1/SSSE3 when
//! the CPU supports it (every x86-64 CPU from the last decade does); both paths
//! produce identical output and a test cross-checks them.

/// Convert tightly packed BGRA (`width * 4` stride) into NV12:
/// `width * height` luma bytes followed by interleaved U/V pairs.
/// Width and height must be even.
pub fn bgra_to_nv12(bgra: &[u8], width: u32, height: u32, out: &mut Vec<u8>) -> Result<(), String> {
    bgra_region_to_nv12(bgra, width, height, 0, 0, width, height, out)
}

/// Convert the sub-rectangle `(x, y, w, h)` of a tightly packed BGRA frame
/// (`src_w * 4` stride) into NV12. Region recording crops here, so the encoder
/// only ever sees the selected pixels. `w` and `h` must be even and non-zero.
#[allow(clippy::too_many_arguments)]
pub fn bgra_region_to_nv12(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let sw = src_w as usize;
    let (wu, hu) = (w as usize, h as usize);
    let (xu, yu) = (x as usize, y as usize);
    if wu == 0 || hu == 0 || wu % 2 != 0 || hu % 2 != 0 {
        return Err(format!(
            "NV12 region requires non-zero even dimensions, got {wu}x{hu}"
        ));
    }
    if xu + wu > sw || yu + hu > src_h as usize {
        return Err(format!(
            "region {xu},{yu} {wu}x{hu} outside source {src_w}x{src_h}"
        ));
    }
    if src.len() < sw * src_h as usize * 4 {
        return Err(format!(
            "BGRA buffer too small: {} < {}",
            src.len(),
            sw * src_h as usize * 4
        ));
    }
    let y_size = wu * hu;
    out.clear();
    out.resize(y_size + y_size / 2, 0);

    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: feature detection succeeded and the bounds were validated above.
            unsafe { convert_avx2(src, sw, xu, yu, wu, hu, out) };
            return Ok(());
        }
        if std::is_x86_feature_detected!("sse4.1") && std::is_x86_feature_detected!("ssse3") {
            // SAFETY: feature detection succeeded and the bounds were validated above.
            unsafe { convert_simd(src, sw, xu, yu, wu, hu, out) };
            return Ok(());
        }
    }
    convert_scalar(src, sw, xu, yu, wu, hu, out);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn convert_scalar(src: &[u8], sw: usize, xu: usize, yu: usize, w: usize, h: usize, out: &mut [u8]) {
    let y_size = w * h;
    let (y_plane, uv_plane) = out.split_at_mut(y_size);

    for row in 0..h {
        let src_row = ((yu + row) * sw + xu) * 4;
        let s = &src[src_row..src_row + w * 4];
        let dst = &mut y_plane[row * w..(row + 1) * w];
        for col in 0..w {
            let b = s[col * 4] as i32;
            let g = s[col * 4 + 1] as i32;
            let r = s[col * 4 + 2] as i32;
            let yy = 16 + ((47 * r + 157 * g + 16 * b + 128) >> 8);
            dst[col] = yy.clamp(0, 255) as u8;
        }
    }

    // Chroma plane: average each 2x2 block of the source region, then U/V.
    let uv_row = w; // w/2 chroma samples * 2 bytes each (w is even)
    for cy in 0..h / 2 {
        for cx in 0..w / 2 {
            let mut r = 0i32;
            let mut g = 0i32;
            let mut b = 0i32;
            for dy in 0..2 {
                let row = ((yu + cy * 2 + dy) * sw + xu) * 4;
                for dx in 0..2 {
                    let i = row + (cx * 2 + dx) * 4;
                    b += src[i] as i32;
                    g += src[i + 1] as i32;
                    r += src[i + 2] as i32;
                }
            }
            let (r, g, b) = (r >> 2, g >> 2, b >> 2);
            let u = 128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8);
            let v = 128 + ((112 * r - 102 * g - 10 * b + 128) >> 8);
            let o = cy * uv_row + cx * 2;
            uv_plane[o] = u.clamp(0, 255) as u8;
            uv_plane[o + 1] = v.clamp(0, 255) as u8;
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod simd {
    use std::arch::x86_64::*;

    /// Luma for 8 pixels (two 16-byte BGRA loads) as 8 bytes in the low half.
    #[target_feature(enable = "sse4.1,ssse3")]
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn luma8(
        px0: __m128i,
        px1: __m128i,
        mask_ff: __m128i,
        k47: __m128i,
        k157: __m128i,
        k16: __m128i,
        k128: __m128i,
    ) -> __m128i {
        let b0 = _mm_and_si128(px0, mask_ff);
        let g0 = _mm_and_si128(_mm_srli_epi32(px0, 8), mask_ff);
        let r0 = _mm_and_si128(_mm_srli_epi32(px0, 16), mask_ff);
        let a0 = _mm_add_epi32(
            _mm_add_epi32(_mm_mullo_epi32(r0, k47), _mm_mullo_epi32(g0, k157)),
            _mm_add_epi32(_mm_mullo_epi32(b0, k16), k128),
        );
        let y0 = _mm_add_epi32(_mm_srli_epi32(a0, 8), k16);

        let b1 = _mm_and_si128(px1, mask_ff);
        let g1 = _mm_and_si128(_mm_srli_epi32(px1, 8), mask_ff);
        let r1 = _mm_and_si128(_mm_srli_epi32(px1, 16), mask_ff);
        let a1 = _mm_add_epi32(
            _mm_add_epi32(_mm_mullo_epi32(r1, k47), _mm_mullo_epi32(g1, k157)),
            _mm_add_epi32(_mm_mullo_epi32(b1, k16), k128),
        );
        let y1 = _mm_add_epi32(_mm_srli_epi32(a1, 8), k16);

        let y16 = _mm_packus_epi32(y0, y1);
        _mm_packus_epi16(y16, y16)
    }

    /// Vertical sums of one channel for 4 pixels in two rows, then horizontal
    /// pair sums: lanes `[pair0, pair1, pair0, pair1]`.
    #[target_feature(enable = "sse4.1,ssse3")]
    #[inline]
    pub(super) unsafe fn chan_pair<const SHIFT: i32>(
        a: __m128i,
        b: __m128i,
        mask_ff: __m128i,
    ) -> __m128i {
        let lane = _mm_add_epi32(
            _mm_and_si128(_mm_srli_epi32(a, SHIFT), mask_ff),
            _mm_and_si128(_mm_srli_epi32(b, SHIFT), mask_ff),
        );
        _mm_hadd_epi32(lane, lane)
    }

    /// U and V for two chroma samples from horizontal channel sums (4 pixels).
    /// Returns lanes `[u0, u1, u0, u1]` and `[v0, v1, v0, v1]`.
    #[target_feature(enable = "sse4.1,ssse3")]
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn uv_pair(
        r: __m128i,
        g: __m128i,
        b: __m128i,
        k_m26: __m128i,
        k_m87: __m128i,
        k112: __m128i,
        k_m102: __m128i,
        k_m10: __m128i,
        k128: __m128i,
    ) -> (__m128i, __m128i) {
        let r = _mm_srli_epi32(r, 2);
        let g = _mm_srli_epi32(g, 2);
        let b = _mm_srli_epi32(b, 2);
        let u_acc = _mm_add_epi32(
            _mm_add_epi32(_mm_mullo_epi32(r, k_m26), _mm_mullo_epi32(g, k_m87)),
            _mm_add_epi32(_mm_mullo_epi32(b, k112), k128),
        );
        let u = _mm_add_epi32(_mm_srai_epi32(u_acc, 8), k128);
        let v_acc = _mm_add_epi32(
            _mm_sub_epi32(_mm_mullo_epi32(r, k112), _mm_mullo_epi32(g, k_m102)),
            _mm_add_epi32(_mm_mullo_epi32(b, k_m10), k128),
        );
        let v = _mm_add_epi32(_mm_srai_epi32(v_acc, 8), k128);
        (u, v)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1,ssse3")]
#[allow(clippy::too_many_arguments, unused_unsafe)]
unsafe fn convert_simd(
    src: &[u8],
    sw: usize,
    xu: usize,
    yu: usize,
    w: usize,
    h: usize,
    out: &mut [u8],
) {
    use simd::{chan_pair, luma8, uv_pair};
    use std::arch::x86_64::*;

    unsafe {
        let y_size = w * h;
        let (y_plane, uv_plane) = out.split_at_mut(y_size);
        let mask_ff = _mm_set1_epi32(0xFF);
        let k47 = _mm_set1_epi32(47);
        let k157 = _mm_set1_epi32(157);
        let k16 = _mm_set1_epi32(16);
        let k128 = _mm_set1_epi32(128);
        let k_m26 = _mm_set1_epi32(-26);
        let k_m87 = _mm_set1_epi32(-87);
        let k112 = _mm_set1_epi32(112);
        let k_m102 = _mm_set1_epi32(102); // subtracted: 112 R - 102 G - 10 B + 128
        let k_m10 = _mm_set1_epi32(-10);
        // Picks bytes 0, 2, 8, 10 of the packed u16 words (U0, U1, U2, U3)
        // into bytes 0..4 and zeroes the rest.
        let sel_mask = _mm_setr_epi8(
            0, 2, 8, 10, -128, -128, -128, -128, -128, -128, -128, -128, -128, -128, -128, -128,
        );

        for cy in (0..h).step_by(2) {
            let base_a = ((yu + cy) * sw + xu) * 4;
            let base_b = ((yu + cy + 1) * sw + xu) * 4;
            let y_dst_a = y_plane.as_mut_ptr().add(cy * w);
            let y_dst_b = y_plane.as_mut_ptr().add((cy + 1) * w);
            let uv_dst = uv_plane.as_mut_ptr().add((cy / 2) * w);

            let mut cx = 0usize;
            while cx + 8 <= w {
                let a_off = base_a + cx * 4;
                let b_off = base_b + cx * 4;
                let ax0 = _mm_loadu_si128(src.as_ptr().add(a_off) as *const __m128i);
                let ax1 = _mm_loadu_si128(src.as_ptr().add(a_off + 16) as *const __m128i);
                let bx0 = _mm_loadu_si128(src.as_ptr().add(b_off) as *const __m128i);
                let bx1 = _mm_loadu_si128(src.as_ptr().add(b_off + 16) as *const __m128i);

                let ya = luma8(ax0, ax1, mask_ff, k47, k157, k16, k128);
                let yb = luma8(bx0, bx1, mask_ff, k47, k157, k16, k128);
                _mm_storel_epi64(y_dst_a.add(cx) as *mut __m128i, ya);
                _mm_storel_epi64(y_dst_b.add(cx) as *mut __m128i, yb);

                let (u01, v01) = uv_pair(
                    chan_pair::<16>(ax0, bx0, mask_ff),
                    chan_pair::<8>(ax0, bx0, mask_ff),
                    chan_pair::<0>(ax0, bx0, mask_ff),
                    k_m26,
                    k_m87,
                    k112,
                    k_m102,
                    k_m10,
                    k128,
                );
                let (u23, v23) = uv_pair(
                    chan_pair::<16>(ax1, bx1, mask_ff),
                    chan_pair::<8>(ax1, bx1, mask_ff),
                    chan_pair::<0>(ax1, bx1, mask_ff),
                    k_m26,
                    k_m87,
                    k112,
                    k_m102,
                    k_m10,
                    k128,
                );
                let u16 = _mm_packus_epi32(u01, u23);
                let v16 = _mm_packus_epi32(v01, v23);
                let u_sel = _mm_shuffle_epi8(u16, sel_mask);
                let v_sel = _mm_shuffle_epi8(v16, sel_mask);
                let uv = _mm_unpacklo_epi8(u_sel, v_sel);
                _mm_storel_epi64(uv_dst.add(cx) as *mut __m128i, uv);
                cx += 8;
            }

            // Tail pixels (w is even, so 0/2/4/6 remain): scalar 2x2 blocks.
            while cx < w {
                for dx in 0..2usize {
                    let i = cx + dx;
                    for (base, dst) in [(base_a, y_dst_a), (base_b, y_dst_b)] {
                        let p = base + i * 4;
                        let b = *src.get_unchecked(p) as i32;
                        let g = *src.get_unchecked(p + 1) as i32;
                        let r = *src.get_unchecked(p + 2) as i32;
                        let yy = 16 + ((47 * r + 157 * g + 16 * b + 128) >> 8);
                        *dst.add(i) = yy.clamp(0, 255) as u8;
                    }
                }
                let (mut sr, mut sg, mut sb) = (0i32, 0i32, 0i32);
                for base in [base_a, base_b] {
                    for dx in 0..2usize {
                        let p = base + (cx + dx) * 4;
                        sb += *src.get_unchecked(p) as i32;
                        sg += *src.get_unchecked(p + 1) as i32;
                        sr += *src.get_unchecked(p + 2) as i32;
                    }
                }
                let (r, g, b) = (sr >> 2, sg >> 2, sb >> 2);
                let u = 128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8);
                let v = 128 + ((112 * r - 102 * g - 10 * b + 128) >> 8);
                *uv_dst.add(cx) = u.clamp(0, 255) as u8;
                *uv_dst.add(cx + 1) = v.clamp(0, 255) as u8;
                cx += 2;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    /// Luma for 8 pixels (one 32-byte BGRA load) as 8 bytes in the low half.
    #[target_feature(enable = "avx2,ssse3,sse4.1")]
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn luma8(
        px: __m256i,
        mask_ff: __m256i,
        k47: __m256i,
        k157: __m256i,
        k16: __m256i,
        k128: __m256i,
    ) -> __m128i {
        let b = _mm256_and_si256(px, mask_ff);
        let g = _mm256_and_si256(_mm256_srli_epi32(px, 8), mask_ff);
        let r = _mm256_and_si256(_mm256_srli_epi32(px, 16), mask_ff);
        let a = _mm256_add_epi32(
            _mm256_add_epi32(_mm256_mullo_epi32(r, k47), _mm256_mullo_epi32(g, k157)),
            _mm256_add_epi32(_mm256_mullo_epi32(b, k16), k128),
        );
        let y = _mm256_add_epi32(_mm256_srli_epi32(a, 8), k16);
        let lo = _mm256_castsi256_si128(y);
        let hi = _mm256_extracti128_si256(y, 1);
        let y16 = _mm_packus_epi32(lo, hi);
        _mm_packus_epi16(y16, y16)
    }

    /// Vertical sums of one channel for 8 pixels in two rows, then horizontal
    /// pair sums. Valid lanes: `[pair0, pair1, -, -, pair2, pair3, -, -]`.
    #[target_feature(enable = "avx2,ssse3,sse4.1")]
    #[inline]
    pub(super) unsafe fn chan_pair<const SHIFT: i32>(
        a: __m256i,
        b: __m256i,
        mask_ff: __m256i,
    ) -> __m256i {
        let lane = _mm256_add_epi32(
            _mm256_and_si256(_mm256_srli_epi32(a, SHIFT), mask_ff),
            _mm256_and_si256(_mm256_srli_epi32(b, SHIFT), mask_ff),
        );
        _mm256_hadd_epi32(lane, lane)
    }

    /// U and V for four chroma samples (8 pixels) in valid lanes 0,1,4,5.
    #[target_feature(enable = "avx2,ssse3,sse4.1")]
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn uv_pair(
        r: __m256i,
        g: __m256i,
        b: __m256i,
        k_m26: __m256i,
        k_m87: __m256i,
        k112: __m256i,
        k102: __m256i,
        k_m10: __m256i,
        k128: __m256i,
    ) -> (__m256i, __m256i) {
        let r = _mm256_srli_epi32(r, 2);
        let g = _mm256_srli_epi32(g, 2);
        let b = _mm256_srli_epi32(b, 2);
        let u_acc = _mm256_add_epi32(
            _mm256_add_epi32(_mm256_mullo_epi32(r, k_m26), _mm256_mullo_epi32(g, k_m87)),
            _mm256_add_epi32(_mm256_mullo_epi32(b, k112), k128),
        );
        let u = _mm256_add_epi32(_mm256_srai_epi32(u_acc, 8), k128);
        let v_acc = _mm256_add_epi32(
            _mm256_sub_epi32(_mm256_mullo_epi32(r, k112), _mm256_mullo_epi32(g, k102)),
            _mm256_add_epi32(_mm256_mullo_epi32(b, k_m10), k128),
        );
        let v = _mm256_add_epi32(_mm256_srai_epi32(v_acc, 8), k128);
        (u, v)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,ssse3,sse4.1")]
#[allow(clippy::too_many_arguments)]
unsafe fn convert_avx2(
    src: &[u8],
    sw: usize,
    xu: usize,
    yu: usize,
    w: usize,
    h: usize,
    out: &mut [u8],
) {
    use avx2::{chan_pair, luma8, uv_pair};
    use std::arch::x86_64::*;

    unsafe {
        let y_size = w * h;
        let (y_plane, uv_plane) = out.split_at_mut(y_size);
        let mask_ff = _mm256_set1_epi32(0xFF);
        let k47 = _mm256_set1_epi32(47);
        let k157 = _mm256_set1_epi32(157);
        let k16 = _mm256_set1_epi32(16);
        let k128 = _mm256_set1_epi32(128);
        let k_m26 = _mm256_set1_epi32(-26);
        let k_m87 = _mm256_set1_epi32(-87);
        let k112 = _mm256_set1_epi32(112);
        let k102 = _mm256_set1_epi32(102);
        let k_m10 = _mm256_set1_epi32(-10);
        // Gather valid chroma lanes 0,1,4,5 into the low 128 bits.
        let gather = _mm256_setr_epi32(0, 1, 4, 5, 0, 1, 4, 5);
        // Packed u16 words [U0,U1,U2,U3,...] -> low bytes 0,2,4,6 into bytes 0..4.
        let sel_mask = _mm_setr_epi8(
            0, 2, 4, 6, -128, -128, -128, -128, -128, -128, -128, -128, -128, -128, -128, -128,
        );

        for cy in (0..h).step_by(2) {
            let base_a = ((yu + cy) * sw + xu) * 4;
            let base_b = ((yu + cy + 1) * sw + xu) * 4;
            let y_dst_a = y_plane.as_mut_ptr().add(cy * w);
            let y_dst_b = y_plane.as_mut_ptr().add((cy + 1) * w);
            let uv_dst = uv_plane.as_mut_ptr().add((cy / 2) * w);

            let mut cx = 0usize;
            while cx + 8 <= w {
                let a_off = base_a + cx * 4;
                let b_off = base_b + cx * 4;
                let ax = _mm256_loadu_si256(src.as_ptr().add(a_off) as *const __m256i);
                let bx = _mm256_loadu_si256(src.as_ptr().add(b_off) as *const __m256i);

                let ya = luma8(ax, mask_ff, k47, k157, k16, k128);
                let yb = luma8(bx, mask_ff, k47, k157, k16, k128);
                _mm_storel_epi64(y_dst_a.add(cx) as *mut __m128i, ya);
                _mm_storel_epi64(y_dst_b.add(cx) as *mut __m128i, yb);

                let (u, v) = uv_pair(
                    chan_pair::<16>(ax, bx, mask_ff),
                    chan_pair::<8>(ax, bx, mask_ff),
                    chan_pair::<0>(ax, bx, mask_ff),
                    k_m26,
                    k_m87,
                    k112,
                    k102,
                    k_m10,
                    k128,
                );
                let u_lo = _mm256_castsi256_si128(_mm256_permutevar8x32_epi32(u, gather));
                let v_lo = _mm256_castsi256_si128(_mm256_permutevar8x32_epi32(v, gather));
                let u16 = _mm_packus_epi32(u_lo, u_lo);
                let v16 = _mm_packus_epi32(v_lo, v_lo);
                let u_sel = _mm_shuffle_epi8(u16, sel_mask);
                let v_sel = _mm_shuffle_epi8(v16, sel_mask);
                let uv = _mm_unpacklo_epi8(u_sel, v_sel);
                _mm_storel_epi64(uv_dst.add(cx) as *mut __m128i, uv);
                cx += 8;
            }

            // Tail pixels (w is even, so 0/2/4/6 remain): scalar 2x2 blocks.
            while cx < w {
                for dx in 0..2usize {
                    let i = cx + dx;
                    for (base, dst) in [(base_a, y_dst_a), (base_b, y_dst_b)] {
                        let p = base + i * 4;
                        let b = *src.get_unchecked(p) as i32;
                        let g = *src.get_unchecked(p + 1) as i32;
                        let r = *src.get_unchecked(p + 2) as i32;
                        let yy = 16 + ((47 * r + 157 * g + 16 * b + 128) >> 8);
                        *dst.add(i) = yy.clamp(0, 255) as u8;
                    }
                }
                let (mut sr, mut sg, mut sb) = (0i32, 0i32, 0i32);
                for base in [base_a, base_b] {
                    for dx in 0..2usize {
                        let p = base + (cx + dx) * 4;
                        sb += *src.get_unchecked(p) as i32;
                        sg += *src.get_unchecked(p + 1) as i32;
                        sr += *src.get_unchecked(p + 2) as i32;
                    }
                }
                let (r, g, b) = (sr >> 2, sg >> 2, sb >> 2);
                let u = 128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8);
                let v = 128 + ((112 * r - 102 * g - 10 * b + 128) >> 8);
                *uv_dst.add(cx) = u.clamp(0, 255) as u8;
                *uv_dst.add(cx + 1) = v.clamp(0, 255) as u8;
                cx += 2;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn black_and_white_map_to_limited_range() {
        let mut out = Vec::new();
        let black = vec![0u8; 4 * 4 * 4];
        bgra_to_nv12(&black, 4, 4, &mut out).unwrap();
        assert_eq!(out.len(), 4 * 4 + 2 * 2 * 2);
        assert_eq!(out[0], 16, "black luma");
        assert_eq!(out[16], 128, "black U");
        assert_eq!(out[17], 128, "black V");

        let white = vec![255u8; 4 * 4 * 4];
        bgra_to_nv12(&white, 4, 4, &mut out).unwrap();
        assert!((out[0] as i32 - 235).abs() <= 1, "white luma {}", out[0]);
        assert!((out[16] as i32 - 128).abs() <= 1);
    }

    #[test]
    fn odd_dimensions_are_rejected() {
        let mut out = Vec::new();
        assert!(bgra_to_nv12(&vec![0u8; 4 * 3 * 4], 3, 4, &mut out).is_err());
    }

    #[test]
    fn region_crop_extracts_the_right_pixels() {
        let mut src = vec![0u8; 8 * 8 * 4];
        for y in 0..8usize {
            for x in 4..8usize {
                let i = (y * 8 + x) * 4;
                src[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let mut white = Vec::new();
        bgra_region_to_nv12(&src, 8, 8, 4, 0, 4, 4, &mut white).unwrap();
        assert_eq!(white.len(), 4 * 4 + 2 * 2 * 2);
        assert!(
            white[..16].iter().all(|&v| (v as i32 - 235).abs() <= 1),
            "cropped region should be all white: {:?}",
            &white[..16]
        );

        let mut black = Vec::new();
        bgra_region_to_nv12(&src, 8, 8, 0, 0, 4, 4, &mut black).unwrap();
        assert!(
            black[..16].iter().all(|&v| v == 16),
            "left region should be all black"
        );

        assert!(bgra_region_to_nv12(&src, 8, 8, 6, 0, 4, 4, &mut white).is_err());
        assert!(bgra_region_to_nv12(&src, 8, 8, 0, 0, 3, 4, &mut white).is_err());
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn simd_matches_scalar() {
        let (sw, sh) = (37usize, 29usize);
        let mut src = vec![0u8; sw * sh * 4];
        let mut state = 0x1234_5678u32;
        for b in src.iter_mut() {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            *b = (state >> 24) as u8;
        }
        for (x, y, w, h) in [
            (0usize, 0usize, 2usize, 2usize),
            (0, 0, 8, 2),
            (0, 0, 16, 2),
            (1, 0, 10, 4),
            (1, 3, 18, 10),
            (0, 1, 36, 28),
        ] {
            let mut scalar_out = vec![0u8; w * h * 3 / 2];
            convert_scalar(&src, sw, x, y, w, h, &mut scalar_out);
            let mut simd_out = vec![0u8; w * h * 3 / 2];
            if std::is_x86_feature_detected!("sse4.1") && std::is_x86_feature_detected!("ssse3") {
                unsafe { convert_simd(&src, sw, x, y, w, h, &mut simd_out) };
                assert_eq!(
                    simd_out, scalar_out,
                    "sse mismatch for region {x},{y} {w}x{h}"
                );
            }
            if std::is_x86_feature_detected!("avx2") {
                let mut avx_out = vec![0u8; w * h * 3 / 2];
                unsafe { convert_avx2(&src, sw, x, y, w, h, &mut avx_out) };
                assert_eq!(
                    avx_out, scalar_out,
                    "avx2 mismatch for region {x},{y} {w}x{h}"
                );
            }
        }
    }
}
