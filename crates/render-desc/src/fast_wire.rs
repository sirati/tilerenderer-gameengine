//! Fast compact UTF-8 wire representation for [`crate::Addition`]
//! (`#!rd-fast-v1\n`) and [`crate::Description`] (`#!rd-fast-v2\n`),
//! eliminating multi-MiB TOML serialization and `toml::from_str`
//! deserialization overhead during startup, scenario switches, preload, and
//! dynamic asset growth while staying 100% compatible with plain TOML.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::{
    Addition, BlendDesc, DescError, Description, FontDesc, FontSheetDesc, GridDesc, ImageDesc,
    LayerDesc, LayoutDesc, PaletteDesc, SampleFrom, Sampling, SetDesc, SheetDesc, SheetScaling,
};

pub const FAST_ADDITION_MAGIC: &str = "#!rd-fast-v1\n";
pub const FAST_DESCRIPTION_MAGIC: &str = "#!rd-fast-v2\n";

fn escape_field(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
}

fn unescape_field(s: &str) -> Result<String, String> {
    if !s.contains('\\') {
        return Ok(s.to_owned());
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(other) => return Err(format!("unknown escape \\{other}")),
                None => return Err("trailing backslash".into()),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn scaling_code(s: SheetScaling) -> u8 {
    match s {
        SheetScaling::Scale => 0,
        SheetScaling::ScaleKeepAnchor => 1,
        SheetScaling::Keep => 2,
    }
}

fn parse_scaling(s: &str) -> Result<SheetScaling, String> {
    match s {
        "0" => Ok(SheetScaling::Scale),
        "1" => Ok(SheetScaling::ScaleKeepAnchor),
        "2" => Ok(SheetScaling::Keep),
        _ => Err(format!("bad scaling {s:?}")),
    }
}

fn sampling_code(s: Sampling) -> u8 {
    match s {
        Sampling::Nearest => 0,
        Sampling::UiBackground => 1,
        Sampling::SubpixelDualMask => 2,
    }
}

fn parse_sampling(s: &str) -> Result<Sampling, String> {
    match s {
        "0" => Ok(Sampling::Nearest),
        "1" => Ok(Sampling::UiBackground),
        "2" => Ok(Sampling::SubpixelDualMask),
        _ => Err(format!("bad sampling {s:?}")),
    }
}

fn sample_from_code(s: SampleFrom) -> u8 {
    match s {
        SampleFrom::Cell => 0,
        SampleFrom::Box => 1,
    }
}

fn parse_sample_from(s: &str) -> Result<SampleFrom, String> {
    match s {
        "0" => Ok(SampleFrom::Cell),
        "1" => Ok(SampleFrom::Box),
        _ => Err(format!("bad sample_from {s:?}")),
    }
}

#[inline]
fn push_i64(out: &mut String, v: i64) {
    if v < 0 {
        out.push('-');
        push_u64(out, v.unsigned_abs());
        return;
    }
    push_u64(out, v as u64);
}

#[inline]
fn push_u64(out: &mut String, mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = 20;
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    // Safe: all bytes are ASCII digits '0'..='9'.
    out.push_str(std::str::from_utf8(&buf[i..]).unwrap());
}

fn encode_toml_table(tbl: &toml::Table, out: &mut String) {
    out.push('T');
    push_u64(out, tbl.len() as u64);
    out.push(':');
    for (k, val) in tbl {
        push_u64(out, k.len() as u64);
        out.push(':');
        out.push_str(k);
        out.push('=');
        encode_toml_value(val, out);
        out.push(';');
    }
}

fn encode_toml_value(v: &toml::Value, out: &mut String) {
    match v {
        toml::Value::Boolean(b) => {
            out.push('b');
            out.push(if *b { '1' } else { '0' });
        }
        toml::Value::Integer(i) => {
            out.push('i');
            push_i64(out, *i);
        }
        toml::Value::Float(f) => {
            out.push('f');
            push_u64(out, f.to_bits());
        }
        toml::Value::String(s) => {
            out.push('s');
            push_u64(out, s.len() as u64);
            out.push(':');
            out.push_str(s);
        }
        toml::Value::Array(arr) => {
            // Fast path for integer arrays (e.g. `transparent = [...]`, `remap = [...]`).
            if arr.iter().all(toml::Value::is_integer) {
                out.push('I');
                push_u64(out, arr.len() as u64);
                out.push(':');
                for (idx, item) in arr.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    push_i64(out, item.as_integer().unwrap());
                }
                out.push(';');
                return;
            }
            out.push('A');
            push_u64(out, arr.len() as u64);
            out.push(':');
            for item in arr {
                encode_toml_value(item, out);
                out.push(';');
            }
        }
        toml::Value::Table(tbl) => encode_toml_table(tbl, out),
        toml::Value::Datetime(dt) => {
            let s = dt.to_string();
            out.push('d');
            push_u64(out, s.len() as u64);
            out.push(':');
            out.push_str(&s);
        }
    }
}

struct ValParser<'a> {
    s: &'a str,
}

