//! Screens composed at run time: regions of image files, solid fills and
//! glyph text at screen positions, each clipped to a rectangle — what a
//! mirror of another program's interface produces frame by frame. The
//! art they need is generated as a render description, so only regions
//! actually shown are loaded.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use render_desc::Compiled;
use scene::FreeSprite;

/// A region of an image file.
/// Palette entries taken from another image: `count` from `first` on (an
/// image drawn through another colour table).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PaletteFrom {
    /// The image, as the loader names it.
    pub image: String,
    pub first: u32,
    pub count: u32,
}

impl std::fmt::Display for PaletteFrom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{},{}", self.image, self.first, self.count)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Region {
    /// Image source as the loader names it.
    pub source: String,
    /// x, y, width, height.
    pub rect: [i32; 4],
    /// Whether the image's transparent colours are transparent (or the
    /// region is opaque).
    pub keyed: bool,
    /// An alpha mask image and the offset from a region pixel to its mask
    /// pixel, if blended through one.
    pub mask: Option<(String, (i32, i32))>,
    /// Palette entries taken from another image, if drawn through another
    /// colour table.
    pub palette: Option<PaletteFrom>,
}

/// How an [`Element::Indexed`] region's palette indices are drawn, where
/// the blit that drew it treats them other than an ordinary colour-keyed
/// one does. With `shade` empty, the indices in `transparent` are not
/// drawn and the others in their (palette's) colours. Otherwise the region
/// darkens what is below it instead of covering it: index `i` to `k`/16 of
/// each colour channel for each `(i, k)` in `shade` (a scale blend); the
/// other indices are not drawn.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Indices {
    /// Ordered replacements on the immutable indexed source, before
    /// palette selection, crop, resize, alpha and transparency rules.
    pub index_changes: Vec<IndexChange>,
    /// A selected frame of an animated indexed source.
    pub frame: Option<u32>,
    /// Native fixed-point resize, applied before any destination clip.
    pub resize: Option<IndexedResize>,
    /// Initial source position in 16.16 units, before resize increments.
    pub sample_offset: [u32; 2],
    /// Palette colours weighted by their original palette indices / 256.
    pub palette_alpha: Option<PaletteAlpha>,
    pub transparent: Vec<u8>,
    pub shade: Vec<(u8, u8)>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IndexChange {
    /// Source rectangle, left/top inclusive and right/bottom exclusive.
    pub rect: [i32; 4],
    pub from: u8,
    pub to: u8,
}

/// A palette-driven blend ramp. Entries matching `skip` are filler. The
/// remaining colours, in palette order, map to `first..first + count`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PaletteAlpha {
    pub source: String,
    pub first: u8,
    pub count: u8,
    pub skip: [u8; 3],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IndexedResize {
    pub size: (u32, u32),
    pub sample_step: [u32; 2],
}

impl Indices {
    pub fn size(&self, rect: [i32; 4]) -> (i32, i32) {
        self.resize.map_or((rect[2], rect[3]), |r| (r.size.0 as i32, r.size.1 as i32))
    }
    /// Loader options of an image drawn so.
    fn options(&self) -> String {
        let list = |v: &mut dyn Iterator<Item = u8>| v.map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
        if self.shade.is_empty() {
            let mut out = format!("transparent = [{}]", list(&mut self.transparent.iter().copied()));
            if let Some(p) = &self.palette_alpha {
                out.push_str(&format!("\npalette_alpha = {{ source = {}, first = {}, count = {}, skip = {:?} }}", toml_str(&p.source), p.first, p.count, p.skip));
            }
            if !self.index_changes.is_empty() {
                let changes=self.index_changes.iter().map(|c|format!("{{ rect = {:?}, from = {}, to = {} }}",c.rect,c.from,c.to)).collect::<Vec<_>>().join(", ");
                out.push_str(&format!("\nindex_changes = [{changes}]"));
            }
            return out;
        }
        let shaded = |i: u8| self.shade.iter().any(|&(s, _)| s == i);
        let rgba = self.shade.iter().map(|(i, k)| format!("{i} = [{k}, 0, 0, 255]")).collect::<Vec<_>>().join(", ");
        format!("transparent = [{}]\nrgba = {{ {rgba} }}", list(&mut (0..=255u8).filter(|&i| !shaded(i))))
    }

    fn options_table(&self) -> toml::Table {
        let mut table = toml::Table::new();
        if self.shade.is_empty() {
            table.insert(
                "transparent".into(),
                toml::Value::Array(self.transparent.iter().map(|&i| toml::Value::Integer(i64::from(i))).collect()),
            );
            if let Some(p) = &self.palette_alpha {
                let mut pa = toml::Table::new();
                pa.insert("source".into(), toml::Value::String(p.source.clone()));
                pa.insert("first".into(), toml::Value::Integer(i64::from(p.first)));
                pa.insert("count".into(), toml::Value::Integer(i64::from(p.count)));
                pa.insert(
                    "skip".into(),
                    toml::Value::Array(p.skip.iter().map(|&v| toml::Value::Integer(i64::from(v))).collect()),
                );
                table.insert("palette_alpha".into(), toml::Value::Table(pa));
            }
            if !self.index_changes.is_empty() {
                let changes = self
                    .index_changes
                    .iter()
                    .map(|c| {
                        let mut ct = toml::Table::new();
                        ct.insert(
                            "rect".into(),
                            toml::Value::Array(c.rect.iter().map(|&v| toml::Value::Integer(i64::from(v))).collect()),
                        );
                        ct.insert("from".into(), toml::Value::Integer(i64::from(c.from)));
                        ct.insert("to".into(), toml::Value::Integer(i64::from(c.to)));
                        toml::Value::Table(ct)
                    })
                    .collect();
                table.insert("index_changes".into(), toml::Value::Array(changes));
            }
            return table;
        }
        let mut shaded = [false; 256];
        let mut rgba = toml::Table::new();
        for &(i, k) in &self.shade {
            shaded[i as usize] = true;
            rgba.insert(
                i.to_string(),
                toml::Value::Array(vec![
                    toml::Value::Integer(i64::from(k)),
                    toml::Value::Integer(0),
                    toml::Value::Integer(0),
                    toml::Value::Integer(255),
                ]),
            );
        }
        table.insert(
            "transparent".into(),
            toml::Value::Array((0..=255u8).filter(|&i| !shaded[i as usize]).map(|i| toml::Value::Integer(i64::from(i))).collect()),
        );
        table.insert("rgba".into(), toml::Value::Table(rgba));
        table
    }

    /// A short name of the rule, for sprite names.
    fn key(&self) -> String {
        let t: Vec<String> = self.transparent.iter().map(u8::to_string).collect();
        let s: Vec<String> = self.shade.iter().map(|(i, k)| format!("{i}:{k}")).collect();
        let mut key = format!("!{}*{}", t.join(","), s.join(","));
        if let Some(frame) = self.frame { key.push_str(&format!("!frame{frame}")); }
        if let Some(p) = &self.palette_alpha { key.push_str(&format!("!alpha{}:{},{},{:?}", p.source, p.first, p.count, p.skip)); }
        if let Some(r) = self.resize { key.push_str(&format!("!resize{}x{}:{},{}", r.size.0, r.size.1, r.sample_step[0], r.sample_step[1])); }
        if !self.index_changes.is_empty() {key.push_str(&format!("!changes{:?}",self.index_changes));}
        if self.sample_offset != [0; 2] { key.push_str(&format!("!offset{},{}", self.sample_offset[0], self.sample_offset[1])); }
        key
    }
}

/// One element of a screen, in drawing order.
#[derive(Clone, Debug, PartialEq)]
pub enum Element {
    Image { region: Region, at: (i32, i32), clip: [i32; 4] },
    /// The same atlas region with a uniform opacity, applied at draw time.
    OpacityImage { region: Region, at: (i32, i32), clip: [i32; 4], opacity: u8 },
    /// A file region resized once in the atlas to `size`. Opacity is
    /// applied at draw time; the clip never changes the resize samples.
    /// `sample_step` gives the native 16.16 source increments.
    ResizedImage { region: Region, at: (i32, i32), size: (i32, i32), sample_step: [u32; 2], clip: [i32; 4], opacity: u8 },
    /// `rect`: x, y, width, height.
    /// `alpha` 255: opaque.
    Fill { rect: [i32; 4], rgb: [u8; 3], alpha: u8, clip: [i32; 4] },
    /// Region `rect` (x, y, w, h) of a picture made at run time (`name`,
    /// `size`), whose pixels come with the scene (see [`patch`]).
    Dynamic { name: String, size: (u32, u32), rect: [i32; 4], at: (i32, i32), clip: [i32; 4] },
    /// A sprite of the description by name, its top-left at `at` (art the
    /// description has anyway, e.g. animation frames). `scale_den`: 0 for
    /// an ordinary sprite, else a scale blend ([`FreeSprite::scale_den`]);
    /// `palette`: the named palette its indexed art's remapped indices are
    /// drawn with (empty: none).
    Sprite { name: String, at: (i32, i32), clip: [i32; 4], scale_den: u32, palette: String },
    /// An existing smoke-only sprite with raw palette-index /256 alpha.
    PaletteAlphaSprite { name: String, at: (i32, i32), clip: [i32; 4] },
    /// A file region whose palette indices are drawn as `indices` says
    /// (e.g. a shadow darkening what is below it). The region's `keyed`
    /// and `mask` play no part.
    Indexed { region: Region, indices: Indices, at: (i32, i32), clip: [i32; 4] },
}


impl Element {
    /// Whether the current compiled art can draw this visible element.
    /// Empty or fully clipped elements need no art. A requested palette
    /// must exist rather than silently falling back to the sprite's own.
    pub fn ready(&self, compiled: &Compiled) -> bool {
        self.ready_with_backgrounds(compiled, |_| Vec::new())
    }

    /// Readiness with the same source-region policy used by description
    /// and draw generation. A partial split must be complete as a pair.
    pub fn ready_with_backgrounds(&self, compiled: &Compiled, policy: impl Fn(&Region) -> Vec<[i32; 4]>) -> bool {
        if self.is_empty() { return true; }
        let (name, clip, bounds) = match self {
            Element::Image { region, at, clip } | Element::OpacityImage { region, at, clip, .. } =>
                (region_sprite(region), clip, Some((at.0, at.1, region.rect[2], region.rect[3]))),
            Element::ResizedImage { region, at, size, sample_step, clip, .. } =>
                (resized_region_sprite(region, (size.0 as u32, size.1 as u32), *sample_step), clip, Some((at.0, at.1, size.0, size.1))),
            Element::Fill { .. } => return true,
            Element::Dynamic { name, size, rect, at, clip } => {
                if size.0 == 0 || size.1 == 0 { return true; }
                (dynamic_sprite(name, *size), clip, Some((at.0, at.1, rect[2], rect[3])))
            }
            Element::PaletteAlphaSprite { name, clip, .. } => (name.clone(), clip, None),
            Element::Sprite { name, clip, palette, .. } => {
                if clip[0] >= clip[2] || clip[1] >= clip[3] { return true; }
                if !palette.is_empty() && compiled.palette(palette).is_none() { return false; }
                (name.clone(), clip, None)
            }
            Element::Indexed { region, indices, at, clip } => {
                let (w, h) = indices.size(region.rect);
                (indexed_sprite(region, indices), clip, Some((at.0, at.1, w, h)))
            },
        };
        if clip[0] >= clip[2] || clip[1] >= clip[3] { return true; }
        if let Some((x, y, w, h)) = bounds {
            if i64::from(x) >= i64::from(clip[2]) || i64::from(y) >= i64::from(clip[3])
                || i64::from(x) + i64::from(w) <= i64::from(clip[0]) || i64::from(y) + i64::from(h) <= i64::from(clip[1]) { return true; }
        }
        compiled.set_available(&name) && match self {
            Element::Image { region, .. } | Element::OpacityImage { region, .. } if matches!(background(region, policy(region)), Background::Partial(_)) => compiled.set_available(&background_sprite(region)),
            _ => true,
        }
    }

