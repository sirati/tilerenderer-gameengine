//! Fast parallel SWAR blank-margin and corner-cut calculation for
//! [`tile_render::AtlasGrowth`], matching `tile_render::AtlasGrowth::trim_blank`
//! bit-for-bit while avoiding byte-by-byte scanning over large transparent
//! regions and avoiding `BlitPageIndex` lookups when sprites already know
//! their source blit.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use tile_render::{AtlasGrowth, BlitPixels, IndexImage, RgbaImage};
use tile_render_shared::SpriteDesc;

#[derive(Copy, Clone)]
struct PaletteTable<'a> {
    base: &'a [u32],
    extra: &'a [u32],
}

impl<'a> PaletteTable<'a> {
    fn pair(base: &'a [u32], extra: &'a [u32]) -> Self {
        Self { base, extra }
    }

    fn row(&self, row: u32) -> Option<[u32; 256]> {
        let size = tile_render_shared::PALETTE_SIZE as usize;
        let start = row as usize * size;
        let total = self.base.len() + self.extra.len();
        if start + size > total {
            return None;
        }
        let mut out = [0u32; 256];
        if start + size <= self.base.len() {
            out.copy_from_slice(&self.base[start..start + size]);
        } else if start >= self.base.len() {
            let s = start - self.base.len();
            out.copy_from_slice(&self.extra[s..s + size]);
        } else {
            let from_base = self.base.len() - start;
            out[..from_base].copy_from_slice(&self.base[start..]);
            out[from_base..].copy_from_slice(&self.extra[..size - from_base]);
        }
        Some(out)
    }

    fn named_alpha(&self, first_named: u32) -> [(bool, bool); 256] {
        let size = tile_render_shared::PALETTE_SIZE as usize;
        let start = first_named as usize * size;
        let mut out = [(true, true); 256];
        let mut pos = start;
        if pos < self.base.len() {
            for &c in &self.base[pos..] {
                let i = (pos - start) % size;
                let a = c >> 24;
                out[i].0 &= a == 0 || a == 255;
                out[i].1 &= a == 255;
                pos += 1;
            }
        }
        let extra_start = pos.saturating_sub(self.base.len());
        if extra_start < self.extra.len() {
            for &c in &self.extra[extra_start..] {
                let i = (pos - start) % size;
                let a = c >> 24;
                out[i].0 &= a == 0 || a == 255;
                out[i].1 &= a == 255;
                pos += 1;
            }
        }
        out
    }
}

struct PaletteLut {
    valid: bool,
    /// Bit 0: clear, bit 1: not binary, bit 2: not opaque.
    lut: [u8; 256],
    pal_not_binary: bool,
    pal_not_opaque: bool,
    clear_kind: u8,
    single_clear: u8,
    /// Byte value known to be clear (e.g. `255` in Civ III sprites) for 8-byte
    /// SWAR fast skipping even when multiple indices are clear.
    fast_clear_word: Option<u64>,
    /// Optional contiguous opaque range `[lo, hi]` (inclusive) when all
    /// non-clear indices lie in one range (e.g. Civ III shadows `240..=254`,
    /// smoke `224..=239`, body `0..=223`).
    opaque_range: Option<(u8, u8)>,
}

impl PaletteLut {
    fn invalid() -> Self {
        Self {
            valid: false,
            lut: [0; 256],
            pal_not_binary: false,
            pal_not_opaque: false,
            clear_kind: 0,
            single_clear: 0,
            fast_clear_word: None,
            opaque_range: None,
        }
    }