impl<'a> ValParser<'a> {
    fn take_byte(&mut self) -> Result<u8, String> {
        let b = *self.s.as_bytes().first().ok_or("unexpected EOF")?;
        self.s = &self.s[1..];
        Ok(b)
    }

    fn take_until(&mut self, delim: char) -> Result<&'a str, String> {
        let pos = self.s.find(delim).ok_or_else(|| format!("missing {delim:?}"))?;
        let head = &self.s[..pos];
        self.s = &self.s[pos + delim.len_utf8()..];
        Ok(head)
    }

    fn take_len_str(&mut self) -> Result<&'a str, String> {
        let n: usize = self.take_until(':')?.parse().map_err(|_| "bad len")?;
        if self.s.len() < n {
            return Err("truncated string".into());
        }
        let head = &self.s[..n];
        self.s = &self.s[n..];
        Ok(head)
    }

    fn parse_val(&mut self) -> Result<toml::Value, String> {
        match self.take_byte()? {
            b'b' => match self.take_byte()? {
                b'0' => Ok(toml::Value::Boolean(false)),
                b'1' => Ok(toml::Value::Boolean(true)),
                _ => Err("bad bool".into()),
            },
            b'i' => {
                let end = self
                    .s
                    .find(|c: char| !c.is_ascii_digit() && c != '-')
                    .unwrap_or(self.s.len());
                let num = &self.s[..end];
                self.s = &self.s[end..];
                Ok(toml::Value::Integer(num.parse().map_err(|_| "bad int")?))
            }
            b'f' => {
                let end = self
                    .s
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(self.s.len());
                let bits: u64 = self.s[..end].parse().map_err(|_| "bad float")?;
                self.s = &self.s[end..];
                Ok(toml::Value::Float(f64::from_bits(bits)))
            }
            b's' => Ok(toml::Value::String(self.take_len_str()?.to_owned())),
            b'd' => {
                let dt = self.take_len_str()?;
                Ok(toml::Value::Datetime(dt.parse().map_err(|_| "bad datetime")?))
            }
            b'I' => {
                let n: usize = self.take_until(':')?.parse().map_err(|_| "bad I len")?;
                let body = self.take_until(';')?;
                let mut out = Vec::with_capacity(n);
                if !body.is_empty() {
                    for part in body.split(',') {
                        out.push(toml::Value::Integer(part.parse().map_err(|_| "bad I item")?));
                    }
                }
                Ok(toml::Value::Array(out))
            }
            b'A' => {
                let n: usize = self.take_until(':')?.parse().map_err(|_| "bad A len")?;
                let mut out = Vec::with_capacity(n);
                for _ in 0..n {
                    out.push(self.parse_val()?);
                    if self.take_byte()? != b';' {
                        return Err("expected ';' after array item".into());
                    }
                }
                Ok(toml::Value::Array(out))
            }
            b'T' => {
                let n: usize = self.take_until(':')?.parse().map_err(|_| "bad T len")?;
                let mut tbl = toml::Table::with_capacity(n);
                for _ in 0..n {
                    let k = self.take_len_str()?.to_owned();
                    if self.take_byte()? != b'=' {
                        return Err("expected '=' in table".into());
                    }
                    let v = self.parse_val()?;
                    if self.take_byte()? != b';' {
                        return Err("expected ';' after table entry".into());
                    }
                    tbl.insert(k, v);
                }
                Ok(toml::Value::Table(tbl))
            }
            other => Err(format!("unknown value tag {}", other as char)),
        }
    }
}

fn encode_options(tbl: &toml::Table, out: &mut String) {
    if tbl.is_empty() {
        return;
    }
    let mut raw = String::new();
    encode_toml_table(tbl, &mut raw);
    escape_field(&raw, out);
}

fn decode_options(field: &str) -> Result<toml::Table, String> {
    if field.is_empty() {
        return Ok(toml::Table::new());
    }
    let raw = unescape_field(field)?;
    let mut p = ValParser { s: &raw };
    match p.parse_val()? {
        toml::Value::Table(t) if p.s.is_empty() => Ok(t),
        _ => Err("bad options table".into()),
    }
}

fn encode_rects(rects: &Option<Vec<[u32; 4]>>, out: &mut String) {
    if let Some(list) = rects {
        for (i, [x, y, w, h]) in list.iter().enumerate() {
            if i > 0 {
                out.push(';');
            }
            let _ = write!(out, "{x},{y},{w},{h}");
        }
    }
}

fn decode_rects(field: &str) -> Result<Option<Vec<[u32; 4]>>, String> {
    if field.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::new();
    for part in field.split(';') {
        let mut it = part.split(',');
        let mut next = || -> Result<u32, String> {
            it.next().ok_or("short rect")?.parse().map_err(|_| "bad rect int".into())
        };
        out.push([next()?, next()?, next()?, next()?]);
    }
    Ok(Some(out))
}