    /// Whether it covers no pixels (nothing to draw or describe).
    pub fn is_empty(&self) -> bool {
        match self {
            Element::Image { region, .. } => region.rect[2] <= 0 || region.rect[3] <= 0,
            Element::OpacityImage { region, opacity, .. } => *opacity == 0 || region.rect[2] <= 0 || region.rect[3] <= 0,
            Element::ResizedImage { region, size, opacity, .. } => *opacity == 0 || region.rect[2] <= 0 || region.rect[3] <= 0 || size.0 <= 0 || size.1 <= 0,
            Element::Fill { rect, .. } | Element::Dynamic { rect, .. } => rect[2] <= 0 || rect[3] <= 0,
            Element::Sprite { .. } | Element::PaletteAlphaSprite { .. } => false,
            Element::Indexed { region, indices, .. } => region.rect[2] <= 0 || region.rect[3] <= 0 || indices.size(region.rect).0 <= 0 || indices.size(region.rect).1 <= 0,
        }
    }
}
/// The art a set of screens needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenArt {
    pub regions: BTreeSet<Region>,
    /// Source regions, destination sizes and 16.16 sample increments.
    pub resized_regions: BTreeSet<(Region, (u32, u32), [u32; 2])>,
    /// Fill colours (RGBA) and sizes.
    pub fills: BTreeSet<([u8; 4], (u32, u32))>,
    /// Run-time pictures: name and size.
    pub dynamic: BTreeSet<(String, (u32, u32))>,
    /// Regions drawn by their palette indices' own rules (see
    /// [`Element::Indexed`]); the regions' `keyed` true and `mask` none.
    pub indexed: BTreeSet<(Region, Indices)>,
}

/// The sprite name of a region.
fn region_sprite(r: &Region) -> String {
    let [x, y, w, h] = r.rect;
    let mask = r.mask.as_ref().map(|(m, (dx, dy))| format!("%{m}+{dx},{dy}")).unwrap_or_default();
    let palette = r.palette.as_ref().map(|p| format!("~{p}")).unwrap_or_default();
    format!("Screen@{}#{x},{y},{w},{h}{}{mask}{palette}/0", r.source, if r.keyed { "k" } else { "" })
}

/// The sprite name of an [`Element::Indexed`] region.
fn indexed_sprite(r: &Region, indices: &Indices) -> String {
    let [x, y, w, h] = r.rect;
    let palette = r.palette.as_ref().map(|p| format!("~{p}")).unwrap_or_default();
    format!("ScreenIndexed@{}#{x},{y},{w},{h}{}{palette}/0", r.source, indices.key())
}

/// The region an [`Element::Indexed`] is described by (its `keyed` and
/// `mask` play no part).
fn indexed_region(r: &Region) -> Region {
    Region { keyed: true, mask: None, ..r.clone() }
}

fn resized_region_sprite(r: &Region, (w, h): (u32, u32), [sx, sy]: [u32; 2]) -> String {
    format!("{}>{w}x{h}@{sx},{sy}/0", region_sprite(r).trim_end_matches("/0"))
}

/// The coverage of an explicit background policy in one image crop.
/// Partial coverage is split by complementary alpha masks on the original
/// pixel grid. Geometry and input bounds stay unchanged at every scale.
#[derive(Debug, PartialEq, Eq)]
enum Background {
    None,
    Whole,
    Partial(Vec<[u32; 4]>),
}

fn background(region: &Region, rectangles: Vec<[i32; 4]>) -> Background {
    let [x, y, w, h] = region.rect;
    if w <= 0 || h <= 0 { return Background::None; }
    let mut kept = Vec::new();
    for [tx, ty, tw, th] in rectangles {
        if tw <= 0 || th <= 0 { continue; }
        let (l, t) = (i64::from(x).max(i64::from(tx)), i64::from(y).max(i64::from(ty)));
        let (r, b) = ((i64::from(x) + i64::from(w)).min(i64::from(tx) + i64::from(tw)), (i64::from(y) + i64::from(h)).min(i64::from(ty) + i64::from(th)));
        if l >= r || t >= b { continue; }
        let rect = [(l - i64::from(x)) as u32, (t - i64::from(y)) as u32, (r - l) as u32, (b - t) as u32];
        if rect == [0, 0, w as u32, h as u32] { return Background::Whole; }
        if !kept.contains(&rect) { kept.push(rect); }
    }
    if kept.is_empty() { Background::None } else { Background::Partial(kept) }
}

fn background_sprite(region: &Region) -> String {
    format!("{}#background/0", region_sprite(region).trim_end_matches("/0"))
}




fn dynamic_sprite(name: &str, (w, h): (u32, u32)) -> String {
    format!("ScreenDynamic@{name}#{w}x{h}/0")
}

fn toml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn whole_base_sprite(source: &str, bbox: [u32; 4], keyed: bool, palette: Option<&PaletteFrom>) -> String {
    let [x, y, w, h] = bbox;
    let pal = palette.map(|p| format!("~{p}")).unwrap_or_default();
    format!("ScreenWhole@{source}#{x},{y},{w},{h}{}{pal}/0", if keyed { "k" } else { "" })
}

struct WholeGroupPlan {
    /// Synthetic base sheet `(sheet_name, image_name, group_name, bbox)` if no
    /// existing region covers the union bounding box.
    synthetic: Option<(String, String, String, [u32; 4])>,
    /// Base sprite name (`".../0"`) referenced by alias sheets.
    base_sprite: String,
    /// Image name used by the base sheet.
    base_image: String,
    /// Origin `[min_x, min_y]` of the base sheet in source coordinates.
    base_origin: [u32; 2],
    /// Index in `self.regions` that serves as the base sheet (not aliased),
    /// if an existing region covers the full union bbox.
    covering_region: Option<usize>,
}

struct WholeAliasPlan {
    /// Synthetic base sheets to emit (in deterministic order).
    synthetics: Vec<(String, String, String, [u32; 4])>,
    /// Per region index in `self.regions`, `Some((base_sprite, rel_origin, palette_image))`
    /// when the region aliases a whole/covering base sprite.
    region_alias: Vec<Option<(String, [u32; 2], Option<String>)>>,
}

impl ScreenArt {
    /// Plans whole-image sub-rect aliasing across `self.regions` so multi-crop
    /// and keyed/opaque views of the same source image share one atlas placement
    /// instead of duplicating pixels.
    fn plan_whole_aliases(
        &self,
        image_index: &std::collections::HashMap<
            (&str, bool, Option<&(String, (i32, i32))>, Option<&PaletteFrom>),
            usize,
        >,
        policy: &impl Fn(&Region) -> Vec<[i32; 4]>,
    ) -> WholeAliasPlan {
        const MAX_WHOLE_SIDE: u32 = 2048;
        let regions: Vec<&Region> = self.regions.iter().collect();
        let mut by_source: std::collections::BTreeMap<&str, Vec<usize>> = std::collections::BTreeMap::new();
        for (idx, r) in regions.iter().enumerate() {
            if r.mask.is_some()
                || r.rect[0] < 0
                || r.rect[1] < 0
                || r.rect[2] <= 0
                || r.rect[3] <= 0
                || matches!(background(r, policy(r)), Background::Partial(_))
            {
                continue;
            }
            by_source.entry(r.source.as_str()).or_default().push(idx);
        }

        let mut synthetics = Vec::new();
        let mut region_alias: Vec<Option<(String, [u32; 2], Option<String>)>> = vec![None; regions.len()];
        let image_name_of = |r: &Region| -> String {
            format!(
                "screen_{}{}",
                image_index[&(r.source.as_str(), r.keyed, r.mask.as_ref(), r.palette.as_ref())],
                if r.keyed { "k" } else { "o" }
            )
        };

        for (source, group) in by_source {
            if group.len() < 2 {
                continue;
            }
            let mut min_x = u32::MAX;
            let mut min_y = u32::MAX;
            let mut max_x = 0u32;
            let mut max_y = 0u32;
            let mut sum_area = 0u64;
            for &idx in &group {
                let [x, y, w, h] = regions[idx].rect;
                let (x, y, w, h) = (x as u32, y as u32, w as u32, h as u32);
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x.saturating_add(w));
                max_y = max_y.max(y.saturating_add(h));
                sum_area = sum_area.saturating_add(u64::from(w) * u64::from(h));
            }
            let bw = max_x.saturating_sub(min_x);
            let bh = max_y.saturating_sub(min_y);
            if bw == 0 || bh == 0 || bw > MAX_WHOLE_SIDE || bh > MAX_WHOLE_SIDE {
                continue;
            }
            let bbox_area = u64::from(bw) * u64::from(bh);
            // Alias only when regions overlap or densely cover their union bbox
            // (avoids merging tiny, distant crops across a huge empty expanse).
            if sum_area <= bbox_area && sum_area.saturating_mul(10) < bbox_area.saturating_mul(6) {
                continue;
            }

            // Prefer an existing region that already covers the union bbox so we
            // don't emit an extra synthetic sheet when the whole picture is drawn.
            let covering = group
                .iter()
                .copied()
                .find(|&idx| {
                    let [x, y, w, h] = regions[idx].rect;
                    x as u32 == min_x && y as u32 == min_y && w as u32 == bw && h as u32 == bh
                });

            let plan = if let Some(cov_idx) = covering {
                let cov = regions[cov_idx];
                WholeGroupPlan {
                    synthetic: None,
                    base_sprite: region_sprite(cov),
                    base_image: image_name_of(cov),
                    base_origin: [min_x, min_y],
                    covering_region: Some(cov_idx),
                }
            } else {
                let rep = regions[group[0]];
                let whole_idx = synthetics.len();
                let base_sprite = whole_base_sprite(source, [min_x, min_y, bw, bh], rep.keyed, rep.palette.as_ref());
                let base_group = base_sprite.trim_end_matches("/0").to_owned();
                let base_image = image_name_of(rep);
                WholeGroupPlan {
                    synthetic: Some((
                        format!("screen_whole_{whole_idx}"),
                        base_image.clone(),
                        base_group,
                        [min_x, min_y, bw, bh],
                    )),
                    base_sprite,
                    base_image,
                    base_origin: [min_x, min_y],
                    covering_region: None,
                }
            };

            if let Some(synth) = plan.synthetic {
                synthetics.push(synth);
            }
            for &idx in &group {
                if plan.covering_region == Some(idx) {
                    continue;
                }
                let r = regions[idx];
                let r_img = image_name_of(r);
                let pal_img = (r_img != plan.base_image).then_some(r_img);
                let rel = [r.rect[0] as u32 - plan.base_origin[0], r.rect[1] as u32 - plan.base_origin[1]];
                region_alias[idx] = Some((plan.base_sprite.clone(), rel, pal_img));
            }
        }