    fn new(entries: &[u32; 256], named: &[(bool, bool); 256], remap: u32) -> Self {
        let (lo, hi) = (remap & 0xFFFF, remap >> 16);
        let mut lut = [0u8; 256];
        let (mut pal_not_binary, mut pal_not_opaque) = (false, false);
        let mut clear_count = 0u32;
        let mut single_clear = 0u8;
        let mut non_clear_min = 256u32;
        let mut non_clear_max = 0u32;
        let mut non_clear_count = 0u32;
        for i in 0..256u32 {
            let a = entries[i as usize] >> 24;
            let in_remap = i >= lo && i < hi;
            let clear = !in_remap && a == 0;
            let (b, o) = if in_remap {
                (named[i as usize].0 && (a == 0 || a == 255), named[i as usize].1 && a == 255)
            } else {
                (a == 0 || a == 255, a == 255)
            };
            let mut flags = 0u8;
            if clear {
                flags |= 1;
                clear_count += 1;
                single_clear = i as u8;
            } else {
                non_clear_min = non_clear_min.min(i);
                non_clear_max = non_clear_max.max(i);
                non_clear_count += 1;
            }
            if !b {
                flags |= 2;
                pal_not_binary = true;
            }
            if !o {
                flags |= 4;
                pal_not_opaque = true;
            }
            lut[i as usize] = flags;
        }
        let clear_kind = match clear_count {
            0 => 0,
            1 => 1,
            _ => 2,
        };
        let fast_clear_word = if clear_kind == 1 {
            Some(u64::from_ne_bytes([single_clear; 8]))
        } else if lut[255] & 1 != 0 {
            Some(u64::MAX)
        } else if lut[0] & 1 != 0 {
            Some(0)
        } else {
            None
        };
        let opaque_range = if non_clear_count > 0 && non_clear_max - non_clear_min + 1 == non_clear_count {
            Some((non_clear_min as u8, non_clear_max as u8))
        } else {
            None
        };
        Self {
            valid: true,
            lut,
            pal_not_binary,
            pal_not_opaque,
            clear_kind,
            single_clear,
            fast_clear_word,
            opaque_range,
        }
    }
}