/// Encodes `addition` in the compact `#!rd-fast-v1` UTF-8 wire format.
/// Falls back cleanly for any exotic features by encoding all fields faithfully.
pub(crate) fn encode_fast(addition: &Addition) -> String {
    let mut out = String::with_capacity(
        64 + addition.images.len() * 64
            + addition.sheets.len() * 64
            + addition.font_sheets.len() * 4096
            + addition.sets.len() * 48,
    );
    out.push_str(FAST_ADDITION_MAGIC);
    encode_addition_sections(
        &addition.images,
        &addition.sheets,
        &addition.font_sheets,
        &addition.sets,
        &addition.fonts,
        &addition.palettes,
        &mut out,
    );
    out
}

/// Encodes a full `Description` in the compact `#!rd-fast-v2` UTF-8 wire format.
pub(crate) fn encode_fast_description(desc: &Description) -> String {
    let mut out = String::with_capacity(
        256 + desc.layers.len() * 96
            + desc.images.len() * 64
            + desc.sheets.len() * 64
            + desc.font_sheets.len() * 4096
            + desc.sets.len() * 48,
    );
    out.push_str(FAST_DESCRIPTION_MAGIC);
    let layout_code = match desc.grid.layout {
        LayoutDesc::Orthogonal => 0u8,
        LayoutDesc::Staggered => 1u8,
    };
    let _ = write!(out, "G\t{layout_code}\t{},{}\t", desc.grid.step[0], desc.grid.step[1]);
    if let Some(bits) = desc.grid.color_bits {
        push_u64(&mut out, u64::from(bits));
    }
    out.push('\t');
    push_u64(&mut out, u64::from(desc.largest));
    out.push('\n');
    if !desc.loader.is_empty() {
        out.push_str("LD\t");
        encode_options(&desc.loader, &mut out);
        out.push('\n');
    }
    if !desc.blank_loader.is_empty() {
        out.push_str("BL\t");
        encode_options(&desc.blank_loader, &mut out);
        out.push('\n');
    }
    for layer in &desc.layers {
        let flags: u32 = u32::from(layer.per_cell_phase)
            | (u32::from(layer.per_cell_offset) << 1)
            | (u32::from(layer.descending) << 2)
            | (u32::from(layer.hidden) << 3)
            | (u32::from(layer.palettes) << 4);
        let blend = match layer.blend {
            BlendDesc::Alpha => 0u32,
            BlendDesc::Scale(d) => d,
        };
        out.push_str("L\t");
        escape_field(&layer.name, &mut out);
        let _ = write!(
            out,
            "\t{},{}\t{}\t{}\t{}\t{}\t{},{}\t{}\t{}",
            layer.offset[0],
            layer.offset[1],
            layer.ticks_per_frame,
            layer.viewer_ms_per_frame,
            flags,
            layer.pass,
            layer.cull_offset[0],
            layer.cull_offset[1],
            blend,
            layer.category,
        );
        for s in &layer.sets {
            out.push('\t');
            escape_field(s, &mut out);
        }
        out.push('\n');
    }
    encode_addition_sections(
        &desc.images,
        &desc.sheets,
        &desc.font_sheets,
        &desc.sets,
        &desc.fonts,
        &desc.palettes,
        &mut out,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn encode_addition_sections(
    images: &BTreeMap<String, ImageDesc>,
    sheets: &BTreeMap<String, SheetDesc>,
    font_sheets: &BTreeMap<String, FontSheetDesc>,
    sets: &BTreeMap<String, SetDesc>,
    fonts: &BTreeMap<String, FontDesc>,
    palettes: &BTreeMap<String, PaletteDesc>,
    out: &mut String,
) {
    // Deduplicate identical image option tables (e.g. unit shadow/smoke/body
    // 256-entry transparent arrays) into `O\t<id>\t<encoded>` records referenced
    // as `@<id>`, shrinking unit addition wire payloads by >10x.
    let mut opt_dict: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut img_opt_refs: Vec<Option<usize>> = Vec::with_capacity(images.len());
    let mut opt_defs: Vec<(usize, String)> = Vec::new();
    for img in images.values() {
        if img.options.is_empty() {
            img_opt_refs.push(None);
        } else {
            let mut enc = String::new();
            encode_options(&img.options, &mut enc);
            let id = match opt_dict.get(&enc) {
                Some(&id) => id,
                None => {
                    let id = opt_defs.len();
                    opt_dict.insert(enc.clone(), id);
                    opt_defs.push((id, enc));
                    id
                }
            };
            img_opt_refs.push(Some(id));
        }
    }
    for (id, enc) in &opt_defs {
        let _ = write!(out, "O\t{id}\t{enc}\n");
    }
    for ((name, img), opt_ref) in images.iter().zip(img_opt_refs) {
        out.push_str("I\t");
        escape_field(name, out);
        out.push('\t');
        escape_field(&img.source, out);
        out.push('\t');
        if let Some(id) = opt_ref {
            let _ = write!(out, "@{id}");
        }
        out.push('\n');
    }
    for (name, fs) in font_sheets {
        out.push_str("FS\t");
        escape_field(name, out);
        out.push('\t');
        escape_field(&fs.image, out);
        out.push('\t');
        if let Some(g) = &fs.group {
            escape_field(g, out);
        }
        let _ = write!(out, "\t{}\t{}\t", scaling_code(fs.scaling), sampling_code(fs.sampling));
        for (i, g) in fs.glyphs.iter().enumerate() {
            if i > 0 {
                out.push(';');
            }
            push_i64(out, i64::from(g[0]));
            out.push(',');
            push_i64(out, i64::from(g[1]));
            out.push(',');
            push_i64(out, i64::from(g[2]));
            out.push(',');
            push_i64(out, i64::from(g[3]));
            out.push(',');
            push_i64(out, i64::from(g[4]));
            out.push(',');
            push_i64(out, i64::from(g[5]));
            out.push(',');
            push_i64(out, i64::from(g[6]));
        }
        out.push('\n');
    }
    for (name, sh) in sheets {
        let extended = sh.outline.is_some()
            || sh.anchor_marks.is_some()
            || sh.variants.is_some()
            || sh.only.is_some()
            || sh.scaled_origin.is_some()
            || sh.palette_image.is_some();
        if extended {
            out.push_str("SX\t");
        } else {
            out.push_str("SH\t");
        }
        escape_field(name, out);
        out.push('\t');
        escape_field(&sh.image, out);
        out.push('\t');
        if let Some(sp) = &sh.sprite {
            escape_field(sp, out);
        }
        let _ = write!(
            out,
            "\t{}\t{},{}\t",
            sh.frame, sh.cell[0], sh.cell[1]
        );
        if let Some([gx, gy]) = sh.grid {
            let _ = write!(out, "{gx},{gy}");
        }
        let _ = write!(
            out,
            "\t{},{}\t{},{}\t{},{}\t",
            sh.origin[0], sh.origin[1], sh.spacing[0], sh.spacing[1], sh.anchor[0], sh.anchor[1]
        );
        if let Some(g) = &sh.group {
            escape_field(g, out);
        }
        let _ = write!(
            out,
            "\t{}\t{}\t{}\t{}\t{}\t{}\t",
            sh.first_index,
            sh.index_stride,
            sample_from_code(sh.sample_from),
            scaling_code(sh.scaling),
            sampling_code(sh.sampling),
            u8::from(sh.all_frames),
        );
        encode_rects(&sh.alpha_keep, out);
        out.push('\t');
        encode_rects(&sh.alpha_clear, out);
        out.push('\t');
        if let Some([rw, rh]) = sh.resize {
            let _ = write!(out, "{rw},{rh}");
        }
        out.push('\t');
        if let Some([sx, sy]) = sh.resize_step {
            let _ = write!(out, "{sx},{sy},{},{}", sh.resize_offset[0], sh.resize_offset[1]);
        }
        if extended {
            out.push('\t');
            if let Some([sx, sy]) = sh.scaled_origin {
                let _ = write!(out, "{sx},{sy}");
            }
            out.push('\t');
            if let Some([r, g, b]) = sh.anchor_marks {
                let _ = write!(out, "{r},{g},{b}");
            }
            out.push('\t');
            if let Some(o) = &sh.outline {
                let _ = write!(
                    out,
                    "{},{},{},{},{},{}",
                    o.width, o.color[0], o.color[1], o.color[2], o.color[3], u8::from(o.smooth)
                );
            }
            out.push('\t');
            if let Some(only) = &sh.only {
                for (i, v) in only.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let _ = write!(out, "{v}");
                }
            }
            out.push('\t');
            if let Some(vars) = &sh.variants {
                for (i, v) in vars.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let _ = write!(out, "{v}");
                }
            }
            out.push('\t');
            if let Some(pi) = &sh.palette_image {
                escape_field(pi, out);
            }
        }
        out.push('\n');
    }
    for (name, set) in sets {
        let blend = match set.blend {
            BlendDesc::Alpha => 0u32,
            BlendDesc::Scale(d) => d,
        };
        if let Some((prefix, start, count)) = detect_contiguous_frames(&set.frames) {
            let _ = write!(out, "SR\t");
            escape_field(name, out);
            let _ = write!(out, "\t{blend}\t");
            escape_field(prefix, out);
            let _ = write!(out, "\t{start}\t{count}\n");
            continue;
        }
        out.push_str("S\t");
        escape_field(name, out);
        let _ = write!(out, "\t{blend}");
        for f in &set.frames {
            out.push('\t');
            escape_field(f, out);
        }
        out.push('\n');
    }
    for (name, font) in fonts {
        out.push_str("F\t");
        escape_field(name, out);
        out.push('\t');
        escape_field(&font.source, out);
        let _ = writeln!(out, "\t{}", font.index);
    }
    for (name, pal) in palettes {
        out.push_str("P\t");
        escape_field(name, out);
        out.push('\t');
        if let Some(s) = &pal.source {
            escape_field(s, out);
        }
        out.push('\t');
        if let Some(b) = &pal.base {
            escape_field(b, out);
        }
        out.push('\t');
        for (i, (other, from, to, count)) in pal.copy.iter().enumerate() {
            if i > 0 {
                out.push(';');
            }
            escape_field(other, out);
            let _ = write!(out, ":{from},{to},{count}");
        }
        out.push('\t');
        encode_options(&pal.options, out);
        out.push('\n');
    }
}