        WholeAliasPlan { synthetics, region_alias }
    }

    /// Adds what `elements` need; whether anything was new.
    pub fn add(&mut self, elements: &[Element]) -> bool {
        let mut new = false;
        for e in elements.iter().filter(|e| !e.is_empty()) {
            new |= match e {
                Element::Image { region, .. } | Element::OpacityImage { region, .. } => self.regions.insert(region.clone()),
                Element::ResizedImage { region, size, sample_step, .. } => self.resized_regions.insert((region.clone(), (size.0 as u32, size.1 as u32), *sample_step)),
                Element::Fill { .. } => false,
                Element::Dynamic { name, size, .. } => self.dynamic.insert((name.clone(), *size)),
                Element::Sprite { .. } | Element::PaletteAlphaSprite { .. } => false,
                Element::Indexed { region, indices, .. } => self.indexed.insert((indexed_region(region), indices.clone())),
            };
        }
        new
    }

    /// What this has that `other` does not.
    pub fn minus(&self, other: &ScreenArt) -> ScreenArt {
        ScreenArt {
            regions: self.regions.difference(&other.regions).cloned().collect(),
            resized_regions: self.resized_regions.difference(&other.resized_regions).cloned().collect(),
            fills: self.fills.difference(&other.fills).cloned().collect(),
            dynamic: self.dynamic.difference(&other.dynamic).cloned().collect(),
            indexed: self.indexed.difference(&other.indexed).cloned().collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.regions.is_empty() && self.resized_regions.is_empty() && self.fills.is_empty() && self.dynamic.is_empty() && self.indexed.is_empty()
    }

    /// One line per region, fill and run-time picture (tab-separated
    /// fields), for keeping a list of what screens showed (see
    /// [`ScreenArt::parse_lines`]).
    pub fn to_lines(&self) -> String {
        let mut out = String::new();
        for (r, resized) in self.regions.iter().map(|r| (r, None)).chain(self.resized_regions.iter().map(|(r, size, step)| (r, Some((size, step))))) {
            let [x, y, w, h] = r.rect;
            let (mask, (mx, my)) = r.mask.as_ref().map_or(("-", (0, 0)), |(m, d)| (m.as_str(), *d));
            let (palette, first, count) = r.palette.as_ref().map_or(("-", 0, 0), |p| (p.image.as_str(), p.first, p.count));
            let kind = if resized.is_some() { "resized_region" } else { "region" };
            let _ = write!(out, "{kind}\t{}\t{x},{y},{w},{h}\t{}\t{mask}\t{mx},{my}\t{palette}\t{first},{count}", r.source, if r.keyed { "k" } else { "o" });
            if let Some(((w, h), [sx, sy])) = resized { let _ = write!(out, "\t{w}x{h}\t{sx},{sy}"); }
            out.push('\n');
        }
        for (r, indices) in &self.indexed {
            let [x, y, w, h] = r.rect;
            let (palette, first, count) = r.palette.as_ref().map_or(("-", 0, 0), |p| (p.image.as_str(), p.first, p.count));
            let transparent = indices.transparent.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
            let shade = indices.shade.iter().map(|(i, k)| format!("{i}:{k}")).collect::<Vec<_>>().join(",");
            let _ = write!(out, "indexed\t{}\t{x},{y},{w},{h}\t{palette}\t{first},{count}\t{transparent}\t{shade}", r.source);
            if indices.resize.is_some() || indices.palette_alpha.is_some() || indices.frame.is_some() {
                let resize = indices.resize.map_or_else(|| "-".into(), |r| {
                    let mut s = format!("{},{},{},{}", r.size.0, r.size.1, r.sample_step[0], r.sample_step[1]);
                    if indices.sample_offset != [0; 2] { s += &format!(",{},{}", indices.sample_offset[0], indices.sample_offset[1]); }
                    s
                });
                let alpha = indices.palette_alpha.as_ref().map_or_else(|| "-".into(), |p| format!("{},{},{},{},{}", p.first, p.count, p.skip[0], p.skip[1], p.skip[2]));
                let source = indices.palette_alpha.as_ref().map_or("-", |p| p.source.as_str());
                let _ = write!(out, "\t{resize}\t{alpha}\t{source}");
                if let Some(frame) = indices.frame { let _ = write!(out, "\t{frame}"); }
            }
            out.push('\n');
        }
        for ([r, g, b, a], (w, h)) in &self.fills {
            let _ = writeln!(out, "fill\t{r},{g},{b},{a}\t{w}x{h}");
        }
        for (name, (w, h)) in &self.dynamic {
            let _ = writeln!(out, "dynamic\t{name}\t{w}x{h}");
        }
        out
    }

    /// The art of the lines of [`ScreenArt::to_lines`] among `text` (other
    /// lines are left out).
    pub fn parse_lines(text: &str) -> ScreenArt {
        fn nums<T: std::str::FromStr>(s: &str, sep: char) -> Option<Vec<T>> {
            s.split(sep).map(|v| v.trim().parse().ok()).collect()
        }
        let mut out = ScreenArt::default();
        for line in text.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            match f.as_slice() {
                ["region", source, rect, keyed, mask, offset, palette, range]
                | ["resized_region", source, rect, keyed, mask, offset, palette, range, _, _] => {
                    let (Some(rect), Some(offset), Some(range)) = (nums::<i32>(rect, ','), nums::<i32>(offset, ','), nums::<u32>(range, ',')) else { continue };
                    let (Ok(rect), [mx, my], [first, count]) = (<[i32; 4]>::try_from(rect), offset.as_slice(), range.as_slice()) else { continue };
                    let region = Region {
                        source: source.to_string(),
                        rect,
                        keyed: *keyed == "k",
                        mask: (*mask != "-").then(|| (mask.to_string(), (*mx, *my))),
                        palette: (*palette != "-").then(|| PaletteFrom { image: palette.to_string(), first: *first, count: *count }),
                    };
                    if let Some(size) = f.get(8) {
                        if let Some([w, h]) = nums::<u32>(size, 'x').as_deref().and_then(|v| <[u32; 2]>::try_from(v).ok()) {
                            if let Some([sx, sy]) = f.get(9).and_then(|v| nums::<u32>(v, ',')).as_deref().and_then(|v| <[u32; 2]>::try_from(v).ok()) {
                                if w > 0 && h > 0 { out.resized_regions.insert((region, (w, h), [sx, sy])); }
                            }
                        }
                    } else {
                        out.regions.insert(region);
                    }
                }
                ["indexed", source, rect, palette, range, transparent, shade, extra @ ..] => {
                    let (Some(rect), Some(range)) = (nums::<i32>(rect, ','), nums::<u32>(range, ',')) else { continue };
                    let (Ok(rect), [first, count]) = (<[i32; 4]>::try_from(rect), range.as_slice()) else { continue };
                    let transparent = if transparent.is_empty() { Some(Vec::new()) } else { nums::<u8>(transparent, ',') };
                    let shade = if shade.is_empty() { Some(Vec::new()) } else {
                        shade.split(',').map(|pair| {
                            let values = nums::<u8>(pair, ':')?;
                            let [index, level] = values.as_slice() else { return None };
                            (*level <= 16).then_some((*index, *level))
                        }).collect::<Option<Vec<_>>>()
                    };
                    let (Some(transparent), Some(shade)) = (transparent, shade) else { continue };
                    let region = Region {
                        source: source.to_string(), rect, keyed: true, mask: None,
                        palette: (*palette != "-").then(|| PaletteFrom { image: palette.to_string(), first: *first, count: *count }),
                    };
                    let mut indices = Indices { transparent, shade, ..Default::default() };
                    match extra {
                        [] => {},
                        [resize, alpha, source] | [resize, alpha, source, _] => {
                            if let [_, _, _, frame] = extra {
                                let Ok(frame) = frame.parse() else { continue };
                                indices.frame = Some(frame);
                            }
                            if *resize != "-" {
                                let Some(v) = nums::<u32>(resize, ',') else { continue };
                                let (w, h, sx, sy) = match v.as_slice() {
                                    [w, h, sx, sy] => (*w, *h, *sx, *sy),
                                    [w, h, sx, sy, ox, oy] => { indices.sample_offset = [*ox, *oy]; (*w, *h, *sx, *sy) },
                                    _ => continue,
                                };
                                if w == 0 || h == 0 || w > i32::MAX as u32 || h > i32::MAX as u32 { continue; }
                                indices.resize = Some(IndexedResize { size: (w, h), sample_step: [sx, sy] });
                            }
                            if *alpha != "-" {
                                let Some(v) = nums::<u8>(alpha, ',') else { continue };
                                let [first, count, r, g, b] = v.as_slice() else { continue };
                                if *count == 0 || u16::from(*first) + u16::from(*count) > 256 || *source == "-" { continue; }
                                indices.palette_alpha = Some(PaletteAlpha { source: source.to_string(), first: *first, count: *count, skip: [*r, *g, *b] });
                            }
                        },
                        _ => continue,
                    }
                    out.indexed.insert((region, indices));
                }
                ["fill", rgba, size] => {
                    let (Some(c), Some(wh)) = (nums::<u8>(rgba, ','), nums::<u32>(size, 'x')) else { continue };
                    if let (Ok(c), [w, h]) = (<[u8; 4]>::try_from(c), wh.as_slice()) {
                        out.fills.insert((c, (*w, *h)));
                    }
                }
                ["dynamic", name, size] => {
                    if let Some([w, h]) = nums::<u32>(size, 'x').as_deref().and_then(|v| <[u32; 2]>::try_from(v).ok()) {
                        out.dynamic.insert((name.to_string(), (w, h)));
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Whether everything `other` needs is here.
    pub fn covers(&self, other: &ScreenArt) -> bool {
        other.regions.is_subset(&self.regions) && other.resized_regions.is_subset(&self.resized_regions) && other.fills.is_subset(&self.fills) && other.dynamic.is_subset(&self.dynamic)
            && other.indexed.is_subset(&self.indexed)
    }

    /// Render description entries for this art. `keyed_options` /
    /// `opaque_options`: loader options (TOML lines) of keyed and opaque
    /// images, e.g. which palette entries are transparent; `mask_options`:
    /// those blending an image through a mask (file, offset).
    pub fn description(&self, keyed_options: &str, opaque_options: &str, mask_options: impl Fn(&str, (i32, i32)) -> String) -> String {
        self.description_with_backgrounds(keyed_options, opaque_options, mask_options, |_| Vec::new())
    }

    /// As [`Self::description`], with an explicit caller-owned policy of
    /// pure source background rectangles. Mixed pictures retain one pixel
    /// grid and split into complementary nearest/background alpha masks.
    pub fn description_with_backgrounds(&self, keyed_options: &str, opaque_options: &str, mask_options: impl Fn(&str, (i32, i32)) -> String, policy: impl Fn(&Region) -> Vec<[i32; 4]>) -> String {
        let mut out = String::from("\n# Screen art (generated).\n");
        type Key<'a> = (&'a str, bool, Option<&'a (String, (i32, i32))>, Option<&'a PaletteFrom>);
        let images: BTreeSet<Key> = self.regions.iter().chain(self.resized_regions.iter().map(|(r, _, _)| r)).map(|r| (r.source.as_str(), r.keyed, r.mask.as_ref(), r.palette.as_ref())).collect();
        let index: std::collections::HashMap<Key, usize> = images.iter().enumerate().map(|(i, k)| (*k, i)).collect();
        let alias_plan = self.plan_whole_aliases(&index, &policy);
        for (sheet_name, image, group, [x, y, w, h]) in &alias_plan.synthetics {
            let _ = writeln!(
                out,
                "[sheets.{sheet_name}]\nimage = \"{image}\"\norigin = [{x}, {y}]\ncell = [{w}, {h}]\ngrid = [1, 1]\ngroup = {}\nscaling = \"keep\"\n",
                toml_str(group)
            );
        }
        for (n, r) in self.regions.iter().enumerate() {
            let [x, y, w, h] = r.rect;
            if let Some((base_sprite, [rx, ry], pal_img)) = &alias_plan.region_alias[n] {
                let _ = write!(
                    out,
                    "[sheets.screen_region_{n}]\nsprite = {}\n",
                    toml_str(base_sprite)
                );
                if let Some(pi) = pal_img {
                    let _ = writeln!(out, "palette_image = \"{pi}\"");
                }
                let _ = writeln!(
                    out,
                    "origin = [{rx}, {ry}]\ncell = [{w}, {h}]\ngrid = [1, 1]\ngroup = {}\nscaling = \"keep\"",
                    toml_str(region_sprite(r).trim_end_matches("/0"))
                );
                match background(r, policy(r)) {
                    Background::None => out.push('\n'),
                    Background::Whole => out.push_str("sampling = \"ui-background\"\n\n"),
                    Background::Partial(_) => unreachable!("partial backgrounds are never aliased"),
                }
                continue;
            }
            let image = format!("screen_{}{}", index[&(r.source.as_str(), r.keyed, r.mask.as_ref(), r.palette.as_ref())], if r.keyed { "k" } else { "o" });
            let _ = writeln!(
                out,
                "[sheets.screen_region_{n}]\nimage = \"{image}\"\norigin = [{x}, {y}]\ncell = [{w}, {h}]\ngrid = [1, 1]\ngroup = {}\nscaling = \"keep\"\n",
                toml_str(region_sprite(r).trim_end_matches("/0"))
            );
            match background(r, policy(r)) {
                Background::None => {},
                Background::Whole => out.push_str("sampling = \"ui-background\"\n\n"),
                Background::Partial(rectangles) => {
                    let _ = writeln!(out, "alpha_clear = {rectangles:?}\n");
                    let _ = writeln!(out, "[sheets.screen_background_region_{n}]\nimage = \"{image}\"\norigin = [{x}, {y}]\ncell = [{w}, {h}]\ngrid = [1, 1]\ngroup = {}\nscaling = \"keep\"\nsampling = \"ui-background\"\nalpha_keep = {rectangles:?}\n", toml_str(background_sprite(r).trim_end_matches("/0")));
                },
            }
        }
        for (n, (r, (dw, dh), [sx, sy])) in self.resized_regions.iter().enumerate() {
            let image = format!("screen_{}{}", index[&(r.source.as_str(), r.keyed, r.mask.as_ref(), r.palette.as_ref())], if r.keyed { "k" } else { "o" });
            let [x, y, w, h] = r.rect;
            let _ = writeln!(
                out,
                "[sheets.screen_resized_region_{n}]\nimage = \"{image}\"\norigin = [{x}, {y}]\ncell = [{w}, {h}]\ngrid = [1, 1]\nresize = [{dw}, {dh}]\nresize_step = [{sx}, {sy}]\ngroup = {}\nscaling = \"keep\"\n",
                toml_str(resized_region_sprite(r, (*dw, *dh), [*sx, *sy]).trim_end_matches("/0"))
            );
        }
        for (i, (source, keyed, mask, palette)) in images.iter().enumerate() {
            let options = if *keyed { keyed_options } else { opaque_options };
            let mut mask = mask.map(|(m, d)| mask_options(m, *d)).unwrap_or_default();
            if let Some(p) = palette {
                if !mask.is_empty() && !mask.ends_with('\n') {
                    mask.push('\n');
                }
                let _ = writeln!(mask, "palette = {}\npalette_range = [{}, {}]", toml_str(&p.image), p.first, p.count);
            }
            let _ = writeln!(out, "[images.screen_{i}{}]\nsource = {}\n{options}\n{mask}\n", if *keyed { "k" } else { "o" }, toml_str(source));
        }
        for (n, (name, (w, h))) in self.dynamic.iter().enumerate() {
            let _ = writeln!(
                out,
                "[images.screen_dynamic_{n}]\nsource = \"solid:0,0,0,255:{w}x{h}\"\n\n[sheets.screen_dynamic_{n}]\nimage = \"screen_dynamic_{n}\"\ncell = [{w}, {h}]\ngrid = [1, 1]\ngroup = {}\nscaling = \"keep\"\n",
                toml_str(dynamic_sprite(name, (*w, *h)).trim_end_matches("/0"))
            );
        }
        // One image per file, colours and rule; a sheet per region.
        let indexed_images: BTreeSet<(&str, Option<&PaletteFrom>, &Indices)> = self.indexed.iter().map(|(r, i)| (r.source.as_str(), r.palette.as_ref(), i)).collect();
        let indexed_index: std::collections::HashMap<_, usize> = indexed_images.iter().enumerate().map(|(n, k)| (*k, n)).collect();
        for (n, (r, indices)) in self.indexed.iter().enumerate() {
            let [x, y, w, h] = r.rect;
            let _ = writeln!(
                out,
                "[sheets.screen_indexed_region_{n}]\nimage = \"screen_indexed_{}\"\norigin = [{x}, {y}]\ncell = [{w}, {h}]\ngrid = [1, 1]\ngroup = {}\nscaling = \"keep\"\n",
                indexed_index[&(r.source.as_str(), r.palette.as_ref(), indices)],
                toml_str(indexed_sprite(r, indices).trim_end_matches("/0"))
            );
            if let Some(frame) = indices.frame { let _ = writeln!(out, "frame = {frame}\n"); }
            if let Some(r) = indices.resize {
                let _ = writeln!(out, "resize = [{}, {}]\nresize_step = [{}, {}]\n", r.size.0, r.size.1, r.sample_step[0], r.sample_step[1]);
                if indices.sample_offset != [0; 2] { let _ = writeln!(out, "resize_offset = {:?}\n", indices.sample_offset); }
            }
        }
        for (n, (source, palette, indices)) in indexed_images.iter().enumerate() {
            let mut palette = palette.map(|p| format!("palette = {}\npalette_range = [{}, {}]\n", toml_str(&p.image), p.first, p.count)).unwrap_or_default();
            // The existing atlas resizer consumes RGBA. Loader overrides retain
            // raw palette-alpha channels before that nearest-neighbor resize.
            if indices.resize.is_some() { palette.push_str("indexed = false\n"); }
            if let Some(frame) = indices.frame { let _ = writeln!(palette, "frames = [{frame}]"); }
            let _ = writeln!(out, "[images.screen_indexed_{n}]\nsource = {}\n{}\n{palette}", toml_str(source), indices.options());
        }
        out
    }

    /// Populates `out` directly with the same images and sheets as
    /// [`Self::description_with_backgrounds`], avoiding TOML formatting and
    /// parsing overhead.
    pub fn addition_with_backgrounds(
        &self,
        out: &mut render_desc::Addition,
        keyed_options: &toml::Table,
        opaque_options: &toml::Table,
        mask_options: impl Fn(&str, (i32, i32)) -> toml::Table,
        policy: impl Fn(&Region) -> Vec<[i32; 4]>,
    ) {
        type Key<'a> = (&'a str, bool, Option<&'a (String, (i32, i32))>, Option<&'a PaletteFrom>);
        let images: BTreeSet<Key> = self
            .regions
            .iter()
            .chain(self.resized_regions.iter().map(|(r, _, _)| r))
            .map(|r| (r.source.as_str(), r.keyed, r.mask.as_ref(), r.palette.as_ref()))
            .collect();
        let index: std::collections::HashMap<Key, usize> = images.iter().enumerate().map(|(i, k)| (*k, i)).collect();
        let alias_plan = self.plan_whole_aliases(&index, &policy);
        for (sheet_name, image, group, [x, y, w, h]) in alias_plan.synthetics {
            out.sheets.insert(
                sheet_name,
                render_desc::SheetDesc {
                    image,
                    origin: [x, y],
                    cell: [w, h],
                    grid: Some([1, 1]),
                    group: Some(group),
                    scaling: render_desc::SheetScaling::Keep,
                    ..Default::default()
                },
            );
        }
        for (n, r) in self.regions.iter().enumerate() {
            let [x, y, w, h] = r.rect;
            if let Some((base_sprite, rel, pal_img)) = &alias_plan.region_alias[n] {
                let mut sheet = render_desc::SheetDesc {
                    sprite: Some(base_sprite.clone()),
                    palette_image: pal_img.clone(),
                    origin: *rel,
                    cell: [w as u32, h as u32],
                    grid: Some([1, 1]),
                    group: Some(region_sprite(r).trim_end_matches("/0").to_owned()),
                    scaling: render_desc::SheetScaling::Keep,
                    ..Default::default()
                };
                match background(r, policy(r)) {
                    Background::None => {}
                    Background::Whole => sheet.sampling = render_desc::Sampling::UiBackground,
                    Background::Partial(_) => unreachable!("partial backgrounds are never aliased"),
                }
                out.sheets.insert(format!("screen_region_{n}"), sheet);
                continue;
            }
            let image = format!(
                "screen_{}{}",
                index[&(r.source.as_str(), r.keyed, r.mask.as_ref(), r.palette.as_ref())],
                if r.keyed { "k" } else { "o" }
            );
            let mut sheet = render_desc::SheetDesc {
                image: image.clone(),
                origin: [x as u32, y as u32],
                cell: [w as u32, h as u32],
                grid: Some([1, 1]),
                group: Some(region_sprite(r).trim_end_matches("/0").to_owned()),
                scaling: render_desc::SheetScaling::Keep,
                ..Default::default()
            };
            match background(r, policy(r)) {
                Background::None => {}
                Background::Whole => sheet.sampling = render_desc::Sampling::UiBackground,
                Background::Partial(rectangles) => {
                    sheet.alpha_clear = Some(rectangles.clone());
                    let bg_sheet = render_desc::SheetDesc {
                        image,
                        origin: [x as u32, y as u32],
                        cell: [w as u32, h as u32],
                        grid: Some([1, 1]),
                        group: Some(background_sprite(r).trim_end_matches("/0").to_owned()),
                        scaling: render_desc::SheetScaling::Keep,
                        sampling: render_desc::Sampling::UiBackground,
                        alpha_keep: Some(rectangles),
                        ..Default::default()
                    };
                    out.sheets.insert(format!("screen_background_region_{n}"), bg_sheet);
                }
            }
            out.sheets.insert(format!("screen_region_{n}"), sheet);
        }
        for (n, (r, (dw, dh), [sx, sy])) in self.resized_regions.iter().enumerate() {
            let image = format!(
                "screen_{}{}",
                index[&(r.source.as_str(), r.keyed, r.mask.as_ref(), r.palette.as_ref())],
                if r.keyed { "k" } else { "o" }
            );
            let [x, y, w, h] = r.rect;
            out.sheets.insert(
                format!("screen_resized_region_{n}"),
                render_desc::SheetDesc {
                    image,
                    origin: [x as u32, y as u32],
                    cell: [w as u32, h as u32],
                    grid: Some([1, 1]),
                    resize: Some([*dw, *dh]),
                    resize_step: Some([*sx, *sy]),
                    group: Some(resized_region_sprite(r, (*dw, *dh), [*sx, *sy]).trim_end_matches("/0").to_owned()),
                    scaling: render_desc::SheetScaling::Keep,
                    ..Default::default()
                },
            );
        }
        for (i, (source, keyed, mask, palette)) in images.iter().enumerate() {
            let mut options = if *keyed { keyed_options.clone() } else { opaque_options.clone() };
            if let Some((m, d)) = mask {
                for (k, v) in mask_options(m, *d) {
                    options.insert(k, v);
                }
            }
            if let Some(p) = palette {
                options.insert("palette".into(), toml::Value::String(p.image.clone()));
                options.insert(
                    "palette_range".into(),
                    toml::Value::Array(vec![
                        toml::Value::Integer(i64::from(p.first)),
                        toml::Value::Integer(i64::from(p.count)),
                    ]),
                );
            }
            out.images.insert(
                format!("screen_{i}{}", if *keyed { "k" } else { "o" }),
                render_desc::ImageDesc { source: (*source).to_owned(), options },
            );
        }
        for (n, (name, (w, h))) in self.dynamic.iter().enumerate() {
            let img_name = format!("screen_dynamic_{n}");
            out.images.insert(
                img_name.clone(),
                render_desc::ImageDesc {
                    source: format!("solid:0,0,0,255:{w}x{h}"),
                    options: toml::Table::new(),
                },
            );
            out.sheets.insert(
                img_name.clone(),
                render_desc::SheetDesc {
                    image: img_name,
                    cell: [*w, *h],
                    grid: Some([1, 1]),
                    group: Some(dynamic_sprite(name, (*w, *h)).trim_end_matches("/0").to_owned()),
                    scaling: render_desc::SheetScaling::Keep,
                    ..Default::default()
                },
            );
        }
        let indexed_images: BTreeSet<(&str, Option<&PaletteFrom>, &Indices)> =
            self.indexed.iter().map(|(r, i)| (r.source.as_str(), r.palette.as_ref(), i)).collect();
        let indexed_index: std::collections::HashMap<_, usize> =
            indexed_images.iter().enumerate().map(|(n, k)| (*k, n)).collect();
        for (n, (r, indices)) in self.indexed.iter().enumerate() {
            let [x, y, w, h] = r.rect;
            let mut sheet = render_desc::SheetDesc {
                image: format!("screen_indexed_{}", indexed_index[&(r.source.as_str(), r.palette.as_ref(), indices)]),
                origin: [x as u32, y as u32],
                cell: [w as u32, h as u32],
                grid: Some([1, 1]),
                group: Some(indexed_sprite(r, indices).trim_end_matches("/0").to_owned()),
                scaling: render_desc::SheetScaling::Keep,
                ..Default::default()
            };
            if let Some(frame) = indices.frame {
                sheet.frame = frame as usize;
            }
            if let Some(res) = indices.resize {
                sheet.resize = Some([res.size.0, res.size.1]);
                sheet.resize_step = Some(res.sample_step);
                if indices.sample_offset != [0; 2] {
                    sheet.resize_offset = indices.sample_offset;
                }
            }
            out.sheets.insert(format!("screen_indexed_region_{n}"), sheet);
        }
        for (n, (source, palette, indices)) in indexed_images.iter().enumerate() {
            let mut options = indices.options_table();
            if let Some(p) = palette {
                options.insert("palette".into(), toml::Value::String(p.image.clone()));
                options.insert(
                    "palette_range".into(),
                    toml::Value::Array(vec![
                        toml::Value::Integer(i64::from(p.first)),
                        toml::Value::Integer(i64::from(p.count)),
                    ]),
                );
            }
            if indices.resize.is_some() {
                options.insert("indexed".into(), toml::Value::Boolean(false));
            }
            if let Some(frame) = indices.frame {
                options.insert(
                    "frames".into(),
                    toml::Value::Array(vec![toml::Value::Integer(i64::from(frame))]),
                );
            }
            out.images.insert(
                format!("screen_indexed_{n}"),
                render_desc::ImageDesc { source: (*source).to_owned(), options },
            );
        }
    }
}

/// The free sprites drawing `elements` (screen space) after render pass
/// `after_pass` (`u32::MAX`: on top of everything); elements whose art is
/// not compiled are left out.
pub fn sprites(elements: &[Element], compiled: &Compiled, after_pass: u32) -> Vec<FreeSprite> {
    sprites_with_backgrounds(elements, compiled, after_pass, |_| Vec::new())
}

/// Draws the same elements, splitting only the source regions explicitly
/// named by `policy`. Both halves retain the original position, clip,
/// opacity and order before following controls or text.
pub fn sprites_with_backgrounds(elements: &[Element], compiled: &Compiled, after_pass: u32, policy: impl Fn(&Region) -> Vec<[i32; 4]>) -> Vec<FreeSprite> {
    let mut out = Vec::new();
    let ordinary: Vec<_> = elements
        .iter()
        .filter(|e| !e.is_empty())
        .filter_map(|e| {
            if let Element::Fill { rect, rgb, alpha, clip } = e {
                if *alpha == 0 { return None; }
                return Some((e, FreeSprite {
                    x: rect[0], y: rect[1], screen: true, after_pass, clip: Some(*clip),
                    solid: Some(scene::SolidRect { width: rect[2] as u32, height: rect[3] as u32, rgba: [rgb[0], rgb[1], rgb[2], *alpha] }),
                    ..Default::default()
                }));
            }
            // Sprites are placed by their anchor; elements give their top-left.
            let anchor = |name: &str| {
                let id = compiled.sprite(name)?;
                compiled.atlas.sprites.get(id.0 as usize).map(|s| (s.anchor_x, s.anchor_y))
            };
            let (scale_den, palette) = match e {
                Element::Sprite { scale_den, palette, .. } => (*scale_den, if palette.is_empty() { 0 } else { compiled.palette(palette).unwrap_or(0) }),
                // A shade: the scale blend its rule's levels are sixteenths of.
                Element::Indexed { indices, .. } if !indices.shade.is_empty() => (16, 0),
                _ => (0, 0),
            };
            let (name, (x, y), clip) = match e {
                Element::Sprite { name, at: (x, y), clip, .. } | Element::PaletteAlphaSprite { name, at: (x, y), clip } => {
                    let (ax, ay) = anchor(name).unwrap_or((0, 0));
                    (name.clone(), (x - ax, y - ay), *clip)
                }
                // The whole picture, moved so the region lands at `at`, clipped
                // to the region.
                Element::Dynamic { name, size, rect: [rx, ry, rw, rh], at: (x, y), clip } => {
                    let region = [*x, *y, x + rw, y + rh];
                    let clip = [clip[0].max(region[0]), clip[1].max(region[1]), clip[2].min(region[2]), clip[3].min(region[3])];
                    (dynamic_sprite(name, *size), (x - rx, y - ry), clip)
                }
                Element::Image { region, at, clip } | Element::OpacityImage { region, at, clip, .. } => (region_sprite(region), *at, *clip),
                Element::Indexed { region, indices, at, clip } => (indexed_sprite(region, indices), *at, *clip),
                Element::ResizedImage { region, at, size, sample_step, clip, .. } => (resized_region_sprite(region, (size.0 as u32, size.1 as u32), *sample_step), *at, *clip),
                Element::Fill { .. } => return None,
            };
            let (set, _) = compiled.set(&name)?;
            Some((e, FreeSprite {
                set: set.raw(),
                x,
                y,
                screen: true,
                after_pass,
                phase: 0,
                ticks_per_frame: 1,
                scale_den,
                blend: if matches!(e, Element::PaletteAlphaSprite { .. }) || matches!(e, Element::Indexed { indices, .. } if indices.palette_alpha.is_some()) { scene::SpriteBlend::PaletteAlpha256 } else { scene::SpriteBlend::Alpha },
                tint: match e { Element::OpacityImage { opacity, .. } | Element::ResizedImage { opacity, .. } => (255 - u32::from(*opacity)) << 24, _ => 0 },
                zoom_art: 0,
                zoom: (0, 0),
                zoom_offset: (0, 0),
                clip: Some(clip),
                not_in_view: None,
                glyph: None, solid: None, output_rect: None,
                palette: palette,
                category: 0,
            }))
        })
        .collect();
    for (element, sprite) in ordinary {
        if let Element::Image { region, .. } | Element::OpacityImage { region, .. } = element {
            if matches!(background(region, policy(region)), Background::Partial(_)) {
                let Some((set, _)) = compiled.set(&background_sprite(region)) else { continue };
                out.extend([sprite, FreeSprite { set: set.raw(), ..sprite }]);
                continue;
            }
        }
        out.push(sprite);
    }
    out
}


/// The scene patch giving run-time picture `name` (`size`) its pixels
/// (row-major RGBA), if the description has it.
pub fn patch(compiled: &Compiled, name: &str, size: (u32, u32), rgba: Vec<u8>) -> Option<scene::Patch> {
    let sprite = dynamic_sprite(name, size);
    compiled.sprite_names.contains(&sprite).then_some(())?;
    (rgba.len() == (size.0 * size.1 * 4) as usize).then(|| scene::Patch { sprite, width: size.0, height: size.1, rgba })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn art_lists_round_trip() {
        let mut art = ScreenArt::default();
        art.regions.insert(Region { source: "Art/Reports/a b.pcx".into(), rect: [1, -2, 30, 40], keyed: true, mask: None, palette: None });
        art.regions.insert(Region {
            source: "Art/x.pcx".into(),
            rect: [0, 0, 5, 5],
            keyed: false,
            mask: Some(("Art/m.pcx".into(), (-3, 4))),
            palette: Some(PaletteFrom { image: "Art/p.pcx".into(), first: 16, count: 32 }),
        });
        art.fills.insert(([1, 2, 3, 128], (640, 1)));
        art.dynamic.insert(("minimap".into(), (230, 107)));
        art.resized_regions.insert((art.regions.iter().next().unwrap().clone(), (13, 7), [151236, 187245]));
        assert_eq!(ScreenArt::parse_lines(&format!("# a comment\n{}font\tLucida\n", art.to_lines())), art);
    }


    #[test]
    fn generated_background_metadata_preserves_copies_crops_and_preload_round_trip() {
        let background = Region {
            source: "example-background.pcx".into(),
            rect: [0, 0, 1023, 327], keyed: false, mask: None, palette: None,
        };
        let cropped = Region { rect: [17, 29, 43, 31], ..background.clone() };
        let masked = Region { mask: Some(("mask.pcx".into(), (3, 5))), ..cropped.clone() };
        let button = Region { source: "example-controls.pcx".into(), rect: [2, 3, 24, 18], keyed: true, mask: None, palette: None };
        let elements = [
            Element::Image { region: background.clone(), at: (0, 0), clip: [0, 0, 1023, 327] },
            Element::Image { region: cropped.clone(), at: (100, 200), clip: [100, 200, 143, 231] },
            Element::OpacityImage { region: cropped.clone(), at: (300, 400), clip: [305, 406, 333, 426], opacity: 128 },
            Element::Image { region: masked.clone(), at: (10, 20), clip: [0, 0, 1023, 327] },
            Element::Image { region: button.clone(), at: (10, 20), clip: [0, 0, 1023, 327] },
            Element::ResizedImage { region: cropped.clone(), at: (10, 20), size: (30, 20), sample_step: [93934, 101580], clip: [0, 0, 1023, 327], opacity: 255 },
        ];
        let mut art = ScreenArt::default();
        art.add(&elements);
        assert_eq!(art.regions.len(), 4, "copies share the source region regardless of placement, clipping and opacity");
        let recovered = ScreenArt::parse_lines(&art.to_lines());
        assert_eq!(recovered, art);
        let description = |art: &ScreenArt| art.description_with_backgrounds("transparent = [254, 255]", "transparent = []", |source, (x, y)| {
            format!("mask = {}\nmask_offset = [{x}, {y}]", toml_str(source))
        }, |region| if region.source == "example-background.pcx" && region.mask.is_none() && region.palette.is_none() { vec![[0, 0, 1023, 327]] } else { Vec::new() });
        let generated = description(&art);
        assert_eq!(description(&recovered), generated, "preload art and a live capture classify the same source crops");
        let table: toml::Table = generated.parse().unwrap();
        let sheets = table["sheets"].as_table().unwrap();
        let sheet = |name: String| sheets.values().find(|sheet| sheet["group"].as_str() == Some(name.trim_end_matches("/0"))).unwrap();
        assert_eq!(sheet(region_sprite(&background))["sampling"].as_str(), Some("ui-background"));
        let crop_sheet = sheet(region_sprite(&cropped));
        assert_eq!(crop_sheet["sampling"].as_str(), Some("ui-background"));
        assert_eq!(crop_sheet["origin"].as_array().unwrap().iter().map(|v| v.as_integer().unwrap()).collect::<Vec<_>>(), [17, 29]);
        assert_eq!(crop_sheet["cell"].as_array().unwrap().iter().map(|v| v.as_integer().unwrap()).collect::<Vec<_>>(), [43, 31]);
        for name in [region_sprite(&masked), region_sprite(&button), resized_region_sprite(&cropped, (30, 20), [93934, 101580])] {
            assert!(sheet(name).get("sampling").is_none(), "masked, mixed and already resized art keep nearest sampling");
        }
        let images = table["images"].as_table().unwrap();
        let masked_image = &images[sheet(region_sprite(&masked))["image"].as_str().unwrap()];
        assert_eq!(masked_image["mask"].as_str(), Some("mask.pcx"));
        assert_eq!(masked_image["mask_offset"].as_array().unwrap().iter().map(|v| v.as_integer().unwrap()).collect::<Vec<_>>(), [3, 5]);
        let text = format!("grid = {{ layout = \"orthogonal\", step = [1, 1] }}\n{generated}");
        assert!(render_desc::Description::parse(&text).is_ok());
    }

    struct Plain;
    impl render_desc::ImageLoader for Plain {
        fn load(&self, _: &str, _: &toml::Table) -> Result<Vec<tile_render::RgbaImage>, String> {
            Ok(vec![tile_render::RgbaImage::from_fn(64, 64, |x, y| [x as u8, y as u8, 0, 255])])
        }
        fn palette(&self, _: &str, _: &toml::Table) -> Result<Vec<[u8; 4]>, String> {
            Ok(vec![[1, 2, 3, 255]; 256])
        }
    }

    #[test]
    fn readiness_requires_each_element_and_its_requested_palette() {
        let region = Region { source: "panel.pcx".into(), rect: [0, 0, 8, 6], keyed: true, mask: None, palette: None };
        let elements = vec![
            Element::Image { region: region.clone(), at: (1, 2), clip: [0, 0, 80, 60] },
            Element::OpacityImage { region: region.clone(), at: (1, 2), clip: [0, 0, 80, 60], opacity: 128 },
            Element::Fill { rect: [2, 3, 4, 5], rgb: [1, 2, 3], alpha: 255, clip: [0, 0, 80, 60] },
            Element::Dynamic { name: "minimap".into(), size: (8, 6), rect: [0, 0, 8, 6], at: (1, 2), clip: [0, 0, 80, 60] },
            Element::Sprite { name: region_sprite(&region), at: (1, 2), clip: [0, 0, 80, 60], scale_den: 0, palette: String::new() },
        ];
        let compile = |art: &ScreenArt, extra: &str| {
            let text = format!("[grid]\nlayout = \"orthogonal\"\nstep = [1, 1]\n{}\n{extra}", art.description("", "", |_, _| String::new()));
            render_desc::Description::parse(&text).unwrap().compile(&Plain, 256).unwrap()
        };
        let empty = compile(&ScreenArt::default(), "");
        assert!(elements.iter().all(|element| matches!(element, Element::Fill { .. }) == element.ready(&empty)));
        let mut art = ScreenArt::default();
        art.add(&elements);
        let compiled = compile(&art, "[palettes.loaded]\nsource = \"palette\"\n[sets.empty]\nframes = []\n");
        assert!(elements.iter().all(|element| element.ready(&compiled)));
        assert!(elements.iter().all(|element| element.ready(&compiled.without_pixels())));
        let mut sprite = elements[4].clone();
        if let Element::Sprite { palette, .. } = &mut sprite { *palette = "missing".into(); }
        assert!(!sprite.ready(&compiled), "a named palette must not silently fall back to row zero");
        if let Element::Sprite { palette, .. } = &mut sprite { *palette = "loaded".into(); }
        assert!(sprite.ready(&compiled));
        if let Element::Sprite { name, palette, .. } = &mut sprite { *name = "empty".into(); palette.clear(); }
        assert!(!sprite.ready(&compiled), "an empty named animation has no drawable frame");
    }

    #[test]
    fn oversized_opaque_screen_art_is_not_ready_because_its_placeholder_exists() {
        let region = Region { source: "solid:255,10,20,255:8x2".into(), rect: [0, 0, 8, 2], keyed: false, mask: None, palette: None };
        let image = Element::Image { region: region.clone(), at: (0, 0), clip: [0, 0, 8, 2] };
        let sprite = Element::Sprite { name: region_sprite(&region), at: (0, 0), clip: [0, 0, 8, 2], scale_den: 0, palette: String::new() };
        let mut art = ScreenArt::default();
        art.add(std::slice::from_ref(&image));
        let description = render_desc::Description::parse(&format!("grid = {{ layout = \"orthogonal\", step = [1, 1] }}\n{}", art.description("", "", |_, _| String::new()))).unwrap();
        let small = description.compile(&Plain, 4).unwrap();
        assert!(small.set(&region_sprite(&region)).is_some(), "oversized placeholders retain their names and ids");
        assert!(!image.ready(&small) && !sprite.ready(&small));
        assert!(!image.ready(&small.without_pixels()));
        let complete = description.compile(&Plain, 16).unwrap();
        assert!(image.ready(&complete) && sprite.ready(&complete));
    }

    #[test]
    fn invisible_elements_do_not_wait_for_art() {
        let empty = render_desc::Description::parse("[grid]\nlayout = \"orthogonal\"\nstep = [1, 1]\n").unwrap().compile(&Plain, 256).unwrap();
        let region = Region { source: "missing.pcx".into(), rect: [0, 0, 8, 6], keyed: true, mask: None, palette: None };
        let elements = [
            Element::Image { region: Region { rect: [0, 0, 0, 6], ..region.clone() }, at: (0, 0), clip: [0, 0, 80, 60] },
            Element::Image { region: region.clone(), at: (100, 0), clip: [0, 0, 80, 60] },
            Element::OpacityImage { region: region.clone(), at: (0, 0), clip: [0, 0, 80, 60], opacity: 0 },
            Element::Fill { rect: [0, 0, 8, 6], rgb: [1, 2, 3], alpha: 0, clip: [0, 0, 80, 60] },
            Element::Dynamic { name: "missing".into(), size: (8, 6), rect: [0, 0, 0, 6], at: (0, 0), clip: [0, 0, 80, 60] },
            Element::Sprite { name: "missing".into(), at: (0, 0), clip: [5, 5, 5, 8], scale_den: 0, palette: "missing".into() },
        ];
        assert!(elements.iter().all(|element| element.ready(&empty)));
        let visible = Element::Image { region, at: (i32::MAX - 2, 0), clip: [i32::MAX - 3, 0, i32::MAX, 10] };
        assert!(!visible.ready(&empty), "visibility arithmetic must not overflow at screen coordinate limits");
    }

    #[test]
    fn resized_palette_alpha_rules_round_trip_and_keep_native_samples_and_typed_mode() {
        let region = Region { source: "piece picture.pcx".into(), rect: [8, 4, 9, 5], keyed: true, mask: None, palette: None };
        let resize = Some(IndexedResize { size: (5, 3), sample_step: [117964, 109226] });
        let smoke = Indices { frame: Some(0), transparent: (0..=255).collect(), resize, palette_alpha: Some(PaletteAlpha { source: "Art/Smoke Palette.pcx".into(), first: 224, count: 16, skip: [0, 0, 255] }), ..Default::default() };
        let shades = Indices { shade: vec![(249, 10)], resize, ..Default::default() };
        let elements = [Element::Indexed { region: region.clone(), indices: smoke.clone(), at: (2, 3), clip: [4, 3, 7, 6] }, Element::Indexed { region, indices: shades, at: (9, 3), clip: [9, 3, 14, 6] }];
        let mut art = ScreenArt::default();
        art.add(&elements);
        let mut original = smoke.clone(); original.resize = None;
        if let Element::Indexed { region, .. } = &elements[0] { art.indexed.insert((indexed_region(region), original)); }
        let recovered = ScreenArt::parse_lines(&art.to_lines());
        assert_eq!(recovered, art);
        let description = art.description("", "", |_, _| String::new());
        assert!(description.contains("resize = [5, 3]"));
        assert!(description.contains("resize_step = [117964, 109226]"));
        assert!(description.contains("palette_alpha = { source = \"Art/Smoke Palette.pcx\", first = 224, count = 16, skip = [0, 0, 255] }"));
        let compiled = render_desc::Description::parse(&format!("[grid]\nlayout = 'orthogonal'\nstep = [1, 1]\n{description}")).unwrap().compile(&Plain, 256).unwrap();
        let sprites = sprites(&elements, &compiled, 0);
        assert_eq!(sprites.len(), 2);
        assert_eq!(sprites[0].blend, scene::SpriteBlend::PaletteAlpha256);
        assert_eq!(sprites[1].blend, scene::SpriteBlend::Alpha);
        assert_eq!(sprites[1].scale_den, 16);
        let id = compiled.sprite(&indexed_sprite(match &elements[0] { Element::Indexed { region, .. } => region, _ => unreachable!() }, &smoke)).unwrap();
        let sprite = compiled.atlas.sprites[id.0 as usize];
        assert_eq!((sprite.width, sprite.height), (5, 3));
        let page = &compiled.atlas.pages[sprite.page as usize];
        for y in 0..3 { for x in 0..5 { assert_eq!(page.get(sprite.atlas_x + x, sprite.atlas_y + y), [(8 + x * 117964 / 65536) as u8, (4 + y * 109226 / 65536) as u8, 0, 255]); } }
    }

    #[test]
    fn indexed_art_survives_preload_lists_with_palette_and_blend_rules() {
        let region = Region { source: "Territory.pcx".into(), rect: [3, 7, 48, 49], keyed: true, mask: None,
            palette: Some(PaletteFrom { image: "ntp03.pcx".into(), first: 64, count: 2 }) };
        let elements = [
            Element::Indexed { region: region.clone(), indices: Indices { transparent: vec![0, 1, 224, 255], shade: vec![], ..Default::default() }, at: (12, 13), clip: [0, 0, 100, 100] },
            Element::Indexed { region, indices: Indices { transparent: vec![], shade: vec![(248, 8), (249, 10)], ..Default::default() }, at: (12, 13), clip: [0, 0, 100, 100] },
        ];
        let mut art = ScreenArt::default();
        art.add(&elements);
        let recovered = ScreenArt::parse_lines(&art.to_lines());
        assert_eq!(recovered, art);
        assert_eq!(recovered.description("", "", |_, _| String::new()), art.description("", "", |_, _| String::new()));
        assert!(ScreenArt::parse_lines("indexed\tx\t0,0,1,1\t-\t0,0\t\t248:17\n").is_empty());
    }

    #[test]
    fn fading_images_share_one_atlas_region() {
        let region = Region { source: "bubble.pcx".into(), rect: [0, 0, 16, 16], keyed: true, mask: None, palette: None };
        let elements: Vec<_> = (1..=255).map(|opacity| Element::OpacityImage { region: region.clone(), at: (0, 0), clip: [0, 0, 16, 16], opacity }).collect();
        let mut art = ScreenArt::default();
        assert!(art.add(&elements));
        assert_eq!(art.regions.len(), 1);
        let text = format!("[grid]\nlayout = \"orthogonal\"\nstep = [1, 1]\n{}", art.description("", "", |_, _| String::new()));
        let compiled = render_desc::Description::parse(&text).unwrap().compile(&Plain, 256).unwrap();
        let draws = sprites(&elements, &compiled, u32::MAX);
        assert_eq!(draws.len(), 255);
        assert!(draws.iter().all(|draw| draw.set == draws[0].set));
        for (draw, opacity) in draws.iter().zip(1..=255_u32) {
            assert_eq!(255 - (draw.tint >> 24), opacity);
        }
    }

    #[test]
    fn resized_regions_cache_sizes_and_keep_cropped_pixels_transparency_and_opacity() {
        struct Icons;
        impl render_desc::ImageLoader for Icons {
            fn load(&self, name: &str, options: &toml::Table) -> Result<Vec<tile_render::RgbaImage>, String> {
                assert_eq!(name, "icon.pcx");
                assert_eq!(options["transparent"].as_array().unwrap().iter().map(|v| v.as_integer().unwrap()).collect::<Vec<_>>(), [254, 255]);
                assert_eq!(options["palette"].as_str(), Some("colors.pcx"));
                assert_eq!(options["palette_range"].as_array().unwrap().iter().map(|v| v.as_integer().unwrap()).collect::<Vec<_>>(), [16, 32]);
                assert_eq!(options["mask"].as_str(), Some("mask.pcx"));
                assert_eq!(options["mask_offset"].as_array().unwrap().iter().map(|v| v.as_integer().unwrap()).collect::<Vec<_>>(), [3, 4]);
                Ok(vec![tile_render::RgbaImage::from_fn(32, 32, |x, y| [x as u8, y as u8, 17, if x == 11 && y == 5 { 0 } else { 255 }])])
            }
        }
        let region = Region {
            source: "icon.pcx".into(), rect: [8, 4, 9, 5], keyed: true,
            mask: Some(("mask.pcx".into(), (3, 4))),
            palette: Some(PaletteFrom { image: "colors.pcx".into(), first: 16, count: 32 }),
        };
        let elements = [
            Element::ResizedImage { region: region.clone(), at: (100, 50), size: (5, 3), sample_step: [117964, 109226], clip: [102, 51, 105, 53], opacity: 128 },
            Element::ResizedImage { region: region.clone(), at: (200, 50), size: (5, 3), sample_step: [117964, 109226], clip: [0, 0, 300, 100], opacity: 64 },
            Element::ResizedImage { region: region.clone(), at: (0, 0), size: (7, 4), sample_step: [84260, 81920], clip: [0, 0, 300, 100], opacity: 255 },
            Element::ResizedImage { region: region.clone(), at: (0, 0), size: (5, 3), sample_step: [65536, 65536], clip: [0, 0, 300, 100], opacity: 255 },
        ];
        let mut art = ScreenArt::default();
        assert!(art.add(&elements));
        assert!(!art.add(&elements));
        assert_eq!(art.resized_regions.len(), 3);
        assert!(art.regions.is_empty());
        assert!(!art.is_empty());
        assert_eq!(ScreenArt::parse_lines(&art.to_lines()), art);
        let mut first = ScreenArt::default();
        first.add(&elements[..2]);
        let remaining = art.minus(&first);
        assert_eq!(remaining.resized_regions.len(), 2);
        assert!(art.covers(&first) && !first.covers(&art));
        assert!(art.covers(&remaining));
        let text = format!("[grid]\nlayout = \"orthogonal\"\nstep = [1, 1]\n{}", art.description("transparent = [254, 255]", "transparent = []", |name, (x, y)| format!("mask = \"{name}\"\nmask_offset = [{x}, {y}]\n")));
        let desc = render_desc::Description::parse(&text).unwrap();
        assert_eq!(desc.images.len(), 1, "sizes and opacity share the decoded file");
        let compiled = desc.compile(&Icons, 256).unwrap();
        assert!(elements.iter().all(|element| element.ready(&compiled) && element.ready(&compiled.without_pixels())));
        let sprite = compiled.atlas.sprites[compiled.sprite(&resized_region_sprite(&region, (5, 3), [117964, 109226])).unwrap().0 as usize];
        assert_eq!((sprite.width, sprite.height), (5, 3));
        let page = &compiled.atlas.pages[sprite.page as usize];
        for (y, sy) in [4, 5, 7].into_iter().enumerate() {
            for (x, sx) in [8, 9, 11, 13, 15].into_iter().enumerate() {
                assert_eq!(page.get(sprite.atlas_x + x as u32, sprite.atlas_y + y as u32), [sx, sy, 17, if sx == 11 && sy == 5 { 0 } else { 255 }]);
            }
        }
        let draws = sprites(&elements, &compiled, 7);
        let other = compiled.atlas.sprites[compiled.sprite(&resized_region_sprite(&region, (5, 3), [65536, 65536])).unwrap().0 as usize];
        assert_eq!(compiled.atlas.pages[other.page as usize].get(other.atlas_x + 2, other.atlas_y), [10, 4, 17, 255], "equal dimensions with different steps need different cached pixels");
        assert_eq!(draws.len(), 4);
        assert_eq!(draws[0].set, draws[1].set);
        assert_ne!(draws[0].set, draws[2].set);
        assert_ne!(draws[0].set, draws[3].set);
        assert_eq!((draws[0].x, draws[0].y, draws[0].clip, draws[0].after_pass), (100, 50, Some([102, 51, 105, 53]), 7));
        assert_eq!(draws.iter().map(|s| 255 - (s.tint >> 24)).collect::<Vec<_>>(), [128, 64, 255, 255]);
    }

    #[test]
    fn resized_visibility_and_readiness_use_destination_size() {
        let empty = render_desc::Description::parse("[grid]\nlayout = \"orthogonal\"\nstep = [1, 1]\n").unwrap().compile(&Plain, 256).unwrap();
        let region = Region { source: "icon.pcx".into(), rect: [0, 0, 8, 6], keyed: true, mask: None, palette: None };
        let element = |size, opacity, at| Element::ResizedImage { region: region.clone(), size, sample_step: [26214, 39321], opacity, at, clip: [0, 0, 100, 100] };
        for invisible in [element((0, 3), 255, (0, 0)), element((5, -1), 255, (0, 0)), element((5, 3), 0, (0, 0)), element((5, 3), 255, (-5, 0))] {
            assert!(invisible.ready(&empty));
        }
        let visible = element((20, 10), 255, (-9, 0));
        assert!(!visible.ready(&empty), "the resized image reaches the clip although its source size would not");
        let mut art = ScreenArt::default();
        art.add(std::slice::from_ref(&visible));
        let desc = render_desc::Description::parse(&format!("grid = {{ layout = \"orthogonal\", step = [1, 1] }}\n{}", art.description("", "", |_, _| String::new()))).unwrap();
        assert!(!visible.ready(&desc.compile(&Plain, 16).unwrap()), "an oversized placeholder cannot draw the resized image");
        assert!(visible.ready(&desc.compile(&Plain, 64).unwrap()));
    }

    #[test]
    fn fills_emit_without_requesting_or_compiling_any_art() {
        let fill = Element::Fill { rect: [5, 6, 700, 800], rgb: [1, 2, 3], alpha: 128, clip: [10, 20, 40, 50] };
        let mut art = ScreenArt::default();
        assert!(!art.add(&[fill.clone()]));
        assert!(art.is_empty());
        assert!(!art.description("", "", |_, _| String::new()).contains("solid:"));
        let compiled = render_desc::Description::parse("[grid]\nlayout = \"orthogonal\"\nstep = [1, 1]\n").unwrap().compile(&Plain, 16).unwrap();
        assert!(fill.ready(&compiled));
        let commands = sprites(&[fill], &compiled, 9);
        assert_eq!(commands.len(), 1);
        assert_eq!((commands[0].x, commands[0].y, commands[0].after_pass, commands[0].clip), (5, 6, 9, Some([10, 20, 40, 50])));
        assert_eq!(commands[0].solid, Some(scene::SolidRect { width: 700, height: 800, rgba: [1, 2, 3, 128] }));
    }

    #[test]
    fn screens_compile_and_place_their_art() {
        let region = |source: &str, keyed| Region { source: source.into(), rect: [8, 4, 16, 10], keyed, mask: None, palette: None };
        let elements = vec![
            Element::Image { region: region("b.pcx", true), at: (100, 50), clip: [0, 0, 640, 480] },
            Element::Image { region: region("a.pcx", false), at: (3, 4), clip: [0, 0, 10, 10] },
            Element::Fill { rect: [5, 6, 7, 8], rgb: [1, 2, 3], alpha: 128, clip: [0, 0, 640, 480] },
        ];
        let mut art = ScreenArt::default();
        assert!(art.add(&elements));
        assert!(!art.add(&elements));
        let text = format!("[grid]\nlayout = \"orthogonal\"\nstep = [1, 1]\n{}", art.description("", "", |_, _| String::new()));
        let compiled = render_desc::Description::parse(&text).unwrap().compile(&Plain, 256).unwrap();
        let sprites = sprites(&elements, &compiled, u32::MAX);
        assert_eq!(sprites.len(), 3);
        assert_eq!((sprites[1].x, sprites[1].y, sprites[1].clip), (3, 4, Some([0, 0, 10, 10])));
        assert!(sprites.iter().all(|s| s.screen));
    }

    #[test]
    fn addition_with_backgrounds_matches_toml_description_bit_for_bit() {
        let mut art = ScreenArt::default();
        art.regions.insert(Region { source: "bg.pcx".into(), rect: [0, 0, 16, 12], keyed: false, mask: None, palette: None });
        art.regions.insert(Region {
            source: "btn.pcx".into(),
            rect: [2, 3, 10, 8],
            keyed: true,
            mask: Some(("mask.pcx".into(), (-1, 2))),
            palette: Some(PaletteFrom { image: "pal.pcx".into(), first: 16, count: 32 }),
        });
        art.resized_regions.insert((
            Region { source: "icon.pcx".into(), rect: [0, 0, 12, 12], keyed: true, mask: None, palette: None },
            (6, 6),
            [131072, 131072],
        ));
        art.dynamic.insert(("minimap".into(), (12, 8)));
        art.indexed.insert((
            Region { source: "shade.pcx".into(), rect: [1, 1, 8, 8], keyed: true, mask: None, palette: None },
            Indices { transparent: vec![255], shade: vec![(240, 8)], ..Default::default() },
        ));
        let policy = |r: &Region| if r.source == "bg.pcx" { vec![[0, 0, 8, 12]] } else { Vec::new() };
        let toml_text = art.description_with_backgrounds(
            "transparent = [254, 255]",
            "transparent = []",
            |m, (dx, dy)| format!("alpha_image = {}\nalpha_offset = [{dx}, {dy}]", toml_str(m)),
            policy,
        );
        let keyed_opts: toml::Table = toml::from_str("transparent = [254, 255]").unwrap();
        let opaque_opts: toml::Table = toml::from_str("transparent = []").unwrap();
        let mut add = render_desc::Addition::default();
        art.addition_with_backgrounds(
            &mut add,
            &keyed_opts,
            &opaque_opts,
            |m, (dx, dy)| {
                let mut t = toml::Table::new();
                t.insert("alpha_image".into(), toml::Value::String(m.to_owned()));
                t.insert(
                    "alpha_offset".into(),
                    toml::Value::Array(vec![toml::Value::Integer(i64::from(dx)), toml::Value::Integer(i64::from(dy))]),
                );
                t
            },
            policy,
        );
        let base = render_desc::Description::parse("grid = { layout = \"orthogonal\", step = [1, 1] }").unwrap();
        let (mut c1, mut g1) = base.compile_growing(&Plain, 256, true).unwrap();
        let (mut c2, mut g2) = base.compile_growing(&Plain, 256, true).unwrap();
        let gr1 = g1.grow(&c1, &toml_text, &Plain).unwrap();
        let gr2 = g2.grow_addition_parallel(&c2, add, &Plain).unwrap();
        c1.apply(&gr1);
        c2.apply(&gr2);
        assert_eq!(c1.sprite_names, c2.sprite_names);
        assert_eq!(c1.atlas.sprites, c2.atlas.sprites);
        assert_eq!(c1.atlas.pages, c2.atlas.pages);
    }

    #[test]
    fn whole_pcx_aliasing_deduplicates_indexed_crops_and_keyed_opaque_views_with_bit_exact_render() {
        struct IndexedUiLoader;
        impl render_desc::ImageLoader for IndexedUiLoader {
            fn load(&self, _: &str, options: &toml::Table) -> Result<Vec<tile_render::RgbaImage>, String> {
                let keyed = options.get("transparent").and_then(toml::Value::as_array).is_some_and(|a| !a.is_empty());
                Ok(vec![tile_render::RgbaImage::from_fn(64, 48, |x, y| {
                    let idx = if (x + y) % 11 == 0 { 255u8 } else { ((x * 3 + y * 5) % 250) as u8 };
                    if keyed && idx == 255 { [0, 0, 0, 0] } else { [idx, 255 - idx, 140, 255] }
                })])
            }
            fn indexed(&self, _: &str, options: &toml::Table) -> Result<Option<Vec<render_desc::IndexedFrame>>, String> {
                let keyed = options.get("transparent").and_then(toml::Value::as_array).is_some_and(|a| !a.is_empty());
                let mut pal = vec![[0u8; 4]; 256];
                for i in 0..256 {
                    pal[i] = if keyed && i == 255 { [0, 0, 0, 0] } else { [i as u8, (255 - i) as u8, 140, 255] };
                }
                let pixels = tile_render::IndexImage::from_fn(64, 48, |x, y| {
                    if (x + y) % 11 == 0 { 255u8 } else { ((x * 3 + y * 5) % 250) as u8 }
                });
                Ok(Some(vec![render_desc::IndexedFrame { pixels, palette: pal }]))
            }
            fn indexed_palettes(&self, s: &str, o: &toml::Table) -> Result<Option<Vec<Vec<[u8; 4]>>>, String> {
                Ok(self.indexed(s, o)?.map(|v| v.into_iter().map(|f| f.palette).collect()))
            }
        }

        let r_whole_o = Region { source: "panel.pcx".into(), rect: [0, 0, 64, 48], keyed: false, mask: None, palette: None };
        let r_whole_k = Region { source: "panel.pcx".into(), rect: [0, 0, 64, 48], keyed: true, mask: None, palette: None };
        let r_sub_k = Region { source: "panel.pcx".into(), rect: [8, 6, 32, 24], keyed: true, mask: None, palette: None };
        let r_sub_o = Region { source: "panel.pcx".into(), rect: [24, 16, 32, 24], keyed: false, mask: None, palette: None };
        // Separate PCX with overlapping crops (no single covering region -> synthetic base).
        let r_ov1 = Region { source: "strip.pcx".into(), rect: [0, 0, 40, 24], keyed: true, mask: None, palette: None };
        let r_ov2 = Region { source: "strip.pcx".into(), rect: [16, 8, 40, 24], keyed: false, mask: None, palette: None };
        let elements = [
            Element::Image { region: r_whole_o.clone(), at: (0, 0), clip: [0, 0, 128, 96] },
            Element::Image { region: r_whole_k.clone(), at: (64, 0), clip: [0, 0, 128, 96] },
            Element::Image { region: r_sub_k.clone(), at: (4, 50), clip: [0, 0, 128, 96] },
            Element::Image { region: r_sub_o.clone(), at: (40, 50), clip: [0, 0, 128, 96] },
            Element::Image { region: r_ov1.clone(), at: (76, 50), clip: [0, 0, 128, 96] },
            Element::Image { region: r_ov2.clone(), at: (84, 62), clip: [0, 0, 128, 96] },
        ];
        let mut art = ScreenArt::default();
        art.add(&elements);

        // Compile via both TOML description and direct Addition; verify exact parity.
        let toml_text = art.description_with_backgrounds("transparent = [255]", "transparent = []", |_, _| String::new(), |_| Vec::new());
        let keyed_opts: toml::Table = toml::from_str("transparent = [255]").unwrap();
        let opaque_opts: toml::Table = toml::from_str("transparent = []").unwrap();
        let mut add = render_desc::Addition::default();
        art.addition_with_backgrounds(&mut add, &keyed_opts, &opaque_opts, |_, _| toml::Table::new(), |_| Vec::new());

        let base = render_desc::Description::parse("grid = { layout = \"orthogonal\", step = [1, 1] }").unwrap();
        let (mut c_toml, mut g_toml) = base.compile_growing(&IndexedUiLoader, 256, true).unwrap();
        let (mut c_add, mut g_add) = base.compile_growing(&IndexedUiLoader, 256, true).unwrap();
        let gr_toml = g_toml.grow(&c_toml, &toml_text, &IndexedUiLoader).unwrap();
        let gr_add = g_add.grow_addition_parallel(&c_add, add, &IndexedUiLoader).unwrap();
        c_toml.apply(&gr_toml);
        c_add.apply(&gr_add);
        assert_eq!(c_toml.sprite_names, c_add.sprite_names);
        assert_eq!(c_toml.atlas.sprites, c_add.atlas.sprites);
        assert_eq!(c_toml.atlas.index_pages, c_add.atlas.index_pages);

        // Verify zero pixel duplication: all 4 `panel.pcx` regions share the exact same index-page origin (plus sub-rect offset)!
        let s_wo = c_toml.atlas.sprites[c_toml.sprite(&region_sprite(&r_whole_o)).unwrap().0 as usize];
        let s_wk = c_toml.atlas.sprites[c_toml.sprite(&region_sprite(&r_whole_k)).unwrap().0 as usize];
        let s_sk = c_toml.atlas.sprites[c_toml.sprite(&region_sprite(&r_sub_k)).unwrap().0 as usize];
        let s_so = c_toml.atlas.sprites[c_toml.sprite(&region_sprite(&r_sub_o)).unwrap().0 as usize];
        assert_eq!((s_wk.page, s_wk.atlas_x, s_wk.atlas_y), (s_wo.page, s_wo.atlas_x, s_wo.atlas_y));
        assert_ne!(s_wk.palette, s_wo.palette);
        assert_eq!((s_sk.page, s_sk.atlas_x, s_sk.atlas_y), (s_wo.page, s_wo.atlas_x + 8, s_wo.atlas_y + 6));
        assert_eq!(s_sk.palette, s_wk.palette);
        assert_eq!((s_so.page, s_so.atlas_x, s_so.atlas_y), (s_wo.page, s_wo.atlas_x + 24, s_wo.atlas_y + 16));
        assert_eq!(s_so.palette, s_wo.palette);
        // Only 2 index blits total (one for `panel.pcx` 64x48, one for `strip.pcx` 56x32)!
        assert_eq!(gr_toml.atlas.blits.len(), 2, "expected 2 whole-image blits instead of 6 per-crop blits");

        // Compare rendered output pixel-for-pixel against an independent unaliased compilation (each region compiled alone).
        let render_scene = |compiled: &Compiled| {
            let mut world = compiled.world(1, 1, false, false);
            world.free = sprites(&elements, compiled, 0).into_iter().map(|s| tile_render::PlacedSprite {
                screen: s.screen,
                view: Some(0),
                after_pass: s.after_pass as usize,
                phase: s.phase,
                ticks_per_frame: s.ticks_per_frame,
                blend: tile_render::Blend::from_scale_den(s.scale_den, s.tint),
                clip: s.clip,
                palette: s.palette,
                ..tile_render::PlacedSprite::new(tile_render::SpriteSetId::from_raw(s.set), s.x, s.y)
            }).collect();
            tile_render::reference::render(&world, &compiled.atlas, &tile_render::Camera { cells: false, ..tile_render::Camera::new((128, 96)) }, 0, [9, 13, 19, 255])
        };
        let (mut c_solo, mut g_solo) = base.compile_growing(&IndexedUiLoader, 256, true).unwrap();
        for e in &elements {
            let mut one = ScreenArt::default();
            one.add(std::slice::from_ref(e));
            let t = one.description("transparent = [255]", "transparent = []", |_, _| String::new());
            let gr = g_solo.grow(&c_solo, &t, &IndexedUiLoader).unwrap();
            c_solo.apply(&gr);
        }
        assert_eq!(render_scene(&c_toml), render_scene(&c_solo), "aliased screen rendering must match unaliased bit-for-bit");
    }
}

#[cfg(test)]
#[path = "screen/background_tests.rs"]
mod background_tests;
