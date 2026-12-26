//! Versioned binary persistence for compiled [`crate::Compiled`] atlases and
//! their [`crate::Growing`] continuation state.
//!
//! Layout puts all lightweight metadata (grid, sprite descriptors, sets,
//! layers, palettes, fonts, and growing state) BEFORE raw atlas page pixels, so
//! [`read_cache_metadata`] can restore a layout-only `pixels = false` copy
//! without reading or allocating megabytes of atlas pages.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tile_render::{
    Atlas, Blend, ColorModel, IndexImage, LayerSpec, Layout, RgbaImage, Shelves, SpriteId,
    SpriteSetId, SpriteSets,
};
use tile_render_shared::SpriteDesc;

use crate::{fallback_font, AlphaTexels, Compiled, GridDesc, Growing, ImageLoader, LayoutDesc, TexelKey};

const MAGIC: &[u8; 8] = b"RDCACHE1";
const VERSION: u32 = 1;

fn fnv1a64(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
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
    w.u32(s.page_size);
    w.u32(s.pages);
    // Reconstructs the next available page boundary cleanly; any partially
    // filled trailing page advances to a fresh page on future growths so no
    // existing sprites are ever overwritten.
}

fn read_shelves(r: &mut BinReader<'_>) -> Option<Shelves> {
    let page_size = r.u32()?;
    let pages = r.u32()?;
    let mut s = Shelves::new(page_size);
    for _ in 0..pages {
        s.place(page_size, page_size).ok()?;
    }
    Some(s)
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
        off = off.checked_add(1 + frames.len() as u32).ok_or_else(|| {
            std::io::Error::other("sprite set table overflow")
        })?;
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

    w.u32(compiled.sprite_names.len() as u32);
    for n in &compiled.sprite_names {
        w.str(n);
    }
    w.u32(compiled.values.len() as u32);
    for ((layer, set), &v) in &compiled.values {
        w.str(layer);
        w.str(set);
        w.u32(v);
    }
    w.u32(compiled.set_ids.len() as u32);
    for (n, id) in &compiled.set_ids {
        w.str(n);
        w.u32(id.raw());
    }
    w.u32(compiled.set_blend.len() as u32);
    for (id, &b) in &compiled.set_blend {
        w.u32(id.raw());
        write_blend(&mut w, b);
    }
    w.u32(growing.font_sources.len() as u32);
    for (name, origin) in &growing.font_sources {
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
    w.u32(compiled.palette_rows.len() as u32);
    for (n, &r) in &compiled.palette_rows {
        w.str(n);
        w.u32(r);
    }
    w.u32(compiled.sprite_ids.len() as u32);
    for (n, id) in &compiled.sprite_ids {
        w.str(n);
        w.u32(id.0);
    }
    w.u32(compiled.unavailable.len() as u32);
    for &id in &compiled.unavailable {
        w.u32(id);
    }

    // Growing state
    w.bool(growing.pixels);
    w.u32(growing.page_size);
    write_shelves(&mut w, &growing.shelves.0);
    write_shelves(&mut w, &growing.shelves.1);
    w.u32(growing.texels.len() as u32);
    for ((src, frame, rect, alpha), id) in &growing.texels {
        w.str(src);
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

    let name_count = r.u32()? as usize;
    let mut sprite_names = Vec::with_capacity(name_count);
    for _ in 0..name_count {
        sprite_names.push(r.str()?);
    }
    let val_count = r.u32()? as usize;
    let mut values = HashMap::with_capacity(val_count);
    for _ in 0..val_count {
        let l = r.str()?;
        let s = r.str()?;
        let v = r.u32()?;
        values.insert((l, s), v);
    }
    let set_id_count = r.u32()? as usize;
    let mut set_ids = BTreeMap::new();
    for _ in 0..set_id_count {
        let n = r.str()?;
        let id = SpriteSetId::from_raw(r.u32()?);
        set_ids.insert(n, id);
    }
    let set_blend_count = r.u32()? as usize;
    let mut set_blend = HashMap::with_capacity(set_blend_count);
    for _ in 0..set_blend_count {
        let id = SpriteSetId::from_raw(r.u32()?);
        let b = read_blend(&mut r)?;
        set_blend.insert(id, b);
    }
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
    let pal_row_count = r.u32()? as usize;
    let mut palette_rows = HashMap::with_capacity(pal_row_count);
    for _ in 0..pal_row_count {
        let n = r.str()?;
        let row = r.u32()?;
        palette_rows.insert(n, row);
    }
    let sid_count = r.u32()? as usize;
    let mut sprite_ids = HashMap::with_capacity(sid_count);
    for _ in 0..sid_count {
        let n = r.str()?;
        let id = SpriteId(r.u32()?);
        sprite_ids.insert(n, id);
    }
    let unavail_count = r.u32()? as usize;
    let mut unavailable = BTreeSet::new();
    for _ in 0..unavail_count {
        unavailable.insert(r.u32()?);
    }

    let pixels = r.bool()?;
    let g_page_size = r.u32()?;
    let shelves = (read_shelves(&mut r)?, read_shelves(&mut r)?);
    let texel_count = r.u32()? as usize;
    let mut texels: HashMap<TexelKey, SpriteId> = HashMap::with_capacity(texel_count);
    for _ in 0..texel_count {
        let src = r.str()?;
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
        texels.insert((src, frame, rect, alpha), id);
    }
    let row_count = r.u32()? as usize;
    let mut rows = HashMap::with_capacity(row_count);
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
    let grid_bits = if r.bool()? { Some(r.u32()?) } else { let _ = r.u32()?; None };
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
    let mut seen = HashSet::with_capacity(seen_count);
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
        sprite_names,
        values,
        set_ids,
        set_blend,
        fonts,
        palette_rows,
        sprite_ids,
        unavailable,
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
    };
    Some((compiled, growing))
}

/// Atomically writes a compiled atlas and its `Growing` state to `path`, tagged
/// with `key` (typically a hash of the description text, max page size, and
/// resolved input file metadata).
pub fn write_cache(path: &Path, key: u64, compiled: &Compiled, growing: &Growing) -> std::io::Result<()> {
    let meta = encode_metadata(compiled, growing)?;
    let meta_hash = fnv1a64(0xcbf2_9ce4_8422_2325, &meta);
    let mut pixel_hash = 0xcbf2_9ce4_8422_2325u64;
    let mut pixel_bytes_len = 8u64; // rgba_count + index_count
    pixel_hash = fnv1a64(pixel_hash, &(compiled.atlas.pages.len() as u32).to_le_bytes());
    pixel_hash = fnv1a64(pixel_hash, &(compiled.atlas.index_pages.len() as u32).to_le_bytes());
    for page in &compiled.atlas.pages {
        pixel_hash = fnv1a64(pixel_hash, &page.width.to_le_bytes());
        pixel_hash = fnv1a64(pixel_hash, &page.height.to_le_bytes());
        let b = page.as_bytes();
        pixel_hash = fnv1a64(pixel_hash, b);
        pixel_bytes_len += 8 + b.len() as u64;
    }
    for page in &compiled.atlas.index_pages {
        pixel_hash = fnv1a64(pixel_hash, &page.width.to_le_bytes());
        pixel_hash = fnv1a64(pixel_hash, &page.height.to_le_bytes());
        pixel_hash = fnv1a64(pixel_hash, &page.pixels);
        pixel_bytes_len += 8 + page.pixels.len() as u64;
    }

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    {
        let mut out = BufWriter::new(File::create(&tmp)?);
        out.write_all(MAGIC)?;
        out.write_all(&VERSION.to_le_bytes())?;
        out.write_all(&key.to_le_bytes())?;
        out.write_all(&(meta.len() as u64).to_le_bytes())?;
        out.write_all(&meta_hash.to_le_bytes())?;
        out.write_all(&pixel_bytes_len.to_le_bytes())?;
        out.write_all(&pixel_hash.to_le_bytes())?;
        out.write_all(&meta)?;
        out.write_all(&(compiled.atlas.pages.len() as u32).to_le_bytes())?;
        out.write_all(&(compiled.atlas.index_pages.len() as u32).to_le_bytes())?;
        for page in &compiled.atlas.pages {
            out.write_all(&page.width.to_le_bytes())?;
            out.write_all(&page.height.to_le_bytes())?;
            out.write_all(page.as_bytes())?;
        }
        for page in &compiled.atlas.index_pages {
            out.write_all(&page.width.to_le_bytes())?;
            out.write_all(&page.height.to_le_bytes())?;
            out.write_all(&page.pixels)?;
        }
        out.flush()?;
    }
    std::fs::rename(&tmp, path)
}

fn read_header(reader: &mut impl Read, expected_key: u64) -> Option<(u64, u64, u64, u64)> {
    let mut hdr = [0u8; 52];
    reader.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(hdr[8..12].try_into().ok()?);
    let key = u64::from_le_bytes(hdr[12..20].try_into().ok()?);
    if version != VERSION || key != expected_key {
        return None;
    }
    let meta_len = u64::from_le_bytes(hdr[20..28].try_into().ok()?);
    let meta_hash = u64::from_le_bytes(hdr[28..36].try_into().ok()?);
    let pixel_len = u64::from_le_bytes(hdr[36..44].try_into().ok()?);
    let pixel_hash = u64::from_le_bytes(hdr[44..52].try_into().ok()?);
    Some((meta_len, meta_hash, pixel_len, pixel_hash))
}

/// Reads ONLY the metadata header of a compiled cache file, returning a
/// `pixels = false` `(Compiled, Growing)` without reading or allocating any
/// atlas page pixel buffers. Returns `None` on missing, stale, or corrupt files.
pub fn read_cache_metadata(path: &Path, expected_key: u64, loader: &dyn ImageLoader) -> Option<(Compiled, Growing)> {
    let mut reader = BufReader::new(File::open(path).ok()?);
    let (meta_len, meta_hash, _, _) = read_header(&mut reader, expected_key)?;
    if meta_len > 256 << 20 {
        return None;
    }
    let mut meta = vec![0u8; meta_len as usize];
    reader.read_exact(&mut meta).ok()?;
    if fnv1a64(0xcbf2_9ce4_8422_2325, &meta) != meta_hash {
        return None;
    }
    let (compiled, mut growing) = decode_metadata(&meta, loader)?;
    growing.pixels = false;
    Some((compiled, growing))
}

/// Reads a full compiled atlas (metadata + RGBA and index pages) and its
/// `Growing` state from `path`. Returns `None` on missing, stale, or corrupt files.
pub fn read_cache(path: &Path, expected_key: u64, loader: &dyn ImageLoader) -> Option<(Compiled, Growing)> {
    let mut reader = BufReader::new(File::open(path).ok()?);
    let (meta_len, meta_hash, pixel_len, pixel_hash) = read_header(&mut reader, expected_key)?;
    if meta_len > 256 << 20 || pixel_len < 8 || pixel_len > 2 << 30 {
        return None;
    }
    let mut meta = vec![0u8; meta_len as usize];
    reader.read_exact(&mut meta).ok()?;
    if fnv1a64(0xcbf2_9ce4_8422_2325, &meta) != meta_hash {
        return None;
    }
    let (mut compiled, growing) = decode_metadata(&meta, loader)?;
    let mut raw_pixels = vec![0u8; pixel_len as usize];
    reader.read_exact(&mut raw_pixels).ok()?;
    if fnv1a64(0xcbf2_9ce4_8422_2325, &raw_pixels) != pixel_hash {
        return None;
    }
    let mut r = BinReader::new(&raw_pixels);
    let rgba_count = r.u32()? as usize;
    let index_count = r.u32()? as usize;
    compiled.atlas.pages = Vec::with_capacity(rgba_count);
    for _ in 0..rgba_count {
        let width = r.u32()?;
        let height = r.u32()?;
        let count = (width as usize).checked_mul(height as usize)?;
        let raw = r.take(count.checked_mul(4)?)?;
        let mut pixels = vec![[0u8; 4]; count];
        bytemuck::cast_slice_mut(&mut pixels).copy_from_slice(raw);
        compiled.atlas.pages.push(RgbaImage { width, height, pixels });
    }
    compiled.atlas.index_pages = Vec::with_capacity(index_count);
    for _ in 0..index_count {
        let width = r.u32()?;
        let height = r.u32()?;
        let count = (width as usize).checked_mul(height as usize)?;
        let pixels = r.take(count)?.to_vec();
        compiled.atlas.index_pages.push(IndexImage { width, height, pixels });
    }
    if !r.buf.is_empty() {
        return None;
    }
    Some((compiled, growing))
}