fn detect_contiguous_frames(frames: &[String]) -> Option<(&str, u32, u32)> {
    if frames.len() < 2 {
        return None;
    }
    let (prefix, first_str) = frames[0].rsplit_once('/')?;
    let start: u32 = first_str.parse().ok()?;
    for (i, f) in frames.iter().enumerate().skip(1) {
        let (p, n_str) = f.rsplit_once('/')?;
        if p != prefix {
            return None;
        }
        let n: u32 = n_str.parse().ok()?;
        if n != start.checked_add(i as u32)? {
            return None;
        }
    }
    Some((prefix, start, frames.len() as u32))
}

fn parse_u32_pair(s: &str) -> Result<[u32; 2], String> {
    let (a, b) = s.split_once(',').ok_or("expected pair")?;
    Ok([a.parse().map_err(|_| "bad u32")?, b.parse().map_err(|_| "bad u32")?])
}

fn parse_i32_pair(s: &str) -> Result<[i32; 2], String> {
    let (a, b) = s.split_once(',').ok_or("expected pair")?;
    Ok([a.parse().map_err(|_| "bad i32")?, b.parse().map_err(|_| "bad i32")?])
}

/// Parses a `#!rd-fast-v1\n` encoded [`Addition`].
pub(crate) fn parse_fast(text: &str) -> Result<Addition, DescError> {
    let body = text
        .strip_prefix(FAST_ADDITION_MAGIC)
        .ok_or_else(|| DescError::Sheet { sheet: "fast".into(), message: "missing header".into() })?;
    let mut a = Addition::default();
    let mut opt_dict: Vec<toml::Table> = Vec::new();
    for (line_no, line) in body.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        parse_addition_record(line_no, &parts, &mut opt_dict, &mut a)?;
    }
    Ok(a)
}