#[inline]
fn find_first_rgba(row: &[[u8; 4]]) -> Option<usize> {
    let mut i = 0;
    let n = row.len();
    while i + 4 <= n {
        if (row[i][3] | row[i + 1][3] | row[i + 2][3] | row[i + 3][3]) != 0 {
            if row[i][3] != 0 { return Some(i); }
            if row[i + 1][3] != 0 { return Some(i + 1); }
            if row[i + 2][3] != 0 { return Some(i + 2); }
            return Some(i + 3);
        }
        i += 4;
    }
    while i < n {
        if row[i][3] != 0 {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn find_last_rgba(row: &[[u8; 4]], first: usize) -> usize {
    let mut i = row.len();
    while i >= first + 4 {
        i -= 4;
        if (row[i][3] | row[i + 1][3] | row[i + 2][3] | row[i + 3][3]) != 0 {
            if row[i + 3][3] != 0 { return i + 3; }
            if row[i + 2][3] != 0 { return i + 2; }
            if row[i + 1][3] != 0 { return i + 1; }
            return i;
        }
    }
    while i > first {
        i -= 1;
        if row[i][3] != 0 {
            return i;
        }
    }
    first
}

#[inline]
fn find_first_indexed(row: &[u8], pl: &PaletteLut) -> Option<usize> {
    let n = row.len();
    let mut i = 0usize;
    if let Some(skip_word) = pl.fast_clear_word {
        while i + 8 <= n {
            let w = u64::from_ne_bytes(row[i..i + 8].try_into().unwrap());
            if w != skip_word {
                if let Some((lo, hi)) = pl.opaque_range {
                    for j in i..i + 8 {
                        let b = row[j];
                        if b >= lo && b <= hi {
                            return Some(j);
                        }
                    }
                } else {
                    for j in i..i + 8 {
                        if pl.lut[row[j] as usize] & 1 == 0 {
                            return Some(j);
                        }
                    }
                }
            }
            i += 8;
        }
    }
    if let Some((lo, hi)) = pl.opaque_range {
        while i < n {
            let b = row[i];
            if b >= lo && b <= hi {
                return Some(i);
            }
            i += 1;
        }
    } else if pl.clear_kind == 1 {
        let sc = pl.single_clear;
        while i < n {
            if row[i] != sc {
                return Some(i);
            }
            i += 1;
        }
    } else {
        while i < n {
            if pl.lut[row[i] as usize] & 1 == 0 {
                return Some(i);
            }
            i += 1;
        }
    }
    None
}

#[inline]
fn find_last_indexed(row: &[u8], first: usize, pl: &PaletteLut) -> usize {
    let mut i = row.len();
    if let Some(skip_word) = pl.fast_clear_word {
        while i >= first + 8 {
            i -= 8;
            let w = u64::from_ne_bytes(row[i..i + 8].try_into().unwrap());
            if w != skip_word {
                if let Some((lo, hi)) = pl.opaque_range {
                    for j in (i..i + 8).rev() {
                        let b = row[j];
                        if b >= lo && b <= hi {
                            return j;
                        }
                    }
                } else {
                    for j in (i..i + 8).rev() {
                        if pl.lut[row[j] as usize] & 1 == 0 {
                            return j;
                        }
                    }
                }
            }
        }
    }
    if let Some((lo, hi)) = pl.opaque_range {
        while i > first {
            i -= 1;
            let b = row[i];
            if b >= lo && b <= hi {
                return i;
            }
        }
    } else if pl.clear_kind == 1 {
        let sc = pl.single_clear;
        while i > first {
            i -= 1;
            if row[i] != sc {
                return i;
            }
        }
    } else {
        while i > first {
            i -= 1;
            if pl.lut[row[i] as usize] & 1 == 0 {
                return i;
            }
        }
    }
    first
}

fn margins_fast(
    s: &SpriteDesc,
    pl: Option<&PaletteLut>,
    rgba: Option<(&RgbaImage, u32, u32)>,
    index: Option<(&IndexImage, u32, u32)>,
) -> (u32, u32) {
    let (w, h) = (s.width, s.height);
    if w == 0 || h == 0 {
        return (0, 0);
    }
    let (mut top, mut bottom_y, mut min_x, mut max_x) = (h, 0u32, w, 0u32);
    let (mut binary, mut opaque) = (true, true);
    let mut c = [u32::MAX; 4];

    if s.palette == 0 {
        let Some((page, x0, y0)) = rgba.filter(|(p, x0, y0)| x0 + w <= p.width && y0 + h <= p.height) else {
            return (0, 0);
        };
        let stride = page.width as usize;
        let x0 = x0 as usize;
        let wu = w as usize;
        for y in 0..h {
            let start = (y0 + y) as usize * stride + x0;
            let row = &page.pixels[start..start + wu];
            let Some(first) = find_first_rgba(row) else {
                opaque = false;
                continue;
            };
            let last = find_last_rgba(row, first);
            let (first_x, last_x) = (first as u32, last as u32);
            if top == h {
                top = y;
            }
            bottom_y = y;
            if first_x < min_x {
                min_x = first_x;
            }
            if last_x > max_x {
                max_x = last_x;
            }
            c[0] = c[0].min(first_x + 2 * y + 1);
            c[1] = c[1].min(w - last_x + 2 * y);
            c[2] = c[2].min(w - last_x + 2 * h - 2 * y - 2);
            c[3] = c[3].min(first_x + 2 * h - 2 * y - 1);
            if first_x > 0 || last_x + 1 < w {
                opaque = false;
            }
            if binary || opaque {
                for px in &row[first..=last] {
                    let a = px[3];
                    if a != 255 {
                        opaque = false;
                        if a != 0 {
                            binary = false;
                            break;
                        }
                    }
                }
            }
        }
    } else {
        let Some((page, x0, y0)) = index.filter(|(p, x0, y0)| x0 + w <= p.width && y0 + h <= p.height) else {
            return (0, 0);
        };
        let Some(pl) = pl.filter(|l| l.valid) else {
            return (0, 0);
        };
        let lut = &pl.lut;
        let stride = page.width as usize;
        let x0 = x0 as usize;
        let wu = w as usize;
        if pl.clear_kind == 0 {
            if pl.pal_not_binary || pl.pal_not_opaque {
                for y in 0..h {
                    if !((binary && pl.pal_not_binary) || (opaque && pl.pal_not_opaque)) {
                        break;
                    }
                    let start = (y0 + y) as usize * stride + x0;
                    let row = &page.pixels[start..start + wu];
                    if binary && pl.pal_not_binary && opaque && pl.pal_not_opaque {
                        let mut acc = 0u8;
                        for &idx in row {
                            acc |= lut[idx as usize];
                        }
                        if acc & 2 != 0 {
                            binary = false;
                        }
                        if acc & 4 != 0 {
                            opaque = false;
                        }
                    } else if binary && pl.pal_not_binary {
                        if row.iter().any(|&idx| lut[idx as usize] & 2 != 0) {
                            binary = false;
                        }
                    } else if opaque && pl.pal_not_opaque {
                        if row.iter().any(|&idx| lut[idx as usize] & 4 != 0) {
                            opaque = false;
                        }
                    }
                }
            }
            let flags = if binary { tile_render_shared::BLANK_BINARY } else { 0 }
                | if opaque { tile_render_shared::BLANK_OPAQUE } else { 0 };
            return (flags, tile_render_shared::corner_cuts([1, 1, 1, 1], w, h));
        }
        for y in 0..h {
            let start = (y0 + y) as usize * stride + x0;
            let row = &page.pixels[start..start + wu];
            let Some(first) = find_first_indexed(row, pl) else {
                opaque = false;
                continue;
            };
            let last = find_last_indexed(row, first, pl);
            let (first_x, last_x) = (first as u32, last as u32);
            if top == h {
                top = y;
            }
            bottom_y = y;
            if first_x < min_x {
                min_x = first_x;
            }
            if last_x > max_x {
                max_x = last_x;
            }
            c[0] = c[0].min(first_x + 2 * y + 1);
            c[1] = c[1].min(w - last_x + 2 * y);
            c[2] = c[2].min(w - last_x + 2 * h - 2 * y - 2);
            c[3] = c[3].min(first_x + 2 * h - 2 * y - 1);
            if first_x > 0 || last_x + 1 < w {
                opaque = false;
            }
            let need_bin = binary && pl.pal_not_binary;
            let need_opq = opaque && pl.pal_not_opaque;
            if need_bin && need_opq {
                let mut acc = 0u8;
                for &idx in &row[first..=last] {
                    acc |= lut[idx as usize];
                }
                if acc & 2 != 0 {
                    binary = false;
                }
                if acc & 4 != 0 {
                    opaque = false;
                }
            } else if need_bin {
                if row[first..=last].iter().any(|&idx| lut[idx as usize] & 2 != 0) {
                    binary = false;
                }
            } else if need_opq {
                if row[first..=last].iter().any(|&idx| lut[idx as usize] & 4 != 0) {
                    opaque = false;
                }
            }
        }
    }

    let flags = if binary { tile_render_shared::BLANK_BINARY } else { 0 }
        | if opaque { tile_render_shared::BLANK_OPAQUE } else { 0 }
        | if top == h { tile_render_shared::BLANK_EMPTY } else { 0 };
    if top == h {
        return (tile_render_shared::blank_margins(w, h, w, h) | flags, 0);
    }
    let cuts = tile_render_shared::corner_cuts(c, w, h);
    let bottom = h - 1 - bottom_y;
    let right = w - 1 - max_x;
    (tile_render_shared::blank_margins(min_x, top, right, bottom) | flags, cuts)
}

struct BlitPageIndex {
    rects: Vec<(u32, u32, u32, u32, usize)>,
    prefix_max_y_end: Vec<u32>,
}

impl BlitPageIndex {
    fn find(&self, x: u32, y: u32, w: u32, h: u32) -> Option<usize> {
        let x_end = x + w;
        let y_end = y + h;
        let upper = self.rects.partition_point(|r| r.0 <= y);
        let mut best: Option<usize> = None;
        for i in (0..upper).rev() {
            if self.prefix_max_y_end[i] < y_end {
                break;
            }
            let (_, ry_end, rx, rx_end, idx) = self.rects[i];
            if ry_end >= y_end && rx <= x && rx_end >= x_end {
                best = Some(best.map_or(idx, |b| b.min(idx)));
            }
        }
        best
    }
}

/// Bit-exact parallel SWAR replacement for `AtlasGrowth::trim_blank`.
pub(crate) fn trim_growth_blank(
    atlas: &mut AtlasGrowth,
    base_palettes: &[u32],
    named_palettes: u32,
) {
    if atlas.sprites.is_empty() || atlas.blits.is_empty() {
        return;
    }
    let table = PaletteTable::pair(base_palettes, &atlas.palettes);
    let named = table.named_alpha(named_palettes);

    let mut exact: HashMap<(bool, u32, u32, u32), usize> = HashMap::with_capacity(atlas.blits.len());
    for (idx, b) in atlas.blits.iter().enumerate() {
        let is_rgba = matches!(b.pixels, BlitPixels::Rgba(_));
        exact.entry((is_rgba, b.page, b.x, b.y)).or_insert(idx);
    }

    let mut found: HashMap<[u32; 7], usize> = HashMap::with_capacity(atlas.sprites.len());
    let mut unique: Vec<(SpriteDesc, Option<usize>)> = Vec::with_capacity(atlas.sprites.len());
    let mut map: Vec<usize> = Vec::with_capacity(atlas.sprites.len());
    let mut luts: HashMap<(u32, u32), PaletteLut> = HashMap::new();
    let mut any_miss = false;

    for &s in &atlas.sprites {
        let key = [s.page, s.atlas_x, s.atlas_y, s.width, s.height, s.palette, s.remap];
        let idx = *found.entry(key).or_insert_with(|| {
            if s.palette != 0 {
                luts.entry((s.palette, s.remap)).or_insert_with(|| {
                    table
                        .row(s.palette)
                        .map_or_else(PaletteLut::invalid, |entries| PaletteLut::new(&entries, &named, s.remap))
                });
            }
            let is_rgba = s.palette == 0;
            let exact_hit = exact
                .get(&(is_rgba, s.page, s.atlas_x, s.atlas_y))
                .copied()
                .filter(|&i| {
                    let (bw, bh) = match &atlas.blits[i].pixels {
                        BlitPixels::Rgba(img) => (img.width, img.height),
                        BlitPixels::Index(img) => (img.width, img.height),
                    };
                    s.width <= bw && s.height <= bh
                });
            if exact_hit.is_none() {
                any_miss = true;
            }
            let id = unique.len();
            unique.push((s, exact_hit));
            id
        });
        map.push(idx);
    }

    if any_miss {
        let mut by_page_raw: HashMap<(bool, u32), Vec<(u32, u32, u32, u32, usize)>> = HashMap::new();
        for (idx, b) in atlas.blits.iter().enumerate() {
            let (is_rgba, bw, bh) = match &b.pixels {
                BlitPixels::Rgba(i) => (true, i.width, i.height),
                BlitPixels::Index(i) => (false, i.width, i.height),
            };
            by_page_raw
                .entry((is_rgba, b.page))
                .or_default()
                .push((b.y, b.y + bh, b.x, b.x + bw, idx));
        }
        let by_page: HashMap<(bool, u32), BlitPageIndex> = by_page_raw
            .into_iter()
            .map(|(k, mut rects)| {
                rects.sort_unstable_by_key(|r| (r.0, r.2, r.4));
                let mut prefix_max_y_end = Vec::with_capacity(rects.len());
                let mut max_y = 0u32;
                for r in &rects {
                    max_y = max_y.max(r.1);
                    prefix_max_y_end.push(max_y);
                }
                (k, BlitPageIndex { rects, prefix_max_y_end })
            })
            .collect();
        for (s, hit) in &mut unique {
            if hit.is_none() {
                *hit = by_page
                    .get(&(s.palette == 0, s.page))
                    .and_then(|p| p.find(s.atlas_x, s.atlas_y, s.width, s.height));
            }
        }
    }

    let blits = &atlas.blits;
    let eval = |(s, blit_idx): &(SpriteDesc, Option<usize>)| -> (u32, u32) {
        let is_rgba = s.palette == 0;
        let (rgba, index) = match blit_idx.map(|i| &blits[i]) {
            Some(b) => match &b.pixels {
                BlitPixels::Rgba(i) if is_rgba => (Some((i, s.atlas_x - b.x, s.atlas_y - b.y)), None),
                BlitPixels::Index(i) if !is_rgba => (None, Some((i, s.atlas_x - b.x, s.atlas_y - b.y))),
                _ => (None, None),
            },
            None => (None, None),
        };
        let lut = if !is_rgba { luts.get(&(s.palette, s.remap)) } else { None };
        margins_fast(s, lut, rgba, index)
    };

    let results: Vec<(u32, u32)> = if unique.len() < 64 {
        unique.iter().map(eval).collect()
    } else {
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(16)
            .min(unique.len() / 32)
            .max(1);
        if threads <= 1 {
            unique.iter().map(eval).collect()
        } else {
            let mut out = vec![(0u32, 0u32); unique.len()];
            // Dynamic batch stealing (64 sprites per batch) for load balance
            // across wildly varying sprite sizes (e.g. 8x12 glyphs vs 240x240 units),
            // returning per-worker vectors with zero locks.
            let batch = 64usize;
            let n_batches = unique.len().div_ceil(batch);
            let next = AtomicUsize::new(0);
            let unique_ref = &unique;
            let partials: Vec<Vec<(usize, Vec<(u32, u32)>)>> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(threads);
                for _ in 0..threads {
                    let next = &next;
                    let eval = &eval;
                    handles.push(scope.spawn(move || {
                        let mut local = Vec::new();
                        loop {
                            let bi = next.fetch_add(1, Ordering::Relaxed);
                            if bi >= n_batches {
                                break;
                            }
                            let start = bi * batch;
                            let end = (start + batch).min(unique_ref.len());
                            let mut vals = Vec::with_capacity(end - start);
                            for item in &unique_ref[start..end] {
                                vals.push(eval(item));
                            }
                            local.push((start, vals));
                        }
                        local
                    }));
                }
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for local in partials {
                for (start, vals) in local {
                    out[start..start + vals.len()].copy_from_slice(&vals);
                }
            }
            out
        }
    };

    for (s, idx) in atlas.sprites.iter_mut().zip(map) {
        (s.blank, s.cuts) = results[idx];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tile_render::{Blit, atlas::sprite_at};

    #[test]
    fn fast_swar_trim_matches_tile_render_bit_for_bit() {
        let mut pal = vec![0u32; 4 * 256];
        // Row 1: Civ3 unit body style (0..223 opaque, 224..255 clear, remap 0..64)
        for i in 0..224 {
            pal[256 + i] = u32::from_le_bytes([i as u8, 100, 50, 255]);
        }
        // Row 2: Civ3 unit shadow style (240..254 opaque, rest clear)
        for i in 240..=254 {
            pal[512 + i] = u32::from_le_bytes([(i - 239) as u8, 0, 0, 255]);
        }
        // Row 3: translucent alpha + single clear index 255
        for i in 0..255 {
            pal[768 + i] = u32::from_le_bytes([i as u8, 20, 30, if i % 3 == 0 { 128 } else { 255 }]);
        }
        let idx_img = IndexImage::from_fn(140, 140, |x, y| {
            if (33..107).contains(&x) && (21..119).contains(&y) {
                if (x + y) % 17 == 0 { 245 } else { ((x * 3 + y * 5) % 220) as u8 }
            } else {
                255
            }
        });
        let rgba_img = RgbaImage::from_fn(96, 48, |x, y| {
            if (13..81).contains(&x) && (7..39).contains(&y) {
                [x as u8, y as u8, 200, if x == 13 { 128 } else { 255 }]
            } else {
                [0, 0, 0, 0]
            }
        });
        let empty_idx = IndexImage::from_fn(40, 40, |_, _| 255);
        let mut s_body = sprite_at((0, 0, 0), (140, 140), (0, 0));
        s_body.palette = 1;
        s_body.remap = tile_render_shared::remap_range(0, 64);
        let mut s_shad = sprite_at((0, 0, 0), (140, 140), (0, 0));
        s_shad.palette = 2;
        let mut s_trans = sprite_at((0, 0, 0), (140, 140), (0, 0));
        s_trans.palette = 3;
        let mut s_empty = sprite_at((0, 140, 0), (40, 40), (0, 0));
        s_empty.palette = 1;
        let s_rgba = sprite_at((0, 0, 0), (96, 48), (0, 0));

        let g = AtlasGrowth {
            first: 0,
            pages: 1,
            index_pages: 1,
            sprites: vec![s_body, s_shad, s_trans, s_empty, s_rgba],
            blits: vec![
                Blit { page: 0, x: 0, y: 0, pixels: BlitPixels::Index(idx_img) },
                Blit { page: 0, x: 140, y: 0, pixels: BlitPixels::Index(empty_idx) },
                Blit { page: 0, x: 0, y: 0, pixels: BlitPixels::Rgba(rgba_img) },
            ],
            palettes: Vec::new(),
        };
        let mut ref_g = g.clone();
        ref_g.trim_blank(&pal, 1);
        let mut fast_g = g;
        trim_growth_blank(&mut fast_g, &pal, 1);
        assert_eq!(fast_g.sprites, ref_g.sprites);
    }
}
