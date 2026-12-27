//! Versioned, parallel-compressed binary persistence for compiled
//! [`crate::Compiled`] atlases, their [`crate::Growing`] continuation state,
//! and incremental [`crate::Growth`] deltas.
//!
//! Layout puts file-validation stamps and lightweight metadata BEFORE
//! independently compressed pixel blocks so:
//! - [`read_cache_metadata`] / [`read_cache_metadata_stamped`] restore a
//!   layout-only `pixels = false` copy without reading or decompressing any
//!   atlas page pixels.
//! - [`read_cache`] / [`read_cache_stamped`] decompress and verify all pixel
//!   blocks in parallel directly into the final page buffers with no second
//!   copy or single-threaded byte checksum pass.
//! - [`write_growth_cache`] / [`read_growth_cache`] persist compiled growth
//!   deltas across restarts so warm preload skips image decoding, slicing,
//!   shelf packing, and blank-margin scanning.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use tile_render::{
    Atlas, AtlasGrowth, Blend, Blit, BlitPixels, ColorModel, IndexImage, LayerSpec, Layout,
    RgbaImage, Shelves, SpriteId, SpriteSetId, SpriteSets,
};
use tile_render_shared::SpriteDesc;

use crate::{
    default_threads, effective_threads, fallback_font, AlphaTexels, BaseSheetEntry, Compiled,
    FastBuildHasher, FastMap, FastSet, GridDesc, Growing, Growth, GrowthSegment, ImageLoader,
    LayoutDesc, TexelKey,
};

const MAGIC: &[u8; 8] = b"RDCACHE2";
const VERSION: u32 = 4;

const GROWTH_MAGIC: &[u8; 8] = b"RDGROW01";
const GROWTH_VERSION: u32 = 3;

const TABLES_COMPILED_MAGIC: &[u8; 8] = b"RDTBLC01";
const TABLES_GROWTH_MAGIC: &[u8; 8] = b"RDTBLG01";
const TABLES_VERSION: u32 = 1;

const SOURCE_MAGIC: &[u8; 8] = b"RDSRC01\0";
const SOURCE_VERSION: u32 = 1;

/// Independent compression / verification chunk size (256 KiB for fine-grained
/// 16-core load balance).
const BLOCK_RAW_SIZE: usize = 256 << 10;

const FLAG_RAW: u8 = 0;
const FLAG_FILL: u8 = 1;
const FLAG_LZ: u8 = 2;
const FLAG_MULTI: u8 = 3;

/// Metadata stamp for one input file or directory recorded inside a cache
/// header so callers can validate freshness without parsing TOML first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub path: String,
    pub len: u64,
    pub mtime_secs: u64,
    pub mtime_nanos: u32,
    pub exists: bool,
}

/// Incremental mutation to [`Growing`] produced by a single growth step,
/// persisted alongside [`Growth`] in a growth cache file.
#[derive(Clone)]
pub struct GrowingDelta {
    pub(crate) shelves: (Shelves, Shelves),
    pub(crate) texels: Vec<(TexelKey, SpriteId)>,
    pub(crate) rows: Vec<(Arc<Vec<u32>>, u32)>,
    pub(crate) seen: Vec<u64>,
    pub(crate) sheet_len: Vec<(String, u32)>,
    pub(crate) font_sources: Vec<(String, Option<(String, u32)>)>,
    pub(crate) state_hash_after: u64,
}