/// Parses a `#!rd-fast-v2\n` encoded [`Description`].
pub(crate) fn parse_fast_description(text: &str) -> Result<Description, DescError> {
    let body = text
        .strip_prefix(FAST_DESCRIPTION_MAGIC)
        .ok_or_else(|| DescError::Sheet { sheet: "fast".into(), message: "missing v2 header".into() })?;
    let mut grid: Option<GridDesc> = None;
    let mut largest: u32 = 0;
    let mut loader = toml::Table::new();
    let mut blank_loader = toml::Table::new();
    let mut layers: Vec<LayerDesc> = Vec::new();
    let mut a = Addition::default();
    let mut opt_dict: Vec<toml::Table> = Vec::new();
    let err = |line_no: usize, msg: String| DescError::Sheet {
        sheet: format!("fast:{line_no}"),
        message: msg,
    };
    for (line_no, line) in body.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        match parts[0] {
            "G" => {
                if parts.len() != 5 {
                    return Err(err(line_no, "bad G record".into()));
                }
                let layout = match parts[1] {
                    "0" => LayoutDesc::Orthogonal,
                    "1" => LayoutDesc::Staggered,
                    other => return Err(err(line_no, format!("bad layout {other:?}"))),
                };
                let step = parse_u32_pair(parts[2]).map_err(|m| err(line_no, m))?;
                let color_bits = if parts[3].is_empty() {
                    None
                } else {
                    Some(parts[3].parse().map_err(|_| err(line_no, "bad color_bits".into()))?)
                };
                largest = parts[4].parse().map_err(|_| err(line_no, "bad largest".into()))?;
                grid = Some(GridDesc { layout, step, color_bits });
            }
            "LD" => {
                if parts.len() != 2 {
                    return Err(err(line_no, "bad LD record".into()));
                }
                loader = decode_options(parts[1]).map_err(|m| err(line_no, m))?;
            }
            "BL" => {
                if parts.len() != 2 {
                    return Err(err(line_no, "bad BL record".into()));
                }
                blank_loader = decode_options(parts[1]).map_err(|m| err(line_no, m))?;
            }
            "L" => {
                if parts.len() < 10 {
                    return Err(err(line_no, "bad L record".into()));
                }
                let name = unescape_field(parts[1]).map_err(|m| err(line_no, m))?;
                let offset = parse_i32_pair(parts[2]).map_err(|m| err(line_no, m))?;
                let ticks_per_frame: u32 = parts[3].parse().map_err(|_| err(line_no, "bad ticks_per_frame".into()))?;
                let viewer_ms_per_frame: u32 = parts[4].parse().map_err(|_| err(line_no, "bad viewer_ms_per_frame".into()))?;
                let flags: u32 = parts[5].parse().map_err(|_| err(line_no, "bad layer flags".into()))?;
                let pass: u32 = parts[6].parse().map_err(|_| err(line_no, "bad pass".into()))?;
                let cull_offset = parse_i32_pair(parts[7]).map_err(|m| err(line_no, m))?;
                let blend_raw: u32 = parts[8].parse().map_err(|_| err(line_no, "bad layer blend".into()))?;
                let blend = if blend_raw == 0 { BlendDesc::Alpha } else { BlendDesc::Scale(blend_raw) };
                let category: u32 = parts[9].parse().map_err(|_| err(line_no, "bad category".into()))?;
                let mut sets = Vec::with_capacity(parts.len() - 10);
                for &s in &parts[10..] {
                    sets.push(unescape_field(s).map_err(|m| err(line_no, m))?);
                }
                layers.push(LayerDesc {
                    name,
                    sets,
                    offset,
                    ticks_per_frame,
                    viewer_ms_per_frame,
                    per_cell_phase: flags & 1 != 0,
                    per_cell_offset: flags & 2 != 0,
                    descending: flags & 4 != 0,
                    hidden: flags & 8 != 0,
                    pass,
                    cull_offset,
                    blend,
                    palettes: flags & 16 != 0,
                    category,
                });
            }
            _ => parse_addition_record(line_no, &parts, &mut opt_dict, &mut a)?,
        }
    }
    let grid = grid.ok_or_else(|| DescError::Sheet { sheet: "fast".into(), message: "missing G record".into() })?;
    Ok(Description {
        grid,
        loader,
        blank_loader,
        images: a.images,
        sheets: a.sheets,
        font_sheets: a.font_sheets,
        sets: a.sets,
        layers,
        fonts: a.fonts,
        largest,
        palettes: a.palettes,
    })
}