/// Fast 4-lane word-chunked 64-bit integrity hash (single block).
#[inline]
pub(crate) fn fast_hash64_chunk(seed: u64, bytes: &[u8]) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;

    let mut h0 = seed ^ P1;
    let mut h1 = seed.wrapping_add(P2);
    let mut h2 = seed ^ P3;
    let mut h3 = seed.wrapping_sub(P4);

    let mut chunks = bytes.chunks_exact(32);
    for c in &mut chunks {
        let w0 = u64::from_le_bytes(c[0..8].try_into().unwrap());
        let w1 = u64::from_le_bytes(c[8..16].try_into().unwrap());
        let w2 = u64::from_le_bytes(c[16..24].try_into().unwrap());
        let w3 = u64::from_le_bytes(c[24..32].try_into().unwrap());
        h0 = h0.wrapping_add(w0.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
        h1 = h1.wrapping_add(w1.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
        h2 = h2.wrapping_add(w2.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
        h3 = h3.wrapping_add(w3.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
    }

    let mut h = h0
        .rotate_left(1)
        .wrapping_add(h1.rotate_left(7))
        .wrapping_add(h2.rotate_left(12))
        .wrapping_add(h3.rotate_left(18));

    let rem = chunks.remainder();
    let mut words = rem.chunks_exact(8);
    for w in &mut words {
        let v = u64::from_le_bytes(w.try_into().unwrap());
        h ^= v.wrapping_mul(P2).rotate_left(31).wrapping_mul(P1);
        h = h.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
    }
    for &b in words.remainder() {
        h ^= u64::from(b).wrapping_mul(P5);
        h = h.rotate_left(11).wrapping_mul(P1);
    }
    h ^= bytes.len() as u64;
    h ^= h >> 33;
    h = h.wrapping_mul(P2);
    h ^= h >> 29;
    h = h.wrapping_mul(P3);
    h ^= h >> 32;
    h
}

/// Parallel integrity hash over arbitrarily large slices; matches
/// `fast_hash64_chunk` for inputs `<= BLOCK_RAW_SIZE`.
pub(crate) fn fast_hash64(bytes: &[u8]) -> u64 {
    fast_hash64_with_threads(bytes, default_threads())
}

/// Like [`fast_hash64`], bounding worker threads (`<= 1` spawns zero threads).
pub(crate) fn fast_hash64_with_threads(bytes: &[u8], max_threads: usize) -> u64 {
    const SEED: u64 = 0xCBF2_9CE4_8422_2325;
    if bytes.len() <= BLOCK_RAW_SIZE {
        return fast_hash64_chunk(SEED, bytes);
    }
    let blocks: Vec<&[u8]> = bytes.chunks(BLOCK_RAW_SIZE).collect();
    let threads = effective_threads(max_threads).min(16).min(blocks.len()).max(1);
    if threads <= 1 {
        let mut acc = SEED;
        for (i, b) in blocks.iter().enumerate() {
            let bh = fast_hash64_chunk(SEED ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15), b);
            acc = fast_hash64_chunk(acc, &bh.to_le_bytes());
        }
        return acc;
    }
    let mut hashes = vec![0u64; blocks.len()];
    let per = blocks.len().div_ceil(threads);
    std::thread::scope(|scope| {
        for (ti, (in_c, out_c)) in blocks.chunks(per).zip(hashes.chunks_mut(per)).enumerate() {
            let base = ti * per;
            scope.spawn(move || {
                for (j, (blk, slot)) in in_c.iter().zip(out_c.iter_mut()).enumerate() {
                    let idx = (base + j) as u64;
                    *slot = fast_hash64_chunk(SEED ^ idx.wrapping_mul(0x9E37_79B9_7F4A_7C15), blk);
                }
            });
        }
    });
    let mut acc = SEED;
    for bh in hashes {
        acc = fast_hash64_chunk(acc, &bh.to_le_bytes());
    }
    acc
}

/// Fast safe LZ4-style block codec with an O(1) constant-byte fast path.
///
/// Format for `FLAG_LZ`:
/// Sequence of tokens:
/// - `token = (lit_len_4bit << 4) | match_len_4bit`
/// - if `lit_len == 15`: read extra length bytes (`+b`, stop when `b < 255`)
/// - `lit_len` raw literal bytes
/// - if end of compressed stream reached: done (last sequence has no match)
/// - `offset: u16` little-endian (`1..=65535`)
/// - `match_len` (`+4`, and if `match_len_4bit == 15` read extra bytes)
fn compress_block(src: &[u8]) -> (u8, Vec<u8>) {
    if src.is_empty() {
        return (FLAG_RAW, Vec::new());
    }
    // Check constant-byte page/block first (very common for empty/uniform atlas space).
    let first = src[0];
    let first_word = u64::from_ne_bytes([first; 8]);
    let mut all_same = true;
    let mut w_iter = src.chunks_exact(8);
    for w in &mut w_iter {
        if u64::from_ne_bytes(w.try_into().unwrap()) != first_word {
            all_same = false;
            break;
        }
    }
    if all_same && w_iter.remainder().iter().all(|&b| b == first) {
        return (FLAG_FILL, vec![first]);
    }
    if src.len() < 32 {
        return (FLAG_RAW, src.to_vec());
    }

    const HASH_BITS: u32 = 12;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    let mut table = [u32::MAX; HASH_SIZE];
    let max_out = src.len() - (src.len() >> 4); // require at least 6.25% savings
    let mut out = Vec::with_capacity((src.len() / 2).max(64));

    let hash4 = |p: usize| -> usize {
        let v = u32::from_le_bytes(src[p..p + 4].try_into().unwrap());
        (v.wrapping_mul(2654435761) >> (32 - HASH_BITS)) as usize
    };
    let push_extra_len = |out: &mut Vec<u8>, mut n: usize| {
        while n >= 255 {
            out.push(255);
            n -= 255;
        }
        out.push(n as u8);
    };

    let limit = src.len() - 12;
    let mut anchor = 0usize;
    let mut ip = 0usize;
    let mut step_fail = 1usize;

    while ip < limit {
        let h = hash4(ip);
        let cand = table[h];
        table[h] = ip as u32;

        let matched = cand != u32::MAX
            && (ip - cand as usize) <= 65535
            && (ip - cand as usize) > 0
            && src[cand as usize..cand as usize + 4] == src[ip..ip + 4];
        if !matched {
            ip += 1 + (step_fail >> 4);
            step_fail += 1;
            continue;
        }
        step_fail = 1;

        let mut mref = cand as usize;
        let mut mstart = ip;
        // Extend backwards into anchor if possible.
        while mstart > anchor && mref > 0 && src[mstart - 1] == src[mref - 1] {
            mstart -= 1;
            mref -= 1;
        }
        let offset = (mstart - mref) as u16;

        // Extend match forwards using u64 comparisons for high throughput.
        let mut mend = ip + 4;
        let mut mref_end = cand as usize + 4;
        let match_limit = src.len() - 5;
        while mend + 8 <= match_limit {
            let a = u64::from_ne_bytes(src[mend..mend + 8].try_into().unwrap());
            let b = u64::from_ne_bytes(src[mref_end..mref_end + 8].try_into().unwrap());
            let diff = a ^ b;
            if diff == 0 {
                mend += 8;
                mref_end += 8;
            } else {
                #[cfg(target_endian = "little")]
                let eq_bytes = (diff.trailing_zeros() / 8) as usize;
                #[cfg(target_endian = "big")]
                let eq_bytes = (diff.leading_zeros() / 8) as usize;
                mend += eq_bytes;
                break;
            }
        }
        while mend < match_limit && src[mend] == src[mref + (mend - mstart)] {
            mend += 1;
        }

        let lit_len = mstart - anchor;
        let match_len = (mend - mstart) - 4;
        let lit_nib = lit_len.min(15) as u8;
        let match_nib = match_len.min(15) as u8;
        out.push((lit_nib << 4) | match_nib);
        if lit_len >= 15 {
            push_extra_len(&mut out, lit_len - 15);
        }
        out.extend_from_slice(&src[anchor..mstart]);
        out.extend_from_slice(&offset.to_le_bytes());
        if match_len >= 15 {
            push_extra_len(&mut out, match_len - 15);
        }
        if out.len() >= max_out {
            return (FLAG_RAW, src.to_vec());
        }

        anchor = mend;
        ip = mend;
        if ip < limit {
            table[hash4(ip - 2)] = (ip - 2) as u32;
        }
    }

    // Trailing literals
    let lit_len = src.len() - anchor;
    let lit_nib = lit_len.min(15) as u8;
    out.push(lit_nib << 4);
    if lit_len >= 15 {
        push_extra_len(&mut out, lit_len - 15);
    }
    out.extend_from_slice(&src[anchor..]);
    if out.len() >= max_out {
        return (FLAG_RAW, src.to_vec());
    }
    (FLAG_LZ, out)
}

fn decompress_block_into(flag: u8, comp: &[u8], dst: &mut [u8]) -> Option<()> {
    match flag {
        FLAG_RAW => {
            if comp.len() != dst.len() {
                return None;
            }
            dst.copy_from_slice(comp);
            Some(())
        }
        FLAG_FILL => {
            if comp.len() != 1 {
                return None;
            }
            dst.fill(comp[0]);
            Some(())
        }
        FLAG_LZ => {
            let mut ip = 0usize;
            let mut op = 0usize;
            let clen = comp.len();
            let dlen = dst.len();
            while ip < clen {
                let token = comp[ip];
                ip += 1;
                let mut lit_len = (token >> 4) as usize;
                if lit_len == 15 {
                    loop {
                        let b = *comp.get(ip)? as usize;
                        ip += 1;
                        lit_len = lit_len.checked_add(b)?;
                        if b < 255 {
                            break;
                        }
                    }
                }
                let lit_end = ip.checked_add(lit_len)?;
                let op_lit_end = op.checked_add(lit_len)?;
                if lit_end > clen || op_lit_end > dlen {
                    return None;
                }
                dst[op..op_lit_end].copy_from_slice(&comp[ip..lit_end]);
                ip = lit_end;
                op = op_lit_end;
                if ip == clen {
                    break;
                }
                if ip + 2 > clen {
                    return None;
                }
                let offset = u16::from_le_bytes([comp[ip], comp[ip + 1]]) as usize;
                ip += 2;
                if offset == 0 || offset > op {
                    return None;
                }
                let mut match_len = (token & 0x0F) as usize + 4;
                if (token & 0x0F) == 15 {
                    loop {
                        let b = *comp.get(ip)? as usize;
                        ip += 1;
                        match_len = match_len.checked_add(b)?;
                        if b < 255 {
                            break;
                        }
                    }
                }
                let op_end = op.checked_add(match_len)?;
                if op_end > dlen {
                    return None;
                }
                let mstart = op - offset;
                if offset == 1 {
                    let b = dst[mstart];
                    dst[op..op_end].fill(b);
                    op = op_end;
                } else if offset >= match_len {
                    dst.copy_within(mstart..mstart + match_len, op);
                    op = op_end;
                } else {
                    // Overlapping repeat: double copy_within geometrically.
                    let mut copied = 0usize;
                    let mut step = offset;
                    while copied < match_len {
                        let chunk = step.min(match_len - copied);
                        dst.copy_within(mstart..mstart + chunk, op + copied);
                        copied += chunk;
                        step = (step * 2).min(match_len - copied);
                    }
                    op = op_end;
                }
            }
            (op == dlen).then_some(())
        }
        _ => None,
    }
}

struct CompressedBlock {
    raw_len: u32,
    flag: u8,
    hash: u64,
    data: Vec<u8>,
}

/// Compresses an arbitrary metadata blob using parallel 256 KiB blocks when
/// large (`FLAG_MULTI`) or a single block otherwise (`max_threads <= 1` spawns
/// zero threads).
fn compress_blob_with_threads(src: &[u8], max_threads: usize) -> (u8, Vec<u8>) {
    if src.len() <= BLOCK_RAW_SIZE {
        return compress_block(src);
    }
    let blocks = compress_slices_with_threads(&[src], max_threads);
    let mut w = BinWriter::new();
    w.u32(blocks.len() as u32);
    for b in &blocks {
        w.u32(b.raw_len);
        w.u32(b.data.len() as u32);
        w.u8(b.flag);
    }
    for b in &blocks {
        w.0.extend_from_slice(&b.data);
    }
    (FLAG_MULTI, w.0)
}

/// Decompresses a metadata blob produced by [`compress_blob_with_threads`]
/// (`max_threads <= 1` spawns zero threads).
fn decompress_blob_with_threads(
    flag: u8,
    comp: &[u8],
    dst: &mut [u8],
    max_threads: usize,
) -> Option<()> {
    if flag != FLAG_MULTI {
        return decompress_block_into(flag, comp, dst);
    }
    let mut r = BinReader::new(comp);
    let count = r.u32()? as usize;
    let mut meta: Vec<(usize, usize, u8)> = Vec::with_capacity(count);
    let mut total_raw = 0usize;
    let mut total_comp = 0usize;
    for _ in 0..count {
        let rl = r.u32()? as usize;
        let cl = r.u32()? as usize;
        let fl = r.u8()?;
        total_raw = total_raw.checked_add(rl)?;
        total_comp = total_comp.checked_add(cl)?;
        meta.push((rl, cl, fl));
    }
    if total_raw != dst.len() || r.buf.len() != total_comp {
        return None;
    }
    let mut stream = r.buf;
    let mut dst_rem = dst;
    let mut tasks: Vec<(u8, &[u8], &mut [u8])> = Vec::with_capacity(count);
    for (rl, cl, fl) in meta {
        let (c_head, c_tail) = stream.split_at(cl);
        stream = c_tail;
        let (d_head, d_tail) = dst_rem.split_at_mut(rl);
        dst_rem = d_tail;
        tasks.push((fl, c_head, d_head));
    }
    let threads = effective_threads(max_threads).min(16).min(tasks.len()).max(1);
    if threads <= 1 {
        for (fl, c, d) in tasks {
            decompress_block_into(fl, c, d)?;
        }
        return Some(());
    }
    let ok = AtomicBool::new(true);
    let per = tasks.len().div_ceil(threads);
    std::thread::scope(|scope| {
        for chunk in tasks.chunks_mut(per) {
            let ok_ref = &ok;
            scope.spawn(move || {
                for (fl, c, d) in chunk.iter_mut() {
                    if !ok_ref.load(Ordering::Relaxed) {
                        return;
                    }
                    if decompress_block_into(*fl, c, d).is_none() {
                        ok_ref.store(false, Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
    });
    ok.load(Ordering::Acquire).then_some(())
}

/// Splits raw page/blit buffers into <= 256 KiB blocks, compressing and hashing
/// every block in parallel with lock-free dynamic work-stealing (`max_threads <= 1`
/// spawns zero threads).
fn compress_slices_with_threads(slices: &[&[u8]], max_threads: usize) -> Vec<CompressedBlock> {
    let mut jobs: Vec<&[u8]> = Vec::new();
    for &s in slices {
        if s.is_empty() {
            jobs.push(s);
        } else {
            for chunk in s.chunks(BLOCK_RAW_SIZE) {
                jobs.push(chunk);
            }
        }
    }
    if jobs.is_empty() {
        return Vec::new();
    }
    let threads = effective_threads(max_threads).min(16).min(jobs.len()).max(1);
    if threads <= 1 {
        return jobs
            .into_iter()
            .map(|raw| {
                let hash = fast_hash64_chunk(0xCBF2_9CE4_8422_2325, raw);
                let (flag, data) = compress_block(raw);
                CompressedBlock { raw_len: raw.len() as u32, flag, hash, data }
            })
            .collect();
    }
    let next = AtomicUsize::new(0);
    let jobs_ref = &jobs;
    let partials: Vec<Vec<(usize, CompressedBlock)>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let next = &next;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= jobs_ref.len() {
                        break;
                    }
                    let raw = jobs_ref[i];
                    let hash = fast_hash64_chunk(0xCBF2_9CE4_8422_2325, raw);
                    let (flag, data) = compress_block(raw);
                    local.push((i, CompressedBlock { raw_len: raw.len() as u32, flag, hash, data }));
                }
                local
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut out: Vec<Option<CompressedBlock>> = (0..jobs.len()).map(|_| None).collect();
    for local in partials {
        for (i, blk) in local {
            out[i] = Some(blk);
        }
    }
    out.into_iter().map(Option::unwrap).collect()
}

/// Decompresses and verifies blocks directly into destination byte slices in
/// parallel (`max_threads <= 1` spawns zero threads). Returns `None` if any
/// block fails decompression or hash check.
fn decompress_blocks_with_threads(
    blocks: &[(u8, u64, &[u8])],
    dst_slices: &mut [&mut [u8]],
    max_threads: usize,
) -> Option<()> {
    let mut tasks: Vec<(u8, u64, &[u8], &mut [u8])> = Vec::with_capacity(blocks.len());
    let mut bi = 0usize;
    for dst in dst_slices.iter_mut() {
        if dst.is_empty() {
            let &(flag, hash, comp) = blocks.get(bi)?;
            bi += 1;
            tasks.push((flag, hash, comp, &mut dst[..]));
        } else {
            for chunk in dst.chunks_mut(BLOCK_RAW_SIZE) {
                let &(flag, hash, comp) = blocks.get(bi)?;
                bi += 1;
                tasks.push((flag, hash, comp, chunk));
            }
        }
    }
    if bi != blocks.len() {
        return None;
    }
    let threads = effective_threads(max_threads).min(16).min(tasks.len()).max(1);
    if threads <= 1 {
        for (flag, hash, comp, dst) in tasks {
            decompress_block_into(flag, comp, dst)?;
            if fast_hash64_chunk(0xCBF2_9CE4_8422_2325, dst) != hash {
                return None;
            }
        }
        return Some(());
    }
    let ok = AtomicBool::new(true);
    let per = tasks.len().div_ceil(threads);
    std::thread::scope(|scope| {
        for chunk in tasks.chunks_mut(per) {
            let ok_ref = &ok;
            scope.spawn(move || {
                for (flag, hash, comp, dst) in chunk.iter_mut() {
                    if !ok_ref.load(Ordering::Relaxed) {
                        return;
                    }
                    if decompress_block_into(*flag, comp, dst).is_none()
                        || fast_hash64_chunk(0xCBF2_9CE4_8422_2325, dst) != *hash
                    {
                        ok_ref.store(false, Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
    });
    ok.load(Ordering::Acquire).then_some(())
}

struct BinWriter(Vec<u8>);

impl BinWriter {
    fn new() -> Self {
        Self(Vec::new())
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn u32_slice(&mut self, s: &[u32]) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(bytemuck::cast_slice(s));
    }
}

struct BinReader<'a> {
    buf: &'a [u8],
}

impl<'a> BinReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.buf.len() < n {
            return None;
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn bool(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn i32(&mut self) -> Option<i32> {
        Some(i32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    fn str(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }
    fn u32_vec(&mut self) -> Option<Vec<u32>> {
        let n = self.u32()? as usize;
        let byte_len = n.checked_mul(4)?;
        let raw = self.take(byte_len)?;
        let mut out = vec![0u32; n];
        bytemuck::cast_slice_mut(&mut out).copy_from_slice(raw);
        Some(out)
    }
}

fn write_blend(w: &mut BinWriter, b: Blend) {
    match b {
        Blend::Alpha => {
            w.u8(0);
            w.u32(0);
        }
        Blend::Scale { denominator } => {
            w.u8(1);
            w.u32(denominator);
        }
        Blend::Invert => {
            w.u8(2);
            w.u32(0);
        }
        Blend::Subpixel { color } => {
            w.u8(3);
            w.u32(u32::from_le_bytes([color[0], color[1], color[2], 0]));
        }
        Blend::AlphaOpacity { opacity } => {
            w.u8(5);
            w.u32(u32::from(opacity));
        }
        Blend::NativePaletteAlpha => {
            w.u8(4);
            w.u32(0);
        }
    }
}

fn read_blend(r: &mut BinReader<'_>) -> Option<Blend> {
    let tag = r.u8()?;
    let val = r.u32()?;
    match tag {
        0 => Some(Blend::Alpha),
        1 => Some(Blend::Scale { denominator: val }),
        2 => Some(Blend::Invert),
        3 => {
            let b = val.to_le_bytes();
            Some(Blend::Subpixel { color: [b[0], b[1], b[2]] })
        }
        4 => Some(Blend::NativePaletteAlpha),
        5 => Some(Blend::AlphaOpacity { opacity: u8::try_from(val).ok()? }),
        _ => None,
    }
}

fn write_shelves(w: &mut BinWriter, s: &Shelves) {
    w.bytes(&s.to_bytes());
}

fn read_shelves(r: &mut BinReader<'_>) -> Option<Shelves> {
    Shelves::from_bytes(r.bytes()?)
}

fn write_stamps(w: &mut BinWriter, stamps: &[FileStamp]) {
    w.u32(stamps.len() as u32);
    for s in stamps {
        w.str(&s.path);
        w.bool(s.exists);
        w.u64(s.len);
        w.u64(s.mtime_secs);
        w.u32(s.mtime_nanos);
    }
}

fn read_stamps(r: &mut BinReader<'_>) -> Option<Vec<FileStamp>> {
    let n = r.u32()? as usize;
    if n > 1_000_000 {
        return None;
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let path = r.str()?;
        let exists = r.bool()?;
        let len = r.u64()?;
        let mtime_secs = r.u64()?;
        let mtime_nanos = r.u32()?;
        out.push(FileStamp { path, len, mtime_secs, mtime_nanos, exists });
    }
    Some(out)
}

fn write_prefix_strings<'a>(w: &mut BinWriter, len: usize, list: impl IntoIterator<Item = &'a str>) {
    w.u32(len as u32);
    let mut prev: &[u8] = b"";
    for s in list {
        let b = s.as_bytes();
        let max_p = prev.len().min(b.len()).min(u16::MAX as usize);
        let mut p = 0usize;
        while p < max_p && prev[p] == b[p] {
            p += 1;
        }
        w.u16(p as u16);
        w.bytes(&b[p..]);
        prev = b;
    }
}

fn read_prefix_strings(r: &mut BinReader<'_>) -> Option<Vec<String>> {
    let n = r.u32()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev = Vec::<u8>::new();
    for _ in 0..n {
        let p = r.u16()? as usize;
        if p > prev.len() {
            return None;
        }
        let suffix = r.bytes()?;
        prev.truncate(p);
        prev.extend_from_slice(suffix);
        out.push(String::from_utf8(prev.clone()).ok()?);
    }
    Some(out)
}

fn write_texel_map<'a>(w: &mut BinWriter, items: impl ExactSizeIterator<Item = (&'a TexelKey, SpriteId)>) {
    let mut strings: Vec<&'a str> = Vec::new();
    let mut str_idx: FastMap<&'a str, u32> = FastMap::default();
    let mut entries: Vec<(u32, &'a TexelKey, SpriteId)> = Vec::with_capacity(items.len());
    for (k, id) in items {
        let s: &'a str = k.0.as_ref();
        let idx = match str_idx.get(s) {
            Some(&i) => i,
            None => {
                let i = strings.len() as u32;
                strings.push(s);
                str_idx.insert(s, i);
                i
            }
        };
        entries.push((idx, k, id));
    }
    w.u32(strings.len() as u32);
    for s in strings {
        w.str(s);
    }
    w.u32(entries.len() as u32);
    for (s_id, (_, frame, rect, alpha), id) in entries {
        w.u32(s_id);
        w.u32(*frame as u32);
        for v in rect {
            w.u32(*v);
        }
        match alpha {
            None => w.bool(false),
            Some(a) => {
                w.bool(true);
                w.bool(a.keep);
                w.u8(a.transparent);
                w.u32(a.rects.len() as u32);
                for r in &a.rects {
                    for v in r {
                        w.u32(*v);
                    }
                }
            }
        }
        w.u32(id.0);
    }
}

fn read_texel_vec(r: &mut BinReader<'_>) -> Option<Vec<(TexelKey, SpriteId)>> {
    let sc = r.u32()? as usize;
    let mut strings: Vec<Arc<str>> = Vec::with_capacity(sc);
    for _ in 0..sc {
        strings.push(Arc::from(r.str()?));
    }
    let tc = r.u32()? as usize;
    let mut out = Vec::with_capacity(tc);
    for _ in 0..tc {
        let s_id = r.u32()? as usize;
        let src = strings.get(s_id)?.clone();
        let frame = r.u32()? as usize;
        let rect = [r.u32()?, r.u32()?, r.u32()?, r.u32()?];
        let alpha = if r.bool()? {
            let keep = r.bool()?;
            let transparent = r.u8()?;
            let rc = r.u32()? as usize;
            let mut rects = Vec::with_capacity(rc);
            for _ in 0..rc {
                rects.push([r.u32()?, r.u32()?, r.u32()?, r.u32()?]);
            }
            Some(AlphaTexels { keep, rects, transparent })
        } else {
            None
        };
        let id = SpriteId(r.u32()?);
        out.push(((src, frame, rect, alpha), id));
    }
    Some(out)
}

fn write_font_sources(w: &mut BinWriter, font_sources: &[(String, Option<(String, u32)>)]) {
    w.u32(font_sources.len() as u32);
    for (name, origin) in font_sources {
        w.str(name);
        match origin {
            None => w.bool(false),
            Some((source, index)) => {
                w.bool(true);
                w.str(source);
                w.u32(*index);
            }
        }
    }
}

fn read_font_sources(
    r: &mut BinReader<'_>,
    loader: &dyn ImageLoader,
) -> Option<(
    Vec<(String, Arc<tile_render::gpu_text::Face>)>,
    Vec<(String, Option<(String, u32)>)>,
)> {
    let font_count = r.u32()? as usize;
    let mut fonts = Vec::with_capacity(font_count);
    let mut font_sources = Vec::with_capacity(font_count);
    for _ in 0..font_count {
        let name = r.str()?;
        if r.bool()? {
            let source = r.str()?;
            let index = r.u32()?;
            let data = loader.font(&source).ok()?;
            let face = tile_render::gpu_text::Face::parse(&data, index).ok()?;
            fonts.push((name.clone(), Arc::new(face)));
            font_sources.push((name, Some((source, index))));
        } else {
            fonts.push((name.clone(), Arc::new(fallback_font::face())));
            font_sources.push((name, None));
        }
    }
    Some((fonts, font_sources))
}

fn encode_metadata(compiled: &Compiled, growing: &Growing) -> Result<Vec<u8>, std::io::Error> {
    let mut w = BinWriter::new();
    w.u8(match compiled.layout {
        Layout::Orthogonal => 0,
        Layout::Staggered => 1,
    });
    w.u32(compiled.step.0);
    w.u32(compiled.step.1);
    match compiled.color {
        ColorModel::Direct => {
            w.u8(0);
            w.u32(0);
        }
        ColorModel::Quantized { bits } => {
            w.u8(1);
            w.u32(bits);
        }
    }
    w.u32(compiled.atlas.page_size);
    w.u32(compiled.atlas.named_palettes);
    w.u32(compiled.atlas.sprites.len() as u32);
    w.0.extend_from_slice(bytemuck::cast_slice(&compiled.atlas.sprites));
    w.u32_slice(&compiled.atlas.palettes);

    let mut set_records: Vec<Vec<u32>> = Vec::new();
    let mut off = 1u32;
    loop {
        let id = SpriteSetId::from_raw(off);
        let Some(first) = compiled.sets.frame(id, 0) else {
            break;
        };
        let mut frames = vec![first.0];
        let mut i = 1u32;
        while let Some(s) = compiled.sets.frame(id, i) {
            frames.push(s.0);
            i += 1;
        }
        off = off
            .checked_add(1 + frames.len() as u32)
            .ok_or_else(|| std::io::Error::other("sprite set table overflow"))?;
        set_records.push(frames);
    }
    w.u32(set_records.len() as u32);
    for frames in &set_records {
        w.u32_slice(frames);
    }

    w.u32(compiled.layers.len() as u32);
    for l in &compiled.layers {
        w.str(&l.name);
        w.u32(l.lut.len() as u32);
        for id in &l.lut {
            w.u32(id.raw());
        }
        w.bool(l.per_cell_phase);
        w.bool(l.per_cell_offset);
        w.i32(l.offset.0);
        w.i32(l.offset.1);
        w.u32(l.ticks_per_frame);
        w.bool(l.hidden);
        w.u32(l.pass);
        w.bool(l.descending);
        w.i32(l.cull_offset.0);
        w.i32(l.cull_offset.1);
        write_blend(&mut w, l.blend);
        w.u32(l.palette_bits);
        w.u32(l.index_bits);
        w.u32(l.category);
    }

    write_prefix_strings(&mut w, compiled.sprite_names.len(), compiled.sprite_names.iter().map(String::as_str));
    let val_entries: Vec<(&str, Vec<(&Arc<str>, &u32)>)> = compiled
        .values
        .iter()
        .map(|(layer, map)| (layer.as_str(), map.iter()))
        .collect();
    let val_total: usize = val_entries.iter().map(|(_, entries)| entries.len()).sum();
    w.u32(val_total as u32);
    for (layer, entries) in &val_entries {
        for &(set, v) in entries {
            w.str(layer);
            w.str(set);
            w.u32(*v);
        }
    }
    let name_entries = compiled.names.iter();
    w.u32(name_entries.len() as u32);
    for (n, &(sp, id)) in name_entries {
        w.str(n);
        w.u32(sp.map_or(u32::MAX, |s| s.0));
        w.u32(id.raw());
    }
    let blend_entries = compiled.set_blend.iter();
    w.u32(blend_entries.len() as u32);
    for (id, &b) in blend_entries {
        w.u32(id.raw());
        write_blend(&mut w, b);
    }
    write_font_sources(&mut w, &growing.font_sources);
    w.u32(compiled.palette_rows.len() as u32);
    for (n, &r) in compiled.palette_rows.iter() {
        w.str(n);
        w.u32(r);
    }
    w.u32(compiled.unavailable.len() as u32);
    for &id in compiled.unavailable.iter() {
        w.u32(id);
    }

    // Growing state
    w.bool(growing.pixels);
    w.u32(growing.page_size);
    w.u64(growing.state_hash);
    write_shelves(&mut w, &growing.shelves.0);
    write_shelves(&mut w, &growing.shelves.1);
    write_texel_map(&mut w, growing.texels.iter().map(|(k, &v)| (k, v)));
    w.u32(growing.rows.len() as u32);
    for (row, &idx) in &growing.rows {
        w.u32_slice(row);
        w.u32(idx);
    }
    w.u8(match growing.grid.layout {
        LayoutDesc::Orthogonal => 0,
        LayoutDesc::Staggered => 1,
    });
    w.u32(growing.grid.step[0]);
    w.u32(growing.grid.step[1]);
    match growing.grid.color_bits {
        None => {
            w.bool(false);
            w.u32(0);
        }
        Some(b) => {
            w.bool(true);
            w.u32(b);
        }
    }
    let loader_toml = toml::to_string(&growing.loader).map_err(std::io::Error::other)?;
    let blank_toml = toml::to_string(&growing.blank_loader).map_err(std::io::Error::other)?;
    w.str(&loader_toml);
    w.str(&blank_toml);
    w.u32(growing.patterns.len() as u32);
    for pats in &growing.patterns {
        w.u32(pats.len() as u32);
        for p in pats {
            w.str(p);
        }
    }
    w.u32(growing.seen.len() as u32);
    for &k in &growing.seen {
        w.u64(k);
    }
    w.u32(growing.sheet_len.len() as u32);
    for (n, &len) in &growing.sheet_len {
        w.str(n);
        w.u32(len);
    }
    w.u32(growing.base_sheets.len() as u32);
    for (&k, entry) in &growing.base_sheets {
        w.u64(k);
        w.u32(entry.cells);
        w.u32(entry.sprites.len() as u32);
        for &(idx, sid, twin) in &entry.sprites {
            w.u32(idx);
            w.u32(sid.0);
            w.u32(twin.map_or(u32::MAX, |t| t.0));
        }
    }
    w.u32(growing.base_font_sheets.len() as u32);
    for (&k, glyphs) in &growing.base_font_sheets {
        w.u64(k);
        w.u32(glyphs.len() as u32);
        for &(cp, sid) in glyphs {
            w.i32(cp);
            w.u32(sid.0);
        }
    }
    Ok(w.0)
}

fn decode_metadata(bytes: &[u8], loader: &dyn ImageLoader) -> Option<(Compiled, Growing)> {
    let mut r = BinReader::new(bytes);
    let layout = match r.u8()? {
        0 => Layout::Orthogonal,
        1 => Layout::Staggered,
        _ => return None,
    };
    let step = (r.u32()?, r.u32()?);
    let color = match (r.u8()?, r.u32()?) {
        (0, _) => ColorModel::Direct,
        (1, bits @ 4..=7) => ColorModel::Quantized { bits },
        _ => return None,
    };
    let page_size = r.u32()?;
    let named_palettes = r.u32()?;
    let sprite_count = r.u32()? as usize;
    let sprite_raw = r.take(sprite_count.checked_mul(size_of::<SpriteDesc>())?)?;
    let mut sprites = vec![SpriteDesc::default(); sprite_count];
    bytemuck::cast_slice_mut(&mut sprites).copy_from_slice(sprite_raw);
    let palettes = r.u32_vec()?;

    let set_record_count = r.u32()? as usize;
    let mut sets = SpriteSets::default();
    for _ in 0..set_record_count {
        let raw_frames = r.u32_vec()?;
        if raw_frames.is_empty() {
            return None;
        }
        let frames: Vec<SpriteId> = raw_frames.into_iter().map(SpriteId).collect();
        sets.add(&frames);
    }

    let layer_count = r.u32()? as usize;
    let mut layers = Vec::with_capacity(layer_count);
    for _ in 0..layer_count {
        let name = r.str()?;
        let lut_len = r.u32()? as usize;
        let mut lut = Vec::with_capacity(lut_len);
        for _ in 0..lut_len {
            lut.push(SpriteSetId::from_raw(r.u32()?));
        }
        let mut spec = LayerSpec::new(name, lut);
        spec.per_cell_phase = r.bool()?;
        spec.per_cell_offset = r.bool()?;
        spec.offset = (r.i32()?, r.i32()?);
        spec.ticks_per_frame = r.u32()?;
        spec.hidden = r.bool()?;
        spec.pass = r.u32()?;
        spec.descending = r.bool()?;
        spec.cull_offset = (r.i32()?, r.i32()?);
        spec.blend = read_blend(&mut r)?;
        spec.palette_bits = r.u32()?;
        spec.index_bits = r.u32()?;
        spec.category = r.u32()?;
        layers.push(spec);
    }

    let sprite_names = read_prefix_strings(&mut r)?;
    let val_count = r.u32()? as usize;
    let mut values: HashMap<String, FastMap<Arc<str>, u32>> = HashMap::new();
    for _ in 0..val_count {
        let l = r.str()?;
        let s: Arc<str> = Arc::from(r.str()?);
        let v = r.u32()?;
        values.entry(l).or_default().insert(s, v);
    }
    let name_entry_count = r.u32()? as usize;
    let mut names: FastMap<Arc<str>, (Option<SpriteId>, SpriteSetId)> =
        FastMap::with_capacity_and_hasher(name_entry_count, FastBuildHasher);
    for _ in 0..name_entry_count {
        let n: Arc<str> = Arc::from(r.str()?);
        let raw_sp = r.u32()?;
        let sp = (raw_sp != u32::MAX).then_some(SpriteId(raw_sp));
        let id = SpriteSetId::from_raw(r.u32()?);
        names.insert(n, (sp, id));
    }
    let set_blend_count = r.u32()? as usize;
    let mut set_blend: FastMap<SpriteSetId, Blend> =
        FastMap::with_capacity_and_hasher(set_blend_count, FastBuildHasher);
    for _ in 0..set_blend_count {
        let id = SpriteSetId::from_raw(r.u32()?);
        let b = read_blend(&mut r)?;
        set_blend.insert(id, b);
    }
    let (fonts, font_sources) = read_font_sources(&mut r, loader)?;
    let pal_row_count = r.u32()? as usize;
    let mut palette_rows = HashMap::with_capacity(pal_row_count);
    for _ in 0..pal_row_count {
        let n = r.str()?;
        let row = r.u32()?;
        palette_rows.insert(n, row);
    }
    let unavail_count = r.u32()? as usize;
    let mut unavailable = BTreeSet::new();
    for _ in 0..unavail_count {
        unavailable.insert(r.u32()?);
    }

    let pixels = r.bool()?;
    let g_page_size = r.u32()?;
    let state_hash = r.u64()?;
    let shelves = (read_shelves(&mut r)?, read_shelves(&mut r)?);
    let texel_vec = read_texel_vec(&mut r)?;
    let mut texels: FastMap<TexelKey, SpriteId> =
        FastMap::with_capacity_and_hasher(texel_vec.len(), FastBuildHasher);
    texels.extend(texel_vec);
    let row_count = r.u32()? as usize;
    let mut rows: FastMap<Arc<Vec<u32>>, u32> =
        FastMap::with_capacity_and_hasher(row_count, FastBuildHasher);
    for _ in 0..row_count {
        let words = Arc::new(r.u32_vec()?);
        let idx = r.u32()?;
        rows.insert(words, idx);
    }
    let grid_layout = match r.u8()? {
        0 => LayoutDesc::Orthogonal,
        1 => LayoutDesc::Staggered,
        _ => return None,
    };
    let grid_step = [r.u32()?, r.u32()?];
    let grid_bits = if r.bool()? {
        Some(r.u32()?)
    } else {
        let _ = r.u32()?;
        None
    };
    let grid = GridDesc { layout: grid_layout, step: grid_step, color_bits: grid_bits };
    let loader: toml::Table = toml::from_str(&r.str()?).ok()?;
    let blank_loader: toml::Table = toml::from_str(&r.str()?).ok()?;
    let pat_count = r.u32()? as usize;
    let mut patterns = Vec::with_capacity(pat_count);
    for _ in 0..pat_count {
        let n = r.u32()? as usize;
        let mut list = Vec::with_capacity(n);
        for _ in 0..n {
            list.push(r.str()?);
        }
        patterns.push(list);
    }
    let seen_count = r.u32()? as usize;
    let mut seen: FastSet<u64> = FastSet::with_capacity_and_hasher(seen_count, FastBuildHasher);
    for _ in 0..seen_count {
        seen.insert(r.u64()?);
    }
    let sl_count = r.u32()? as usize;
    let mut sheet_len = HashMap::with_capacity(sl_count);
    for _ in 0..sl_count {
        let n = r.str()?;
        let len = r.u32()?;
        sheet_len.insert(n, len);
    }
    let bs_count = r.u32()? as usize;
    let mut base_sheets: FastMap<u64, BaseSheetEntry> =
        FastMap::with_capacity_and_hasher(bs_count, FastBuildHasher);
    for _ in 0..bs_count {
        let k = r.u64()?;
        let cells = r.u32()?;
        let sp_count = r.u32()? as usize;
        let mut list = Vec::with_capacity(sp_count);
        for _ in 0..sp_count {
            let idx = r.u32()?;
            let sid = SpriteId(r.u32()?);
            let twin_raw = r.u32()?;
            let twin = (twin_raw != u32::MAX).then_some(SpriteId(twin_raw));
            list.push((idx, sid, twin));
        }
        base_sheets.insert(k, BaseSheetEntry { cells, sprites: list });
    }
    let bfs_count = r.u32()? as usize;
    let mut base_font_sheets: FastMap<u64, Vec<(i32, SpriteId)>> =
        FastMap::with_capacity_and_hasher(bfs_count, FastBuildHasher);
    for _ in 0..bfs_count {
        let k = r.u64()?;
        let g_count = r.u32()? as usize;
        let mut glyphs = Vec::with_capacity(g_count);
        for _ in 0..g_count {
            let cp = r.i32()?;
            let sid = SpriteId(r.u32()?);
            glyphs.push((cp, sid));
        }
        base_font_sheets.insert(k, glyphs);
    }
    if !r.buf.is_empty() {
        return None;
    }

    let compiled = Compiled {
        layout,
        step,
        color,
        atlas: Atlas {
            page_size,
            pages: Vec::new(),
            index_pages: Vec::new(),
            sprites,
            palettes,
            named_palettes,
        },
        sets,
        layers,
        sprite_names: crate::SpriteNames::from_vec(sprite_names),
        values: Arc::new(values.into_iter().map(|(k, v)| (k, crate::LayeredMap::from_map(v))).collect()),
        names: crate::LayeredMap::from_map(names),
        set_blend: crate::LayeredMap::from_map(set_blend),
        fonts,
        palette_rows: Arc::new(palette_rows),
        unavailable: Arc::new(unavailable),
    };
    let growing = Growing {
        pixels,
        page_size: g_page_size,
        shelves,
        texels,
        rows,
        grid,
        loader,
        blank_loader,
        patterns,
        seen,
        sheet_len,
        font_sources,
        base_sheets,
        base_font_sheets,
        state_hash,
    };
    Some((compiled, growing))
}

fn atomic_write(path: &Path, write_fn: impl FnOnce(&mut BufWriter<File>) -> std::io::Result<()>) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    {
        let mut out = BufWriter::with_capacity(256 << 10, File::create(&tmp)?);
        write_fn(&mut out)?;
        out.flush()?;
    }
    std::fs::rename(&tmp, path)
}

/// Atomically writes a compiled atlas and its `Growing` state to `path`, tagged
/// with `key` and parallel-compressed pixel blocks.
pub fn write_cache(
    path: &Path,
    key: u64,
    compiled: &Compiled,
    growing: &Growing,
) -> std::io::Result<()> {
    write_cache_stamped(path, key, &[], compiled, growing)
}

/// Like [`write_cache`], embedding `stamps` in the header so warm loads can
/// verify input freshness without parsing the source description.
///
/// Stores only `0..used_height` rows per page (via [`Atlas::page_used_heights`])
/// so trailing unused rows take zero bytes on disk and zero decompression work
/// on read.
pub fn write_cache_stamped(
    path: &Path,
    key: u64,
    stamps: &[FileStamp],
    compiled: &Compiled,
    growing: &Growing,
) -> std::io::Result<()> {
    write_cache_stamped_with_threads(path, key, stamps, compiled, growing, default_threads())
}

/// Like [`write_cache_stamped`], bounding worker threads (`<= 1` spawns zero
/// threads).
pub fn write_cache_stamped_with_threads(
    path: &Path,
    key: u64,
    stamps: &[FileStamp],
    compiled: &Compiled,
    growing: &Growing,
    max_threads: usize,
) -> std::io::Result<()> {
    let threads = effective_threads(max_threads);
    let mut sw = BinWriter::new();
    write_stamps(&mut sw, stamps);
    let stamps_raw = sw.0;
    let stamps_hash = fast_hash64_with_threads(&stamps_raw, threads);

    let meta_raw = encode_metadata(compiled, growing)?;
    let meta_hash = fast_hash64_with_threads(&meta_raw, threads);
    let (meta_flag, meta_comp) = compress_blob_with_threads(&meta_raw, threads);

    let (rgba_used, index_used) = compiled.atlas.page_used_heights();
    let mut page_slices: Vec<&[u8]> =
        Vec::with_capacity(compiled.atlas.pages.len() + compiled.atlas.index_pages.len());
    for (page, &uh) in compiled.atlas.pages.iter().zip(&rgba_used) {
        let used_bytes = (uh as usize) * (page.width as usize) * 4;
        page_slices.push(&page.as_bytes()[..used_bytes]);
    }
    for (page, &uh) in compiled.atlas.index_pages.iter().zip(&index_used) {
        let used_bytes = (uh as usize) * (page.width as usize);
        page_slices.push(&page.pixels[..used_bytes]);
    }
    let blocks = compress_slices_with_threads(&page_slices, threads);

    let mut pixel_hdr = BinWriter::new();
    pixel_hdr.u32(compiled.atlas.pages.len() as u32);
    pixel_hdr.u32(compiled.atlas.index_pages.len() as u32);
    for (page, &uh) in compiled.atlas.pages.iter().zip(&rgba_used) {
        pixel_hdr.u32(page.width);
        pixel_hdr.u32(page.height);
        pixel_hdr.u32(uh);
    }
    for (page, &uh) in compiled.atlas.index_pages.iter().zip(&index_used) {
        pixel_hdr.u32(page.width);
        pixel_hdr.u32(page.height);
        pixel_hdr.u32(uh);
    }
    pixel_hdr.u32(blocks.len() as u32);
    for b in &blocks {
        pixel_hdr.u32(b.raw_len);
        pixel_hdr.u32(b.data.len() as u32);
        pixel_hdr.u8(b.flag);
        pixel_hdr.u64(b.hash);
    }
    let pixel_hdr_bytes = pixel_hdr.0;
    let pixel_payload_len: u64 =
        pixel_hdr_bytes.len() as u64 + blocks.iter().map(|b| b.data.len() as u64).sum::<u64>();
    let pixel_hdr_hash = fast_hash64_with_threads(&pixel_hdr_bytes, threads);

    atomic_write(path, |out| {
        out.write_all(MAGIC)?;
        out.write_all(&VERSION.to_le_bytes())?;
        out.write_all(&key.to_le_bytes())?;
        out.write_all(&(stamps_raw.len() as u64).to_le_bytes())?;
        out.write_all(&stamps_hash.to_le_bytes())?;
        out.write_all(&(meta_raw.len() as u64).to_le_bytes())?;
        out.write_all(&(meta_comp.len() as u64).to_le_bytes())?;
        out.write_all(&[meta_flag])?;
        out.write_all(&meta_hash.to_le_bytes())?;
        out.write_all(&(pixel_hdr_bytes.len() as u64).to_le_bytes())?;
        out.write_all(&pixel_hdr_hash.to_le_bytes())?;
        out.write_all(&pixel_payload_len.to_le_bytes())?;

        out.write_all(&stamps_raw)?;
        out.write_all(&meta_comp)?;
        out.write_all(&pixel_hdr_bytes)?;
        for b in &blocks {
            out.write_all(&b.data)?;
        }
        Ok(())
    })
}

struct CacheHeader {
    stamps_len: u64,
    stamps_hash: u64,
    meta_raw_len: u64,
    meta_comp_len: u64,
    meta_flag: u8,
    meta_hash: u64,
    pixel_hdr_len: u64,
    pixel_hdr_hash: u64,
    pixel_payload_len: u64,
}

fn read_header(reader: &mut impl Read, expected_key: u64) -> Option<CacheHeader> {
    let mut hdr = [0u8; 85];
    reader.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(hdr[8..12].try_into().ok()?);
    let key = u64::from_le_bytes(hdr[12..20].try_into().ok()?);
    if version != VERSION || key != expected_key {
        return None;
    }
    Some(CacheHeader {
        stamps_len: u64::from_le_bytes(hdr[20..28].try_into().ok()?),
        stamps_hash: u64::from_le_bytes(hdr[28..36].try_into().ok()?),
        meta_raw_len: u64::from_le_bytes(hdr[36..44].try_into().ok()?),
        meta_comp_len: u64::from_le_bytes(hdr[44..52].try_into().ok()?),
        meta_flag: hdr[52],
        meta_hash: u64::from_le_bytes(hdr[53..61].try_into().ok()?),
        pixel_hdr_len: u64::from_le_bytes(hdr[61..69].try_into().ok()?),
        pixel_hdr_hash: u64::from_le_bytes(hdr[69..77].try_into().ok()?),
        pixel_payload_len: u64::from_le_bytes(hdr[77..85].try_into().ok()?),
    })
}

fn read_validated_meta(
    reader: &mut impl Read,
    hdr: &CacheHeader,
    loader: &dyn ImageLoader,
    max_threads: usize,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<(Compiled, Growing)> {
    if hdr.stamps_len > 64 << 20 || hdr.meta_raw_len > 256 << 20 || hdr.meta_comp_len > 256 << 20 {
        return None;
    }
    let mut stamps_raw = vec![0u8; hdr.stamps_len as usize];
    reader.read_exact(&mut stamps_raw).ok()?;
    if fast_hash64_with_threads(&stamps_raw, max_threads) != hdr.stamps_hash {
        return None;
    }
    let mut sr = BinReader::new(&stamps_raw);
    let stamps = read_stamps(&mut sr)?;
    if !sr.buf.is_empty() || !validate_stamps(&stamps) {
        return None;
    }
    let mut meta_comp = vec![0u8; hdr.meta_comp_len as usize];
    reader.read_exact(&mut meta_comp).ok()?;
    let mut meta_raw = vec![0u8; hdr.meta_raw_len as usize];
    decompress_blob_with_threads(hdr.meta_flag, &meta_comp, &mut meta_raw, max_threads)?;
    if fast_hash64_with_threads(&meta_raw, max_threads) != hdr.meta_hash {
        return None;
    }
    decode_metadata(&meta_raw, loader)
}

/// Reads ONLY the metadata header of a compiled cache file, returning a
/// `pixels = false` `(Compiled, Growing)` without reading or decompressing any
/// atlas page pixel buffers.
pub fn read_cache_metadata(
    path: &Path,
    expected_key: u64,
    loader: &dyn ImageLoader,
) -> Option<(Compiled, Growing)> {
    read_cache_metadata_stamped(path, expected_key, loader, |_| true)
}

/// Like [`read_cache_metadata`], invoking `validate_stamps` on the embedded
/// file stamps before decoding metadata.
pub fn read_cache_metadata_stamped(
    path: &Path,
    expected_key: u64,
    loader: &dyn ImageLoader,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<(Compiled, Growing)> {
    read_cache_metadata_stamped_with_threads(path, expected_key, loader, default_threads(), validate_stamps)
}

/// Like [`read_cache_metadata_stamped`], bounding worker threads (`<= 1` spawns
/// zero threads).
pub fn read_cache_metadata_stamped_with_threads(
    path: &Path,
    expected_key: u64,
    loader: &dyn ImageLoader,
    max_threads: usize,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<(Compiled, Growing)> {
    let threads = effective_threads(max_threads);
    let mut reader = BufReader::new(File::open(path).ok()?);
    let hdr = read_header(&mut reader, expected_key)?;
    let (compiled, mut growing) =
        read_validated_meta(&mut reader, &hdr, loader, threads, validate_stamps)?;
    growing.pixels = false;
    Some((compiled, growing))
}

/// Reads a full compiled atlas (metadata + RGBA and index pages) and its
/// `Growing` state from `path`.
pub fn read_cache(
    path: &Path,
    expected_key: u64,
    loader: &dyn ImageLoader,
) -> Option<(Compiled, Growing)> {
    read_cache_stamped(path, expected_key, loader, |_| true)
}

/// Like [`read_cache`], invoking `validate_stamps` on the embedded file stamps
/// before reading/decompressing atlas pages.
pub fn read_cache_stamped(
    path: &Path,
    expected_key: u64,
    loader: &dyn ImageLoader,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<(Compiled, Growing)> {
    read_cache_stamped_with_threads(path, expected_key, loader, default_threads(), validate_stamps)
}

/// Like [`read_cache_stamped`], bounding worker threads (`<= 1` spawns zero
/// threads).
pub fn read_cache_stamped_with_threads(
    path: &Path,
    expected_key: u64,
    loader: &dyn ImageLoader,
    max_threads: usize,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<(Compiled, Growing)> {
    let threads = effective_threads(max_threads);
    let mut file = File::open(path).ok()?;
    let hdr = read_header(&mut file, expected_key)?;
    if hdr.pixel_hdr_len > 64 << 20 || hdr.pixel_payload_len > 2 << 30 {
        return None;
    }
    let (mut compiled, growing) =
        read_validated_meta(&mut file, &hdr, loader, threads, validate_stamps)?;
    let mut pixel_payload = vec![0u8; hdr.pixel_payload_len as usize];
    file.read_exact(&mut pixel_payload).ok()?;

    let ph_len = hdr.pixel_hdr_len as usize;
    if ph_len > pixel_payload.len() {
        return None;
    }
    let (ph_bytes, comp_stream) = pixel_payload.split_at(ph_len);
    if fast_hash64_with_threads(ph_bytes, threads) != hdr.pixel_hdr_hash {
        return None;
    }
    let mut pr = BinReader::new(ph_bytes);
    let rgba_count = pr.u32()? as usize;
    let index_count = pr.u32()? as usize;
    let mut rgba_dims = Vec::with_capacity(rgba_count);
    for _ in 0..rgba_count {
        let w = pr.u32()?;
        let h = pr.u32()?;
        let used_h = pr.u32()?;
        if used_h > h {
            return None;
        }
        rgba_dims.push((w, h, used_h));
    }
    let mut index_dims = Vec::with_capacity(index_count);
    for _ in 0..index_count {
        let w = pr.u32()?;
        let h = pr.u32()?;
        let used_h = pr.u32()?;
        if used_h > h {
            return None;
        }
        index_dims.push((w, h, used_h));
    }
    let block_count = pr.u32()? as usize;
    let mut blocks: Vec<(u8, u64, &[u8])> = Vec::with_capacity(block_count);
    let mut cursor = 0usize;
    for _ in 0..block_count {
        let _raw_len = pr.u32()? as usize;
        let comp_len = pr.u32()? as usize;
        let flag = pr.u8()?;
        let hash = pr.u64()?;
        let end = cursor.checked_add(comp_len)?;
        if end > comp_stream.len() {
            return None;
        }
        blocks.push((flag, hash, &comp_stream[cursor..end]));
        cursor = end;
    }
    if !pr.buf.is_empty() || cursor != comp_stream.len() {
        return None;
    }

    // Allocate RGBA and index pages (in parallel when `threads > 1`, strictly
    // single-threaded when `threads <= 1`). Zero-initialization leaves unused
    // rows `used_h..height` zeroed cleanly without writing or decompressing them.
    let (rgba_pages, index_pages) = if threads <= 1 || rgba_count + index_count <= 1 {
        let mut rp = Vec::with_capacity(rgba_count);
        for &(w, h, _) in &rgba_dims {
            let count = (w as usize).checked_mul(h as usize)?;
            rp.push(RgbaImage { width: w, height: h, pixels: vec![[0u8; 4]; count] });
        }
        let mut ip = Vec::with_capacity(index_count);
        for &(w, h, _) in &index_dims {
            let count = (w as usize).checked_mul(h as usize)?;
            ip.push(IndexImage { width: w, height: h, pixels: vec![0u8; count] });
        }
        (Some(rp), Some(ip))
    } else {
        std::thread::scope(|scope| {
            let mut rgba_handles = Vec::with_capacity(rgba_count);
            for &(w, h, _) in &rgba_dims {
                rgba_handles.push(scope.spawn(move || {
                    let count = (w as usize).checked_mul(h as usize)?;
                    Some(RgbaImage { width: w, height: h, pixels: vec![[0u8; 4]; count] })
                }));
            }
            let mut idx_handles = Vec::with_capacity(index_count);
            for &(w, h, _) in &index_dims {
                idx_handles.push(scope.spawn(move || {
                    let count = (w as usize).checked_mul(h as usize)?;
                    Some(IndexImage { width: w, height: h, pixels: vec![0u8; count] })
                }));
            }
            let rp: Option<Vec<RgbaImage>> =
                rgba_handles.into_iter().map(|h| h.join().ok()?).collect();
            let ip: Option<Vec<IndexImage>> =
                idx_handles.into_iter().map(|h| h.join().ok()?).collect();
            (rp, ip)
        })
    };
    compiled.atlas.pages = rgba_pages?;
    compiled.atlas.index_pages = index_pages?;

    let mut dst_slices: Vec<&mut [u8]> =
        Vec::with_capacity(compiled.atlas.pages.len() + compiled.atlas.index_pages.len());
    for (page, &(_, _, used_h)) in compiled.atlas.pages.iter_mut().zip(&rgba_dims) {
        let used_bytes = (used_h as usize).checked_mul(page.width as usize)?.checked_mul(4)?;
        let raw: &mut [u8] = bytemuck::cast_slice_mut(&mut page.pixels);
        dst_slices.push(&mut raw[..used_bytes]);
    }
    for (page, &(_, _, used_h)) in compiled.atlas.index_pages.iter_mut().zip(&index_dims) {
        let used_bytes = (used_h as usize).checked_mul(page.width as usize)?;
        dst_slices.push(&mut page.pixels[..used_bytes]);
    }
    decompress_blocks_with_threads(&blocks, &mut dst_slices, threads)?;
    Some((compiled, growing))
}

// ---------------------------------------------------------------------------
// Incremental Growth Cache (`RDGROW01`)
// ---------------------------------------------------------------------------

fn encode_growth_meta(growth: &Growth, delta: &GrowingDelta) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.u32(growth.atlas.first);
    w.u32(growth.atlas.pages);
    w.u32(growth.atlas.index_pages);
    w.u32(growth.atlas.sprites.len() as u32);
    w.0.extend_from_slice(bytemuck::cast_slice(&growth.atlas.sprites));
    w.u32_slice(&growth.atlas.palettes);

    write_prefix_strings(&mut w, growth.sprite_names.len(), growth.sprite_names.iter().map(String::as_str));
    let set_names: Vec<String> = growth.sets.iter().map(|(n, _, _)| n.clone()).collect();
    write_prefix_strings(&mut w, set_names.len(), set_names.iter().map(String::as_str));
    for (_, frames, blend) in &growth.sets {
        w.u32(frames.len() as u32);
        for f in frames {
            w.u32(f.0);
        }
        write_blend(&mut w, *blend);
    }
    w.u32(growth.layer_values.len() as u32);
    for (layer_idx, names) in &growth.layer_values {
        w.u32(*layer_idx as u32);
        write_prefix_strings(&mut w, names.len(), names.iter().map(String::as_str));
    }
    write_font_sources(&mut w, &delta.font_sources);
    w.u32(growth.named.len() as u32);
    for (name, row) in &growth.named {
        w.str(name);
        w.u32(*row);
    }
    w.u32(growth.unavailable.len() as u32);
    for &id in &growth.unavailable {
        w.u32(id);
    }
    w.u32(growth.segments.len() as u32);
    for seg in &growth.segments {
        w.u32(seg.sprite_end as u32);
        w.u32(seg.set_end as u32);
        w.u32(seg.layer_value_end as u32);
    }

    // GrowingDelta
    write_shelves(&mut w, &delta.shelves.0);
    write_shelves(&mut w, &delta.shelves.1);
    write_texel_map(&mut w, delta.texels.iter().map(|(k, id)| (k, *id)));
    w.u32(delta.rows.len() as u32);
    for (row, idx) in &delta.rows {
        w.u32_slice(row);
        w.u32(*idx);
    }
    w.u32(delta.seen.len() as u32);
    for &k in &delta.seen {
        w.u64(k);
    }
    w.u32(delta.sheet_len.len() as u32);
    for (n, len) in &delta.sheet_len {
        w.str(n);
        w.u32(*len);
    }
    w.u64(delta.state_hash_after);
    w.0
}

fn decode_growth_meta(bytes: &[u8], loader: &dyn ImageLoader) -> Option<(Growth, GrowingDelta)> {
    let mut r = BinReader::new(bytes);
    let first = r.u32()?;
    let pages = r.u32()?;
    let index_pages = r.u32()?;
    let sprite_count = r.u32()? as usize;
    let sprite_raw = r.take(sprite_count.checked_mul(size_of::<SpriteDesc>())?)?;
    let mut sprites = vec![SpriteDesc::default(); sprite_count];
    bytemuck::cast_slice_mut(&mut sprites).copy_from_slice(sprite_raw);
    let palettes = r.u32_vec()?;

    let sprite_names = read_prefix_strings(&mut r)?;
    let set_names = read_prefix_strings(&mut r)?;
    let mut sets = Vec::with_capacity(set_names.len());
    for name in set_names {
        let fc = r.u32()? as usize;
        let mut frames = Vec::with_capacity(fc);
        for _ in 0..fc {
            frames.push(SpriteId(r.u32()?));
        }
        let blend = read_blend(&mut r)?;
        sets.push((name, frames, blend));
    }
    let lv_count = r.u32()? as usize;
    let mut layer_values = Vec::with_capacity(lv_count);
    for _ in 0..lv_count {
        let layer_idx = r.u32()? as usize;
        let names = read_prefix_strings(&mut r)?;
        layer_values.push((layer_idx, names));
    }
    let (fonts, font_sources) = read_font_sources(&mut r, loader)?;
    let named_count = r.u32()? as usize;
    let mut named = Vec::with_capacity(named_count);
    for _ in 0..named_count {
        named.push((r.str()?, r.u32()?));
    }
    let unavail_count = r.u32()? as usize;
    let mut unavailable = BTreeSet::new();
    for _ in 0..unavail_count {
        unavailable.insert(r.u32()?);
    }
    let seg_count = r.u32()? as usize;
    let mut segments = Vec::with_capacity(seg_count);
    for _ in 0..seg_count {
        segments.push(GrowthSegment {
            sprite_end: r.u32()? as usize,
            set_end: r.u32()? as usize,
            layer_value_end: r.u32()? as usize,
        });
    }

    let shelves = (read_shelves(&mut r)?, read_shelves(&mut r)?);
    let texels = read_texel_vec(&mut r)?;
    let row_count = r.u32()? as usize;
    let mut rows = Vec::with_capacity(row_count);
    for _ in 0..row_count {
        rows.push((Arc::new(r.u32_vec()?), r.u32()?));
    }
    let seen_count = r.u32()? as usize;
    let mut seen = Vec::with_capacity(seen_count);
    for _ in 0..seen_count {
        seen.push(r.u64()?);
    }
    let sl_count = r.u32()? as usize;
    let mut sheet_len = Vec::with_capacity(sl_count);
    for _ in 0..sl_count {
        sheet_len.push((r.str()?, r.u32()?));
    }
    let state_hash_after = r.u64()?;
    if !r.buf.is_empty() {
        return None;
    }

    let growth = Growth {
        atlas: AtlasGrowth {
            first,
            pages,
            index_pages,
            sprites,
            blits: Vec::new(),
            palettes,
        },
        sprite_names,
        sets,
        layer_values,
        fonts,
        named,
        unavailable,
        segments,
    };
    let delta = GrowingDelta {
        shelves,
        texels,
        rows,
        seen,
        sheet_len,
        font_sources,
        state_hash_after,
    };
    Some((growth, delta))
}

/// Atomically writes a compiled [`Growth`] + [`GrowingDelta`] to `path` with
/// parallel-compressed blit payloads and embedded input `stamps`.
pub fn write_growth_cache(
    path: &Path,
    key: u64,
    stamps: &[FileStamp],
    growth: &Growth,
    delta: &GrowingDelta,
) -> std::io::Result<()> {
    write_growth_cache_with_threads(path, key, stamps, growth, delta, default_threads())
}

/// Like [`write_growth_cache`], bounding worker threads (`<= 1` spawns zero
/// threads).
pub fn write_growth_cache_with_threads(
    path: &Path,
    key: u64,
    stamps: &[FileStamp],
    growth: &Growth,
    delta: &GrowingDelta,
    max_threads: usize,
) -> std::io::Result<()> {
    let threads = effective_threads(max_threads);
    let mut sw = BinWriter::new();
    write_stamps(&mut sw, stamps);
    let stamps_raw = sw.0;
    let stamps_hash = fast_hash64_with_threads(&stamps_raw, threads);

    let meta_raw = encode_growth_meta(growth, delta);
    let meta_hash = fast_hash64_with_threads(&meta_raw, threads);
    let (meta_flag, meta_comp) = compress_blob_with_threads(&meta_raw, threads);

    let mut blit_slices: Vec<&[u8]> = Vec::with_capacity(growth.atlas.blits.len());
    for b in &growth.atlas.blits {
        match &b.pixels {
            BlitPixels::Rgba(img) => blit_slices.push(img.as_bytes()),
            BlitPixels::Index(img) => blit_slices.push(&img.pixels),
        }
    }
    let blocks = compress_slices_with_threads(&blit_slices, threads);

    let mut blit_hdr = BinWriter::new();
    blit_hdr.u32(growth.atlas.blits.len() as u32);
    for b in &growth.atlas.blits {
        blit_hdr.u32(b.page);
        blit_hdr.u32(b.x);
        blit_hdr.u32(b.y);
        match &b.pixels {
            BlitPixels::Rgba(img) => {
                blit_hdr.u8(1);
                blit_hdr.u32(img.width);
                blit_hdr.u32(img.height);
            }
            BlitPixels::Index(img) => {
                blit_hdr.u8(0);
                blit_hdr.u32(img.width);
                blit_hdr.u32(img.height);
            }
        }
    }
    blit_hdr.u32(blocks.len() as u32);
    for blk in &blocks {
        blit_hdr.u32(blk.raw_len);
        blit_hdr.u32(blk.data.len() as u32);
        blit_hdr.u8(blk.flag);
        blit_hdr.u64(blk.hash);
    }
    let blit_hdr_bytes = blit_hdr.0;
    let blit_hdr_hash = fast_hash64_with_threads(&blit_hdr_bytes, threads);
    let blit_payload_len: u64 =
        blit_hdr_bytes.len() as u64 + blocks.iter().map(|b| b.data.len() as u64).sum::<u64>();

    atomic_write(path, |out| {
        out.write_all(GROWTH_MAGIC)?;
        out.write_all(&GROWTH_VERSION.to_le_bytes())?;
        out.write_all(&key.to_le_bytes())?;
        out.write_all(&(stamps_raw.len() as u64).to_le_bytes())?;
        out.write_all(&stamps_hash.to_le_bytes())?;
        out.write_all(&(meta_raw.len() as u64).to_le_bytes())?;
        out.write_all(&(meta_comp.len() as u64).to_le_bytes())?;
        out.write_all(&[meta_flag])?;
        out.write_all(&meta_hash.to_le_bytes())?;
        out.write_all(&(blit_hdr_bytes.len() as u64).to_le_bytes())?;
        out.write_all(&blit_hdr_hash.to_le_bytes())?;
        out.write_all(&blit_payload_len.to_le_bytes())?;

        out.write_all(&stamps_raw)?;
        out.write_all(&meta_comp)?;
        out.write_all(&blit_hdr_bytes)?;
        for b in &blocks {
            out.write_all(&b.data)?;
        }
        Ok(())
    })
}

fn read_growth_header(reader: &mut impl Read, expected_key: u64) -> Option<CacheHeader> {
    let mut hdr = [0u8; 85];
    reader.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != GROWTH_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(hdr[8..12].try_into().ok()?);
    let key = u64::from_le_bytes(hdr[12..20].try_into().ok()?);
    if version != GROWTH_VERSION || key != expected_key {
        return None;
    }
    Some(CacheHeader {
        stamps_len: u64::from_le_bytes(hdr[20..28].try_into().ok()?),
        stamps_hash: u64::from_le_bytes(hdr[28..36].try_into().ok()?),
        meta_raw_len: u64::from_le_bytes(hdr[36..44].try_into().ok()?),
        meta_comp_len: u64::from_le_bytes(hdr[44..52].try_into().ok()?),
        meta_flag: hdr[52],
        meta_hash: u64::from_le_bytes(hdr[53..61].try_into().ok()?),
        pixel_hdr_len: u64::from_le_bytes(hdr[61..69].try_into().ok()?),
        pixel_hdr_hash: u64::from_le_bytes(hdr[69..77].try_into().ok()?),
        pixel_payload_len: u64::from_le_bytes(hdr[77..85].try_into().ok()?),
    })
}

fn read_validated_growth_meta(
    reader: &mut impl Read,
    hdr: &CacheHeader,
    loader: &dyn ImageLoader,
    max_threads: usize,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<(Growth, GrowingDelta)> {
    if hdr.stamps_len > 64 << 20 || hdr.meta_raw_len > 256 << 20 || hdr.meta_comp_len > 256 << 20 {
        return None;
    }
    let mut stamps_raw = vec![0u8; hdr.stamps_len as usize];
    reader.read_exact(&mut stamps_raw).ok()?;
    if fast_hash64_with_threads(&stamps_raw, max_threads) != hdr.stamps_hash {
        return None;
    }
    let mut sr = BinReader::new(&stamps_raw);
    let stamps = read_stamps(&mut sr)?;
    if !sr.buf.is_empty() || !validate_stamps(&stamps) {
        return None;
    }
    let mut meta_comp = vec![0u8; hdr.meta_comp_len as usize];
    reader.read_exact(&mut meta_comp).ok()?;
    let mut meta_raw = vec![0u8; hdr.meta_raw_len as usize];
    decompress_blob_with_threads(hdr.meta_flag, &meta_comp, &mut meta_raw, max_threads)?;
    if fast_hash64_with_threads(&meta_raw, max_threads) != hdr.meta_hash {
        return None;
    }
    decode_growth_meta(&meta_raw, loader)
}

/// Reads ONLY the metadata + [`GrowingDelta`] of a cached growth without
/// reading or decompressing any blit pixels (for `pixels = false` callers).
pub fn read_growth_cache_metadata(
    path: &Path,
    expected_key: u64,
    loader: &dyn ImageLoader,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<(Growth, GrowingDelta)> {
    read_growth_cache_metadata_with_threads(path, expected_key, loader, default_threads(), validate_stamps)
}

/// Like [`read_growth_cache_metadata`], bounding worker threads (`<= 1` spawns
/// zero threads).
pub fn read_growth_cache_metadata_with_threads(
    path: &Path,
    expected_key: u64,
    loader: &dyn ImageLoader,
    max_threads: usize,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<(Growth, GrowingDelta)> {
    let threads = effective_threads(max_threads);
    let mut reader = BufReader::new(File::open(path).ok()?);
    let hdr = read_growth_header(&mut reader, expected_key)?;
    read_validated_growth_meta(&mut reader, &hdr, loader, threads, validate_stamps)
}

/// Reads a full cached [`Growth`] (including parallel-decompressed blits) and
/// its [`GrowingDelta`] from `path`.
pub fn read_growth_cache(
    path: &Path,
    expected_key: u64,
    loader: &dyn ImageLoader,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<(Growth, GrowingDelta)> {
    read_growth_cache_with_threads(path, expected_key, loader, default_threads(), validate_stamps)
}

/// Like [`read_growth_cache`], bounding worker threads (`<= 1` spawns zero
/// threads).
pub fn read_growth_cache_with_threads(
    path: &Path,
    expected_key: u64,
    loader: &dyn ImageLoader,
    max_threads: usize,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<(Growth, GrowingDelta)> {
    let threads = effective_threads(max_threads);
    let mut file = File::open(path).ok()?;
    let hdr = read_growth_header(&mut file, expected_key)?;
    if hdr.pixel_hdr_len > 64 << 20 || hdr.pixel_payload_len > 2 << 30 {
        return None;
    }
    let (mut growth, delta) =
        read_validated_growth_meta(&mut file, &hdr, loader, threads, validate_stamps)?;
    let mut blit_payload = vec![0u8; hdr.pixel_payload_len as usize];
    file.read_exact(&mut blit_payload).ok()?;

    let bh_len = hdr.pixel_hdr_len as usize;
    if bh_len > blit_payload.len() {
        return None;
    }
    let (bh_bytes, comp_stream) = blit_payload.split_at(bh_len);
    if fast_hash64_with_threads(bh_bytes, threads) != hdr.pixel_hdr_hash {
        return None;
    }
    let mut br = BinReader::new(bh_bytes);
    let blit_count = br.u32()? as usize;
    let mut blit_meta = Vec::with_capacity(blit_count);
    for _ in 0..blit_count {
        let page = br.u32()?;
        let x = br.u32()?;
        let y = br.u32()?;
        let is_rgba = match br.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let w = br.u32()?;
        let h = br.u32()?;
        blit_meta.push((page, x, y, is_rgba, w, h));
    }
    let block_count = br.u32()? as usize;
    let mut blocks: Vec<(u8, u64, &[u8])> = Vec::with_capacity(block_count);
    let mut cursor = 0usize;
    for _ in 0..block_count {
        let _raw_len = br.u32()? as usize;
        let comp_len = br.u32()? as usize;
        let flag = br.u8()?;
        let hash = br.u64()?;
        let end = cursor.checked_add(comp_len)?;
        if end > comp_stream.len() {
            return None;
        }
        blocks.push((flag, hash, &comp_stream[cursor..end]));
        cursor = end;
    }
    if !br.buf.is_empty() || cursor != comp_stream.len() {
        return None;
    }

    // Map each blit to its range of compressed blocks, then allocate,
    // decompress, and hash every blit inside parallel work-stealing workers
    // (or strictly single-threaded when `threads <= 1`).
    let mut blit_ranges: Vec<(usize, usize)> = Vec::with_capacity(blit_count);
    let mut bi = 0usize;
    for &(_, _, _, is_rgba, w, h) in &blit_meta {
        let byte_len = (w as usize)
            .checked_mul(h as usize)?
            .checked_mul(if is_rgba { 4 } else { 1 })?;
        let n_blks = if byte_len == 0 { 1 } else { byte_len.div_ceil(BLOCK_RAW_SIZE) };
        let end = bi.checked_add(n_blks)?;
        if end > blocks.len() {
            return None;
        }
        blit_ranges.push((bi, end));
        bi = end;
    }
    if bi != blocks.len() {
        return None;
    }

    let build_blit = |i: usize| -> Option<Blit> {
        let (page, x, y, is_rgba, w, h) = blit_meta[i];
        let (b_start, b_end) = blit_ranges[i];
        let count = (w as usize).checked_mul(h as usize)?;
        let mut pixels = if is_rgba {
            BlitPixels::Rgba(RgbaImage { width: w, height: h, pixels: vec![[0u8; 4]; count] })
        } else {
            BlitPixels::Index(IndexImage { width: w, height: h, pixels: vec![0u8; count] })
        };
        let dst_bytes: &mut [u8] = match &mut pixels {
            BlitPixels::Rgba(img) => bytemuck::cast_slice_mut(&mut img.pixels),
            BlitPixels::Index(img) => &mut img.pixels,
        };
        if dst_bytes.is_empty() {
            let (flag, hash, comp) = blocks[b_start];
            decompress_block_into(flag, comp, dst_bytes)?;
            if fast_hash64_chunk(0xCBF2_9CE4_8422_2325, dst_bytes) != hash {
                return None;
            }
        } else {
            for (chunk, &(flag, hash, comp)) in
                dst_bytes.chunks_mut(BLOCK_RAW_SIZE).zip(&blocks[b_start..b_end])
            {
                decompress_block_into(flag, comp, chunk)?;
                if fast_hash64_chunk(0xCBF2_9CE4_8422_2325, chunk) != hash {
                    return None;
                }
            }
        }
        Some(Blit { page, x, y, pixels })
    };

    let worker_threads = threads.min(16).min(blit_count).max(1);
    if worker_threads <= 1 || blit_count < 4 {
        let mut blits = Vec::with_capacity(blit_count);
        for i in 0..blit_count {
            blits.push(build_blit(i)?);
        }
        growth.atlas.blits = blits;
    } else {
        let ok = AtomicBool::new(true);
        let next = AtomicUsize::new(0);
        let partials: Vec<Vec<(usize, Blit)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_threads);
            for _ in 0..worker_threads {
                let ok_ref = &ok;
                let next_ref = &next;
                let build_ref = &build_blit;
                handles.push(scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        if !ok_ref.load(Ordering::Relaxed) {
                            break;
                        }
                        let i = next_ref.fetch_add(1, Ordering::Relaxed);
                        if i >= blit_count {
                            break;
                        }
                        match build_ref(i) {
                            Some(blit) => local.push((i, blit)),
                            None => {
                                ok_ref.store(false, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                    local
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        if !ok.load(Ordering::Acquire) {
            return None;
        }
        let mut slots: Vec<Option<Blit>> = (0..blit_count).map(|_| None).collect();
        for local in partials {
            for (i, blit) in local {
                slots[i] = Some(blit);
            }
        }
        growth.atlas.blits = slots.into_iter().collect::<Option<Vec<_>>>()?;
    }
    Some((growth, delta))
}

// ---------------------------------------------------------------------------
// Compact Table Codecs (`CALL_TAKE_TABLES`: zero pixels / zero blits)
// ---------------------------------------------------------------------------

fn pack_table_blob(magic: &[u8; 8], raw: &[u8]) -> Vec<u8> {
    let threads = default_threads();
    let hash = fast_hash64_with_threads(raw, threads);
    let (flag, comp) = compress_blob_with_threads(raw, threads);
    let mut out = Vec::with_capacity(37 + comp.len());
    out.extend_from_slice(magic);
    out.extend_from_slice(&TABLES_VERSION.to_le_bytes());
    out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
    out.extend_from_slice(&(comp.len() as u64).to_le_bytes());
    out.push(flag);
    out.extend_from_slice(&hash.to_le_bytes());
    out.extend_from_slice(&comp);
    out
}

fn unpack_table_blob(bytes: &[u8], expected_magic: &[u8; 8]) -> Result<Vec<u8>, String> {
    if bytes.len() < 37 {
        return Err("table payload truncated".into());
    }
    if &bytes[0..8] != expected_magic {
        return Err("table payload magic mismatch".into());
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if version != TABLES_VERSION {
        return Err(format!("unsupported table payload version {version}"));
    }
    let raw_len = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    let comp_len = u64::from_le_bytes(bytes[20..28].try_into().unwrap());
    let flag = bytes[28];
    let hash = u64::from_le_bytes(bytes[29..37].try_into().unwrap());
    if raw_len > 256 << 20 || comp_len as usize != bytes.len() - 37 {
        return Err("table payload length invalid".into());
    }
    let mut raw = vec![0u8; raw_len as usize];
    // Decode single-threaded so 32-bit guest callers never spawn threads.
    decompress_blob_with_threads(flag, &bytes[37..], &mut raw, 1)
        .ok_or_else(|| "table payload decompression failed".to_string())?;
    if fast_hash64_with_threads(&raw, 1) != hash {
        return Err("table payload checksum mismatch".into());
    }
    Ok(raw)
}

/// Encodes the pixel-free tables of `compiled` and `growing` into a compact,
/// versioned, checksummed byte vector (strips all RGBA/index atlas pages).
pub fn encode_compiled_tables(compiled: &Compiled, growing: &Growing) -> Vec<u8> {
    let raw = encode_metadata(compiled, growing).expect("metadata encoding is infallible in memory");
    pack_table_blob(TABLES_COMPILED_MAGIC, &raw)
}

/// Decodes a byte slice produced by [`encode_compiled_tables`], returning a
/// pixel-free [`Compiled`] and [`Growing`] (with `pixels = false` and exact
/// `shelves`, `state_hash`, and base reuse tables preserved).
pub fn decode_compiled_tables(
    bytes: &[u8],
    loader: &dyn ImageLoader,
) -> Result<(Compiled, Growing), String> {
    let raw = unpack_table_blob(bytes, TABLES_COMPILED_MAGIC)?;
    let (compiled, mut growing) = decode_metadata(&raw, loader)
        .ok_or_else(|| "compiled table metadata decode failed".to_string())?;
    growing.pixels = false;
    Ok((compiled, growing))
}

/// Encodes a pixel-free [`Growth`] and [`GrowingDelta`] into a compact,
/// versioned, checksummed byte vector (strips all `atlas.blits`).
pub fn encode_growth_tables(growth: &Growth, delta: &GrowingDelta) -> Vec<u8> {
    let raw = encode_growth_meta(growth, delta);
    pack_table_blob(TABLES_GROWTH_MAGIC, &raw)
}

/// Decodes a byte slice produced by [`encode_growth_tables`], returning a
/// blit-free [`Growth`] and [`GrowingDelta`].
pub fn decode_growth_tables(
    bytes: &[u8],
    loader: &dyn ImageLoader,
) -> Result<(Growth, GrowingDelta), String> {
    let raw = unpack_table_blob(bytes, TABLES_GROWTH_MAGIC)?;
    decode_growth_meta(&raw, loader)
        .ok_or_else(|| "growth table metadata decode failed".to_string())
}

// ---------------------------------------------------------------------------
// Order-Independent Content-Addressed Source Cache (`RDSRC01`)
// ---------------------------------------------------------------------------

/// One decoded frame stored in an order-independent [`SourceCacheEntry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CachedFramePixels {
    Rgba(RgbaImage),
    Index(IndexImage),
}

/// Precomputed blank-margin trim metadata for a single frame/cell/variant
/// inside an order-independent [`SourceCacheEntry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachedTrim {
    pub frame: u32,
    pub variant: u32,
    pub rect: [u32; 4],
    pub trim_x: u16,
    pub trim_y: u16,
    pub trim_w: u16,
    pub trim_h: u16,
    pub opaque: bool,
    pub binary: bool,
}

/// Order-independent content-addressed decoded asset cache entry (`RDSRC01`).
///
/// Independent of [`Growing::state_hash`], shelf cursors, and asset load order
/// so warm sessions reuse decoded frames, palettes, precomputed trims, and
/// sample boxes even when sheets or units load in different orders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceCacheEntry {
    pub frames: Vec<CachedFramePixels>,
    pub palettes: Vec<Vec<u32>>,
    pub trims: Vec<CachedTrim>,
    /// Precomputed `sample_from = "box"` rects: `(frame, variant, cell_rect, sample_box)`.
    pub sample_boxes: Vec<(u32, u32, [u32; 4], [u32; 4])>,
}

fn write_canonical_toml_value(w: &mut BinWriter, v: &toml::Value) {
    match v {
        toml::Value::String(s) => {
            w.u8(1);
            w.str(s);
        }
        toml::Value::Integer(i) => {
            w.u8(2);
            w.u64(*i as u64);
        }
        toml::Value::Float(f) => {
            w.u8(3);
            w.u64(f.to_bits());
        }
        toml::Value::Boolean(b) => {
            w.u8(4);
            w.bool(*b);
        }
        toml::Value::Datetime(dt) => {
            w.u8(5);
            w.str(&dt.to_string());
        }
        toml::Value::Array(arr) => {
            w.u8(6);
            w.u32(arr.len() as u32);
            for item in arr {
                write_canonical_toml_value(w, item);
            }
        }
        toml::Value::Table(tbl) => {
            w.u8(7);
            let mut keys: Vec<&str> = tbl.keys().map(String::as_str).collect();
            keys.sort_unstable();
            w.u32(keys.len() as u32);
            for k in keys {
                w.str(k);
                write_canonical_toml_value(w, &tbl[k]);
            }
        }
    }
}

/// Deterministic, cross-platform content key for an order-independent
/// [`SourceCacheEntry`], derived solely from the canonical asset identifier and
/// canonicalized loader `options`.
pub fn source_cache_key(canonical_source: &str, options: &toml::Table) -> u64 {
    let mut w = BinWriter::new();
    w.0.extend_from_slice(SOURCE_MAGIC);
    w.str(canonical_source);
    let mut keys: Vec<&str> = options.keys().map(String::as_str).collect();
    keys.sort_unstable();
    w.u32(keys.len() as u32);
    for k in keys {
        w.str(k);
        write_canonical_toml_value(&mut w, &options[k]);
    }
    fast_hash64_with_threads(&w.0, 1)
}

/// Atomically writes an order-independent [`SourceCacheEntry`] (`RDSRC01`) to
/// `path`, with embedded `stamps` and parallel-compressed frame payloads.
pub fn write_source_cache(
    path: &Path,
    key: u64,
    stamps: &[FileStamp],
    entry: &SourceCacheEntry,
) -> std::io::Result<()> {
    write_source_cache_with_threads(path, key, stamps, entry, default_threads())
}

/// Like [`write_source_cache`], bounding worker threads (`<= 1` spawns zero
/// threads).
pub fn write_source_cache_with_threads(
    path: &Path,
    key: u64,
    stamps: &[FileStamp],
    entry: &SourceCacheEntry,
    max_threads: usize,
) -> std::io::Result<()> {
    let threads = effective_threads(max_threads);
    let mut sw = BinWriter::new();
    write_stamps(&mut sw, stamps);
    let stamps_raw = sw.0;
    let stamps_hash = fast_hash64_with_threads(&stamps_raw, threads);

    let mut mw = BinWriter::new();
    mw.u32(entry.palettes.len() as u32);
    for pal in &entry.palettes {
        mw.u32_slice(pal);
    }
    mw.u32(entry.trims.len() as u32);
    for t in &entry.trims {
        mw.u32(t.frame);
        mw.u32(t.variant);
        for v in t.rect {
            mw.u32(v);
        }
        mw.u16(t.trim_x);
        mw.u16(t.trim_y);
        mw.u16(t.trim_w);
        mw.u16(t.trim_h);
        mw.bool(t.opaque);
        mw.bool(t.binary);
    }
    mw.u32(entry.sample_boxes.len() as u32);
    for &(frame, variant, rect, sbox) in &entry.sample_boxes {
        mw.u32(frame);
        mw.u32(variant);
        for v in rect {
            mw.u32(v);
        }
        for v in sbox {
            mw.u32(v);
        }
    }
    let meta_raw = mw.0;
    let meta_hash = fast_hash64_with_threads(&meta_raw, threads);
    let (meta_flag, meta_comp) = compress_blob_with_threads(&meta_raw, threads);

    let mut frame_slices: Vec<&[u8]> = Vec::with_capacity(entry.frames.len());
    for f in &entry.frames {
        match f {
            CachedFramePixels::Rgba(img) => frame_slices.push(img.as_bytes()),
            CachedFramePixels::Index(img) => frame_slices.push(&img.pixels),
        }
    }
    let blocks = compress_slices_with_threads(&frame_slices, threads);

    let mut frame_hdr = BinWriter::new();
    frame_hdr.u32(entry.frames.len() as u32);
    for f in &entry.frames {
        match f {
            CachedFramePixels::Rgba(img) => {
                frame_hdr.u8(1);
                frame_hdr.u32(img.width);
                frame_hdr.u32(img.height);
            }
            CachedFramePixels::Index(img) => {
                frame_hdr.u8(0);
                frame_hdr.u32(img.width);
                frame_hdr.u32(img.height);
            }
        }
    }
    frame_hdr.u32(blocks.len() as u32);
    for blk in &blocks {
        frame_hdr.u32(blk.raw_len);
        frame_hdr.u32(blk.data.len() as u32);
        frame_hdr.u8(blk.flag);
        frame_hdr.u64(blk.hash);
    }
    let frame_hdr_bytes = frame_hdr.0;
    let frame_hdr_hash = fast_hash64_with_threads(&frame_hdr_bytes, threads);
    let frame_payload_len: u64 =
        frame_hdr_bytes.len() as u64 + blocks.iter().map(|b| b.data.len() as u64).sum::<u64>();

    atomic_write(path, |out| {
        out.write_all(SOURCE_MAGIC)?;
        out.write_all(&SOURCE_VERSION.to_le_bytes())?;
        out.write_all(&key.to_le_bytes())?;
        out.write_all(&(stamps_raw.len() as u64).to_le_bytes())?;
        out.write_all(&stamps_hash.to_le_bytes())?;
        out.write_all(&(meta_raw.len() as u64).to_le_bytes())?;
        out.write_all(&(meta_comp.len() as u64).to_le_bytes())?;
        out.write_all(&[meta_flag])?;
        out.write_all(&meta_hash.to_le_bytes())?;
        out.write_all(&(frame_hdr_bytes.len() as u64).to_le_bytes())?;
        out.write_all(&frame_hdr_hash.to_le_bytes())?;
        out.write_all(&frame_payload_len.to_le_bytes())?;

        out.write_all(&stamps_raw)?;
        out.write_all(&meta_comp)?;
        out.write_all(&frame_hdr_bytes)?;
        for b in &blocks {
            out.write_all(&b.data)?;
        }
        Ok(())
    })
}

/// Reads an order-independent [`SourceCacheEntry`] (`RDSRC01`) from `path`,
/// verifying key, embedded `stamps`, and per-block integrity hashes.
pub fn read_source_cache(
    path: &Path,
    expected_key: u64,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<SourceCacheEntry> {
    read_source_cache_with_threads(path, expected_key, default_threads(), validate_stamps)
}

/// Like [`read_source_cache`], bounding worker threads (`<= 1` spawns zero
/// threads).
pub fn read_source_cache_with_threads(
    path: &Path,
    expected_key: u64,
    max_threads: usize,
    validate_stamps: impl FnOnce(&[FileStamp]) -> bool,
) -> Option<SourceCacheEntry> {
    let threads = effective_threads(max_threads);
    let mut file = File::open(path).ok()?;
    let mut hdr_buf = [0u8; 85];
    file.read_exact(&mut hdr_buf).ok()?;
    if &hdr_buf[0..8] != SOURCE_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(hdr_buf[8..12].try_into().ok()?);
    let key = u64::from_le_bytes(hdr_buf[12..20].try_into().ok()?);
    if version != SOURCE_VERSION || key != expected_key {
        return None;
    }
    let stamps_len = u64::from_le_bytes(hdr_buf[20..28].try_into().ok()?);
    let stamps_hash = u64::from_le_bytes(hdr_buf[28..36].try_into().ok()?);
    let meta_raw_len = u64::from_le_bytes(hdr_buf[36..44].try_into().ok()?);
    let meta_comp_len = u64::from_le_bytes(hdr_buf[44..52].try_into().ok()?);
    let meta_flag = hdr_buf[52];
    let meta_hash = u64::from_le_bytes(hdr_buf[53..61].try_into().ok()?);
    let frame_hdr_len = u64::from_le_bytes(hdr_buf[61..69].try_into().ok()?);
    let frame_hdr_hash = u64::from_le_bytes(hdr_buf[69..77].try_into().ok()?);
    let frame_payload_len = u64::from_le_bytes(hdr_buf[77..85].try_into().ok()?);

    if stamps_len > 64 << 20
        || meta_raw_len > 128 << 20
        || meta_comp_len > 128 << 20
        || frame_hdr_len > 64 << 20
        || frame_payload_len > 1 << 30
    {
        return None;
    }

    let mut stamps_raw = vec![0u8; stamps_len as usize];
    file.read_exact(&mut stamps_raw).ok()?;
    if fast_hash64_with_threads(&stamps_raw, threads) != stamps_hash {
        return None;
    }
    let mut sr = BinReader::new(&stamps_raw);
    let stamps = read_stamps(&mut sr)?;
    if !sr.buf.is_empty() || !validate_stamps(&stamps) {
        return None;
    }

    let mut meta_comp = vec![0u8; meta_comp_len as usize];
    file.read_exact(&mut meta_comp).ok()?;
    let mut meta_raw = vec![0u8; meta_raw_len as usize];
    decompress_blob_with_threads(meta_flag, &meta_comp, &mut meta_raw, threads)?;
    if fast_hash64_with_threads(&meta_raw, threads) != meta_hash {
        return None;
    }
    let mut mr = BinReader::new(&meta_raw);
    let pal_count = mr.u32()? as usize;
    let mut palettes = Vec::with_capacity(pal_count);
    for _ in 0..pal_count {
        palettes.push(mr.u32_vec()?);
    }
    let trim_count = mr.u32()? as usize;
    let mut trims = Vec::with_capacity(trim_count);
    for _ in 0..trim_count {
        trims.push(CachedTrim {
            frame: mr.u32()?,
            variant: mr.u32()?,
            rect: [mr.u32()?, mr.u32()?, mr.u32()?, mr.u32()?],
            trim_x: mr.u16()?,
            trim_y: mr.u16()?,
            trim_w: mr.u16()?,
            trim_h: mr.u16()?,
            opaque: mr.bool()?,
            binary: mr.bool()?,
        });
    }
    let sbox_count = mr.u32()? as usize;
    let mut sample_boxes = Vec::with_capacity(sbox_count);
    for _ in 0..sbox_count {
        let frame = mr.u32()?;
        let variant = mr.u32()?;
        let rect = [mr.u32()?, mr.u32()?, mr.u32()?, mr.u32()?];
        let sbox = [mr.u32()?, mr.u32()?, mr.u32()?, mr.u32()?];
        sample_boxes.push((frame, variant, rect, sbox));
    }
    if !mr.buf.is_empty() {
        return None;
    }

    let mut frame_payload = vec![0u8; frame_payload_len as usize];
    file.read_exact(&mut frame_payload).ok()?;
    let fh_len = frame_hdr_len as usize;
    if fh_len > frame_payload.len() {
        return None;
    }
    let (fh_bytes, comp_stream) = frame_payload.split_at(fh_len);
    if fast_hash64_with_threads(fh_bytes, threads) != frame_hdr_hash {
        return None;
    }
    let mut fr = BinReader::new(fh_bytes);
    let frame_count = fr.u32()? as usize;
    let mut frame_meta = Vec::with_capacity(frame_count);
    for _ in 0..frame_count {
        let is_rgba = match fr.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let w = fr.u32()?;
        let h = fr.u32()?;
        frame_meta.push((is_rgba, w, h));
    }
    let block_count = fr.u32()? as usize;
    let mut blocks: Vec<(u8, u64, &[u8])> = Vec::with_capacity(block_count);
    let mut cursor = 0usize;
    for _ in 0..block_count {
        let _raw_len = fr.u32()? as usize;
        let comp_len = fr.u32()? as usize;
        let flag = fr.u8()?;
        let hash = fr.u64()?;
        let end = cursor.checked_add(comp_len)?;
        if end > comp_stream.len() {
            return None;
        }
        blocks.push((flag, hash, &comp_stream[cursor..end]));
        cursor = end;
    }
    if !fr.buf.is_empty() || cursor != comp_stream.len() {
        return None;
    }

    let mut frames = Vec::with_capacity(frame_count);
    for &(is_rgba, w, h) in &frame_meta {
        let count = (w as usize).checked_mul(h as usize)?;
        if is_rgba {
            frames.push(CachedFramePixels::Rgba(RgbaImage {
                width: w,
                height: h,
                pixels: vec![[0u8; 4]; count],
            }));
        } else {
            frames.push(CachedFramePixels::Index(IndexImage {
                width: w,
                height: h,
                pixels: vec![0u8; count],
            }));
        }
    }
    let mut dst_slices: Vec<&mut [u8]> = Vec::with_capacity(frame_count);
    for f in &mut frames {
        match f {
            CachedFramePixels::Rgba(img) => dst_slices.push(bytemuck::cast_slice_mut(&mut img.pixels)),
            CachedFramePixels::Index(img) => dst_slices.push(&mut img.pixels),
        }
    }
    decompress_blocks_with_threads(&blocks, &mut dst_slices, threads)?;
    Some(SourceCacheEntry { frames, palettes, trims, sample_boxes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shelves_exact_roundtrip_across_partial_rows_and_pages() {
        let mut s = Shelves::new(256);
        for &(w, h) in &[
            (0u32, 0u32),
            (32, 16),
            (64, 24),
            (200, 40),
            (256, 200),
            (100, 12),
            (50, 30),
            (10, 10),
        ] {
            if w > 0 || h > 0 {
                s.place(w, h).unwrap();
            }
            let mut bw = BinWriter::new();
            write_shelves(&mut bw, &s);
            let mut br = BinReader::new(&bw.0);
            let restored = read_shelves(&mut br).unwrap();
            assert_eq!(restored, s, "mismatch after placing {w}x{h}");
        }
        // Multi-shelf height buckets, starting_at_page, and seal_open all roundtrip losslessly.
        let mut s2 = Shelves::starting_at_page(256, 3);
        s2.place(40, 16).unwrap();
        s2.place(40, 48).unwrap();
        s2.place(40, 20).unwrap();
        s2.seal_open();
        s2.place(30, 16).unwrap();
        let mut bw = BinWriter::new();
        write_shelves(&mut bw, &s2);
        let mut br = BinReader::new(&bw.0);
        let restored2 = read_shelves(&mut br).unwrap();
        assert_eq!(restored2, s2);
        assert_eq!(restored2.sealed(), s2.sealed());
        assert_eq!(restored2.open_shelves(), s2.open_shelves());
    }

    #[test]
    fn source_cache_rdsrc01_roundtrip_and_stamp_invalidation() {
        let mut opts1 = toml::Table::new();
        opts1.insert("b".into(), toml::Value::Integer(2));
        opts1.insert("a".into(), toml::Value::Array(vec![toml::Value::Integer(254), toml::Value::Integer(255)]));
        let mut opts2 = toml::Table::new();
        opts2.insert("a".into(), toml::Value::Array(vec![toml::Value::Integer(254), toml::Value::Integer(255)]));
        opts2.insert("b".into(), toml::Value::Integer(2));
        let k1 = source_cache_key("Art/Units/Warrior/WarriorRun.flc", &opts1);
        let k2 = source_cache_key("Art/Units/Warrior/WarriorRun.flc", &opts2);
        assert_eq!(k1, k2, "canonical source_cache_key must be insertion-order independent");
        assert_ne!(k1, source_cache_key("Art/Units/Scout/ScoutRun.flc", &opts1));

        let entry = SourceCacheEntry {
            frames: vec![
                CachedFramePixels::Index(IndexImage::from_fn(24, 18, |x, y| ((x * 5 + y) % 256) as u8)),
                CachedFramePixels::Rgba(RgbaImage::from_fn(12, 10, |x, y| [x as u8, y as u8, 200, 255])),
            ],
            palettes: vec![(0..256u32).map(|i| i | 0xFF00_0000).collect()],
            trims: vec![CachedTrim {
                frame: 0,
                variant: 1,
                rect: [0, 0, 24, 18],
                trim_x: 2,
                trim_y: 3,
                trim_w: 20,
                trim_h: 12,
                opaque: false,
                binary: true,
            }],
            sample_boxes: vec![(0, 0, [0, 0, 24, 18], [2, 3, 20, 12])],
        };
        let stamps = vec![FileStamp {
            path: "Art/Units/Warrior/WarriorRun.flc".into(),
            len: 9876,
            mtime_secs: 1_700_000_000,
            mtime_nanos: 123_456,
            exists: true,
        }];
        let path = std::env::temp_dir().join(format!(
            "render-desc-rdsrc01-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        write_source_cache_with_threads(&path, k1, &stamps, &entry, 1).unwrap();
        assert!(read_source_cache_with_threads(&path, k1 ^ 1, 1, |_| true).is_none());
        assert!(read_source_cache_with_threads(&path, k1, 1, |_| false).is_none());
        let restored = read_source_cache_with_threads(&path, k1, 2, |s| s == stamps.as_slice()).unwrap();
        assert_eq!(restored, entry);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn lz_block_codec_roundtrips_zero_repetitive_and_incompressible() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0u8; 1],
            vec![0u8; 65536],
            vec![0xFFu8; 250_000],
            (0..200_000u32).map(|i| ((i / 17) ^ (i % 7)) as u8).collect(),
            (0..100_000u32)
                .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
                .collect(),
            {
                let mut v = vec![0u8; 300_000];
                for chunk in v.chunks_mut(128).step_by(3) {
                    for (j, b) in chunk.iter_mut().enumerate() {
                        *b = (j * 7 + 3) as u8;
                    }
                }
                v
            },
        ];
        for (idx, src) in cases.iter().enumerate() {
            let (flag, comp) = compress_block(src);
            let mut dst = vec![0xAAu8; src.len()];
            decompress_block_into(flag, &comp, &mut dst).unwrap_or_else(|| panic!("case {idx} failed"));
            assert_eq!(dst, *src, "case {idx} mismatch (flag={flag})");
        }
    }
}