fn parse_addition_record(
    line_no: usize,
    parts: &[&str],
    opt_dict: &mut Vec<toml::Table>,
    a: &mut Addition,
) -> Result<(), DescError> {
    let err = |line_no: usize, msg: String| DescError::Sheet {
        sheet: format!("fast:{line_no}"),
        message: msg,
    };
    match parts[0] {
            "O" => {
                if parts.len() != 3 {
                    return Err(err(line_no, "bad O record".into()));
                }
                let id: usize = parts[1].parse().map_err(|_| err(line_no, "bad O id".into()))?;
                let tbl = decode_options(parts[2]).map_err(|m| err(line_no, m))?;
                if id != opt_dict.len() {
                    return Err(err(line_no, "non-sequential O id".into()));
                }
                opt_dict.push(tbl);
            }
            "I" => {
                if parts.len() != 4 {
                    return Err(err(line_no, "bad I record".into()));
                }
                let name = unescape_field(parts[1]).map_err(|m| err(line_no, m))?;
                let source = unescape_field(parts[2]).map_err(|m| err(line_no, m))?;
                let options = if let Some(id_str) = parts[3].strip_prefix('@') {
                    let id: usize = id_str.parse().map_err(|_| err(line_no, "bad option ref".into()))?;
                    opt_dict
                        .get(id)
                        .ok_or_else(|| err(line_no, "unknown option ref".into()))?
                        .clone()
                } else {
                    decode_options(parts[3]).map_err(|m| err(line_no, m))?
                };
                a.images.insert(name, ImageDesc { source, options });
            }
            "FS" => {
                if parts.len() != 7 {
                    return Err(err(line_no, "bad FS record".into()));
                }
                let name = unescape_field(parts[1]).map_err(|m| err(line_no, m))?;
                let image = unescape_field(parts[2]).map_err(|m| err(line_no, m))?;
                let group = if parts[3].is_empty() {
                    None
                } else {
                    Some(unescape_field(parts[3]).map_err(|m| err(line_no, m))?)
                };
                let scaling = parse_scaling(parts[4]).map_err(|m| err(line_no, m))?;
                let sampling = parse_sampling(parts[5]).map_err(|m| err(line_no, m))?;
                let mut glyphs = Vec::new();
                if !parts[6].is_empty() {
                    for g in parts[6].split(';') {
                        let mut it = g.split(',');
                        let mut next = || -> Result<i32, DescError> {
                            it.next()
                                .ok_or_else(|| err(line_no, "short glyph".into()))?
                                .parse()
                                .map_err(|_| err(line_no, "bad glyph int".into()))
                        };
                        glyphs.push([next()?, next()?, next()?, next()?, next()?, next()?, next()?]);
                    }
                }
                a.font_sheets.insert(name, FontSheetDesc { image, group, scaling, sampling, glyphs });
            }
            "SH" | "SX" => {
                let extended = parts[0] == "SX";
                let ok_len = if extended { parts.len() == 26 || parts.len() == 27 } else { parts.len() == 21 };
                if !ok_len {
                    return Err(err(line_no, format!("bad {} record ({} cols)", parts[0], parts.len())));
                }
                let name = unescape_field(parts[1]).map_err(|m| err(line_no, m))?;
                let image = unescape_field(parts[2]).map_err(|m| err(line_no, m))?;
                let sprite = if parts[3].is_empty() {
                    None
                } else {
                    Some(unescape_field(parts[3]).map_err(|m| err(line_no, m))?)
                };
                let frame: usize = parts[4].parse().map_err(|_| err(line_no, "bad frame".into()))?;
                let cell = parse_u32_pair(parts[5]).map_err(|m| err(line_no, m))?;
                let grid = if parts[6].is_empty() {
                    None
                } else {
                    Some(parse_u32_pair(parts[6]).map_err(|m| err(line_no, m))?)
                };
                let origin = parse_u32_pair(parts[7]).map_err(|m| err(line_no, m))?;
                let spacing = parse_u32_pair(parts[8]).map_err(|m| err(line_no, m))?;
                let anchor = parse_i32_pair(parts[9]).map_err(|m| err(line_no, m))?;
                let group = if parts[10].is_empty() {
                    None
                } else {
                    Some(unescape_field(parts[10]).map_err(|m| err(line_no, m))?)
                };
                let first_index: u32 = parts[11].parse().map_err(|_| err(line_no, "bad first_index".into()))?;
                let index_stride: u32 = parts[12].parse().map_err(|_| err(line_no, "bad index_stride".into()))?;
                let sample_from = parse_sample_from(parts[13]).map_err(|m| err(line_no, m))?;
                let scaling = parse_scaling(parts[14]).map_err(|m| err(line_no, m))?;
                let sampling = parse_sampling(parts[15]).map_err(|m| err(line_no, m))?;
                let all_frames = parts[16] == "1";
                let alpha_keep = decode_rects(parts[17]).map_err(|m| err(line_no, m))?;
                let alpha_clear = decode_rects(parts[18]).map_err(|m| err(line_no, m))?;
                let resize = if parts[19].is_empty() {
                    None
                } else {
                    Some(parse_u32_pair(parts[19]).map_err(|m| err(line_no, m))?)
                };
                let (resize_step, resize_offset) = if parts[20].is_empty() {
                    (None, [0, 0])
                } else {
                    let mut it = parts[20].split(',');
                    let mut next = || -> Result<u32, DescError> {
                        it.next()
                            .ok_or_else(|| err(line_no, "short resize_step".into()))?
                            .parse()
                            .map_err(|_| err(line_no, "bad resize_step int".into()))
                    };
                    (Some([next()?, next()?]), [next()?, next()?])
                };
                let (scaled_origin, anchor_marks, outline, only, variants, palette_image) = if extended {
                    let scaled_origin = if parts[21].is_empty() {
                        None
                    } else {
                        Some(parse_u32_pair(parts[21]).map_err(|m| err(line_no, m))?)
                    };
                    let anchor_marks = if parts[22].is_empty() {
                        None
                    } else {
                        let mut it = parts[22].split(',');
                        let mut next = || -> Result<u8, DescError> {
                            it.next()
                                .ok_or_else(|| err(line_no, "short anchor_marks".into()))?
                                .parse()
                                .map_err(|_| err(line_no, "bad anchor_marks".into()))
                        };
                        Some([next()?, next()?, next()?])
                    };
                    let outline = if parts[23].is_empty() {
                        None
                    } else {
                        let mut it = parts[23].split(',');
                        let w: u32 = it.next().ok_or_else(|| err(line_no, "short outline".into()))?.parse().map_err(|_| err(line_no, "bad outline".into()))?;
                        let r: u8 = it.next().ok_or_else(|| err(line_no, "short outline".into()))?.parse().map_err(|_| err(line_no, "bad outline".into()))?;
                        let g: u8 = it.next().ok_or_else(|| err(line_no, "short outline".into()))?.parse().map_err(|_| err(line_no, "bad outline".into()))?;
                        let b: u8 = it.next().ok_or_else(|| err(line_no, "short outline".into()))?.parse().map_err(|_| err(line_no, "bad outline".into()))?;
                        let al: u8 = it.next().ok_or_else(|| err(line_no, "short outline".into()))?.parse().map_err(|_| err(line_no, "bad outline".into()))?;
                        let smooth = it.next().ok_or_else(|| err(line_no, "short outline".into()))? == "1";
                        Some(crate::OutlineDesc { width: w, color: [r, g, b, al], smooth })
                    };
                    let only = if parts[24].is_empty() {
                        None
                    } else {
                        Some(
                            parts[24]
                                .split(',')
                                .map(|s| s.parse::<u32>().map_err(|_| err(line_no, "bad only".into())))
                                .collect::<Result<Vec<_>, _>>()?,
                        )
                    };
                    let variants = if parts[25].is_empty() {
                        None
                    } else {
                        Some(
                            parts[25]
                                .split(',')
                                .map(|s| s.parse::<i64>().map_err(|_| err(line_no, "bad variants".into())))
                                .collect::<Result<Vec<_>, _>>()?,
                        )
                    };
                    let palette_image = match parts.get(26).copied() {
                        Some(s) if !s.is_empty() => Some(unescape_field(s).map_err(|m| err(line_no, m))?),
                        _ => None,
                    };
                    (scaled_origin, anchor_marks, outline, only, variants, palette_image)
                } else {
                    (None, None, None, None, None, None)
                };
                a.sheets.insert(
                    name,
                    SheetDesc {
                        image,
                        sprite,
                        palette_image,
                        frame,
                        cell,
                        grid,
                        origin,
                        scaled_origin,
                        spacing,
                        anchor,
                        anchor_marks,
                        only,
                        group,
                        first_index,
                        index_stride,
                        sample_from,
                        scaling,
                        sampling,
                        alpha_keep,
                        alpha_clear,
                        outline,
                        resize,
                        resize_step,
                        resize_offset,
                        variants,
                        all_frames,
                    },
                );
            }
            "SR" => {
                if parts.len() != 6 {
                    return Err(err(line_no, "bad SR record".into()));
                }
                let name = unescape_field(parts[1]).map_err(|m| err(line_no, m))?;
                let blend_raw: u32 = parts[2].parse().map_err(|_| err(line_no, "bad blend".into()))?;
                let blend = if blend_raw == 0 { BlendDesc::Alpha } else { BlendDesc::Scale(blend_raw) };
                let prefix = unescape_field(parts[3]).map_err(|m| err(line_no, m))?;
                let start: u32 = parts[4].parse().map_err(|_| err(line_no, "bad start".into()))?;
                let count: u32 = parts[5].parse().map_err(|_| err(line_no, "bad count".into()))?;
                let mut frames = Vec::with_capacity(count as usize);
                for i in 0..count {
                    frames.push(format!("{prefix}/{}", start + i));
                }
                a.sets.insert(name, SetDesc { frames, blend });
            }
            "S" => {
                if parts.len() < 3 {
                    return Err(err(line_no, "bad S record".into()));
                }
                let name = unescape_field(parts[1]).map_err(|m| err(line_no, m))?;
                let blend_raw: u32 = parts[2].parse().map_err(|_| err(line_no, "bad blend".into()))?;
                let blend = if blend_raw == 0 { BlendDesc::Alpha } else { BlendDesc::Scale(blend_raw) };
                let mut frames = Vec::with_capacity(parts.len() - 3);
                for &f in &parts[3..] {
                    frames.push(unescape_field(f).map_err(|m| err(line_no, m))?);
                }
                a.sets.insert(name, SetDesc { frames, blend });
            }
            "F" => {
                if parts.len() != 4 {
                    return Err(err(line_no, "bad F record".into()));
                }
                let name = unescape_field(parts[1]).map_err(|m| err(line_no, m))?;
                let source = unescape_field(parts[2]).map_err(|m| err(line_no, m))?;
                let index: u32 = parts[3].parse().map_err(|_| err(line_no, "bad font index".into()))?;
                a.fonts.insert(name, FontDesc { source, index });
            }
            "P" => {
                if parts.len() != 6 {
                    return Err(err(line_no, "bad P record".into()));
                }
                let name = unescape_field(parts[1]).map_err(|m| err(line_no, m))?;
                let source = if parts[2].is_empty() {
                    None
                } else {
                    Some(unescape_field(parts[2]).map_err(|m| err(line_no, m))?)
                };
                let base = if parts[3].is_empty() {
                    None
                } else {
                    Some(unescape_field(parts[3]).map_err(|m| err(line_no, m))?)
                };
                let mut copy = Vec::new();
                if !parts[4].is_empty() {
                    for item in parts[4].split(';') {
                        let (other, nums) = item
                            .rsplit_once(':')
                            .ok_or_else(|| err(line_no, "bad palette copy".into()))?;
                        let mut it = nums.split(',');
                        let mut next = || -> Result<u32, DescError> {
                            it.next()
                                .ok_or_else(|| err(line_no, "short palette copy".into()))?
                                .parse()
                                .map_err(|_| err(line_no, "bad palette copy int".into()))
                        };
                        copy.push((unescape_field(other).map_err(|m| err(line_no, m))?, next()?, next()?, next()?));
                    }
                }
                let options = decode_options(parts[5]).map_err(|m| err(line_no, m))?;
                a.palettes.insert(name, PaletteDesc { source, base, copy, options });
            }
            other => return Err(err(line_no, format!("unknown record tag {other:?}"))),
        }
    Ok(())
}
