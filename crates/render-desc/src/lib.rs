//! Render descriptions: what a game's art files contain and how they are
//! drawn, written in TOML instead of hard-coded.
//!
//! A description is game agnostic. It names *images* (loaded by an
//! [`ImageLoader`] the game supplies, e.g. a PCX reader), slices them into
//! *sheets* of sprites, groups sprites into *sets* (one frame = static,
//! several = an animation), and declares the *layers* of the tile world. It
//! compiles into a `tile_render` atlas, sprite sets and layer table; a driver
//! then fills cells by set *name*, resolved once to numbers with
//! [`Compiled::value`].
//!
//! ```toml
//! [grid]
//! layout = "staggered"   # or "orthogonal"
//! step = [64, 32]
//!
//! [images.grassland]
//! source = "Art/Terrain/xtgc.pcx"
//! transparent = [255]            # loader-specific options are free-form
//!
//! [sheets.xtgc]
//! image = "grassland"
//! cell = [128, 64]               # sprite size
//! grid = [9, 9]                  # columns, rows; sprites "xtgc/0" .. "xtgc/80"
//! anchor = [0, 0]                # draw offset from the cell origin
//!
//! [sets."river/3"]
//! frames = ["mtnrivers/3"]       # sprite names; several = animation
//!
//! [[layers]]
//! name = "terrain"
//! sets = ["xtgc/*"]              # sets drawable on this layer; `*` expands
//! ```

mod fallback_font;

/// Embedded GPU outline face for viewer warnings and confirmations.
pub const FALLBACK_FONT: &str = "Viewer@fallback";

pub mod cache;
mod cancel;
mod fast_wire;
mod trim;

pub use cancel::{CANCELLED, StopWhen};

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasher, Hash, Hasher};

use serde::Deserialize;
use tile_render::{AtlasGrowth, AtlasOverlay, Blend, Blit, BlitPixels, ColorModel, Grid, IndexImage, LayerSpec, Layout, RgbaImage, Shelves, SpriteId, SpriteSetId, SpriteSets};

#[inline]
pub(crate) fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get()).min(16).max(1)
}

#[inline]
pub(crate) fn effective_threads(max_threads: usize) -> usize {
    if max_threads <= 1 { 1 } else { max_threads.min(default_threads()) }
}

/// Fast non-cryptographic word-chunked hasher for internal lookup maps
/// (sprite names, set names, texel keys, palette rows).
#[derive(Clone, Copy, Default)]
pub(crate) struct FastBuildHasher;

pub(crate) struct FastHasher(u64);

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;
    #[inline]
    fn build_hasher(&self) -> FastHasher {
        FastHasher(0)
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517C_C1B7_2722_0A95;
        let mut h = self.0;
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            let v = u64::from_ne_bytes(c.try_into().unwrap());
            h = (h.rotate_left(5) ^ v).wrapping_mul(K);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut tail = 0u64;
            for (i, &b) in rem.iter().enumerate() {
                tail |= u64::from(b) << (i * 8);
            }
            h = (h.rotate_left(5) ^ tail).wrapping_mul(K);
        }
        self.0 = h;
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
}

pub(crate) type FastMap<K, V> = HashMap<K, V, FastBuildHasher>;
pub(crate) type FastSet<T> = HashSet<T, FastBuildHasher>;

#[derive(Debug, thiserror::Error)]
pub enum DescError {
    #[error("TOML: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("image {name:?}: {message}")]
    Image { name: String, message: String },
    #[error("unknown {kind} {name:?}")]
    Unknown { kind: &'static str, name: String },
    #[error("sheet {sheet:?}: {message}")]
    Sheet { sheet: String, message: String },
    #[error(transparent)]
    Atlas(#[from] tile_render::atlas::AtlasError),
}

impl DescError {
    /// The render error this is (`render_errors`): its kind and the class of
    /// what failed (the image's or sheet's name without its number), for a
    /// context; the error's text holds the rest.
    pub fn render_error(&self) -> (render_errors::Kind, String) {
        use render_errors::{Kind, class_of};
        match self {
            DescError::Toml(_) => (Kind::ArtDescription, "its TOML".into()),
            DescError::Unknown { kind, .. } => (Kind::ArtDescription, format!("an unknown {kind}")),
            DescError::Image { name, .. } => (Kind::ArtImage, format!("image {}", class_of(name))),
            DescError::Sheet { sheet, .. } => (Kind::ArtSheet, format!("sheet {}", class_of(sheet))),
            DescError::Atlas(_) => (Kind::Atlas, "a sprite too large".into()),
        }
    }
}

/// Loads the images a description names. `options` are the image's TOML
/// keys other than `source`, for the loader to interpret.
pub trait ImageLoader {
    fn load(&self, source: &str, options: &toml::Table) -> Result<Vec<RgbaImage>, String>;

    /// The sizes of the frames [`ImageLoader::load`] gives, which a loader
    /// may tell without making the pixels (by default it makes them).
    fn sizes(&self, source: &str, options: &toml::Table) -> Result<Vec<(u32, u32)>, String> {
        Ok(self.load(source, options)?.iter().map(|f| (f.width, f.height)).collect())
    }

    /// The bytes of font file `source` (see [`Description::fonts`]).
    fn font(&self, source: &str) -> Result<Vec<u8>, String> {
        Err(format!("{source}: this loader has no fonts"))
    }

    /// What `source` (loaded with `options`) stands for right now, e.g. the
    /// files it and the files its options name resolve to among search
    /// folders that change: sheets (and indexed sprites' indices) are kept
    /// from one compile for the next ([`SheetCache`]) only while it is the
    /// same. By default the source itself.
    fn identity(&self, source: &str, _options: &toml::Table) -> String {
        source.to_owned()
    }

    /// The frames of `source` as palette indices, each with the colour every
    /// index is drawn in (see [`IndexedFrame`]), where the loader can tell
    /// the image so with these options: its pixels are a palette's indices
    /// and the options change only which colour an index stands for. `None`:
    /// not so (e.g. colours computed per pixel); [`ImageLoader::load`] then
    /// makes the image. Indexed sprites take a quarter of the memory, and
    /// sprites of the same pixels in other colours share theirs.
    fn indexed(&self, _source: &str, _options: &toml::Table) -> Result<Option<Vec<IndexedFrame>>, String> {
        Ok(None)
    }

    /// Zero-copy counterpart of [`ImageLoader::indexed`] allowing loaders backed
    /// by immutable frame caches to share `Arc<IndexImage>` buffers directly
    /// without copying pixel bytes for body/shadow/smoke sheets.
    fn indexed_shared(&self, source: &str, options: &toml::Table) -> Result<Option<Vec<SharedIndexedFrame>>, String> {
        Ok(self.indexed(source, options)?.map(|frames| {
            frames
                .into_iter()
                .map(|f| SharedIndexedFrame {
                    pixels: std::sync::Arc::new(f.pixels),
                    palette: f.palette,
                })
                .collect()
        }))
    }

    /// Optional fast path returning only the palettes of an indexed source under
    /// `options` (for example `blank_loader`), avoiding a full pixel re-decode
    /// when `sample_from = "box"` inspects the same indexed frames with different
    /// transparency rules. `None` falls back to loading frames normally.
    fn indexed_palettes(&self, _source: &str, _options: &toml::Table) -> Result<Option<Vec<Vec<[u8; 4]>>>, String> {
        Ok(None)
    }

    /// The colours of palette `source` (see [`Description::palettes`]): up to
    /// 256 RGBA8 entries, as the loader would draw an image's pixels of
    /// those colours (the same colour reduction).
    fn palette(&self, source: &str, _options: &toml::Table) -> Result<Vec<[u8; 4]>, String> {
        Err(format!("{source}: this loader has no palettes"))
    }
}

/// One frame of an indexed image (see [`ImageLoader::indexed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedFrame {
    /// Palette indices; they must not depend on the load's options.
    pub pixels: IndexImage,
    /// The colour each index is drawn in, as [`ImageLoader::load`] would
    /// draw it with the same options (transparent and translucent ones too).
    pub palette: Vec<[u8; 4]>,
}

/// Zero-copy shared-buffer frame for [`ImageLoader::indexed_shared`].
#[derive(Clone, Debug)]
pub struct SharedIndexedFrame {
    pub pixels: std::sync::Arc<IndexImage>,
    pub palette: Vec<[u8; 4]>,
}

/// An image's frames as loaded: colours, or palette indices with each
/// frame's own palette row (frames of one palette sharing it).
#[derive(Clone)]
enum Frames {
    Rgba(std::sync::Arc<Vec<std::sync::Arc<RgbaImage>>>),
    Indexed { frames: std::sync::Arc<Vec<std::sync::Arc<IndexImage>>>, rows: Vec<std::sync::Arc<Vec<u32>>> },
}

impl Frames {
    fn len(&self) -> usize {
        match self {
            Frames::Rgba(f) => f.len(),
            Frames::Indexed { frames, .. } => frames.len(),
        }
    }

    fn size(&self, frame: usize) -> (u32, u32) {
        match self {
            Frames::Rgba(f) => (f[frame].width, f[frame].height),
            Frames::Indexed { frames, .. } => (frames[frame].width, frames[frame].height),
        }
    }

    /// The colour of pixel (`x`, `y`) of `frame`.
    fn pixel(&self, frame: usize, x: u32, y: u32) -> [u8; 4] {
        match self {
            Frames::Rgba(f) => f[frame].get(x, y),
            Frames::Indexed { frames, rows } => {
                let idx = frames[frame].get(x, y) as usize;
                rows[frame].get(idx).copied().unwrap_or(0).to_le_bytes()
            }
        }
    }
}

/// The sprites of one sheet as compiled (named by the compile: the same
/// art may be another sheet's next time).
struct Sliced {
    sprites: Vec<SlicedSprite>,
    /// How many cells the sheet has (`only` may leave some out).
    cells: u32,
}

/// Where an indexed sprite's indices come from: image source, frame, and
/// the cell (x, y, width, height). Sprites of the same pixels share them in
/// the atlas, whatever their colours (e.g. a unit's body and its shadow).
type TexelKey = (std::sync::Arc<str>, usize, [u32; 4], Option<AlphaTexels>);

/// A source-alpha edit changes the stored indices even when the source
/// crop stays the same. Its replacement index also depends on the palette.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AlphaTexels {
    keep: bool,
    rects: Vec<[u32; 4]>,
    transparent: u8,
}

#[derive(Clone, Copy)]
struct SourceAlphaMask<'a> {
    keep: bool,
    rects: &'a [[u32; 4]],
}

impl SourceAlphaMask<'_> {
    fn retains(self, x: u32, y: u32) -> bool {
        let inside = self.rects.iter().any(|&[rx, ry, w, h]| x >= rx && y >= ry && x - rx < w && y - ry < h);
        inside == self.keep
    }

    fn rgba(self, mut image: RgbaImage) -> RgbaImage {
        for y in 0..image.height {
            for x in 0..image.width {
                if !self.retains(x, y) {
                    image.pixels[(y * image.width + x) as usize][3] = 0;
                }
            }
        }
        image
    }

    fn indexed(self, image: std::sync::Arc<IndexImage>, row: std::sync::Arc<Vec<u32>>, mut key: TexelKey, remap: u32, shared: &mut SharedTexels) -> Result<Cut, String> {
        // An index inside the remapped range can become opaque through a
        // named palette, including when its own palette entry is clear.
        let remapped = |i: usize| i as u32 >= (remap & 0xFFFF) && (i as u32) < (remap >> 16);
        let mut used = [false; 256];
        let mut drops_pixels = false;
        for y in 0..image.height {
            for x in 0..image.width {
                if self.retains(x, y) {
                    used[image.get(x, y) as usize] = true;
                } else {
                    drops_pixels = true;
                }
            }
        }
        if !drops_pixels {
            return Ok(Cut::Indexed { image, row, key });
        }
        let transparent = (0..256).find(|&i| !remapped(i) && row[i] >> 24 == 0)
            .or_else(|| (0..256).find(|&i| !remapped(i) && !used[i]));
        let Some(transparent) = transparent else {
            if (remap & 0xFFFF) < (remap >> 16) {
                return Err("source alpha mask has no safe transparent index outside its remapped palette range (indexed = false)".into());
            }
            // All indices are still used. Converting this cell preserves
            // every retained colour and alpha without changing its palette.
            return Ok(Cut::Rgba(self.rgba(RgbaImage::from_fn(image.width, image.height, |x, y| row[image.get(x, y) as usize].to_le_bytes()))));
        };
        key.3 = Some(AlphaTexels { keep: self.keep, rects: self.rects.to_vec(), transparent: transparent as u8 });
        let masked = shared.entry(key.clone()).or_insert_with(|| {
            std::sync::Arc::new(IndexImage::from_fn(image.width, image.height, |x, y| if self.retains(x, y) { image.get(x, y) } else { transparent as u8 }))
        }).clone();
        let row = if row[transparent] >> 24 == 0 {
            row
        } else {
            let mut masked_row = (*row).clone();
            masked_row[transparent] &= 0x00FF_FFFF;
            std::sync::Arc::new(masked_row)
        };
        Ok(Cut::Indexed { image: masked, row, key })
    }
}

/// The indices of every indexed sprite sliced, by where they come from:
/// sprites of the same pixels (a unit's body, its shadow, an army's banner
/// art) hold one copy, across compiles too (see `SheetCache`).
type SharedTexels = FastMap<TexelKey, std::sync::Arc<IndexImage>>;

/// A sprite's pixels as sliced.
enum Cut {
    Rgba(RgbaImage),
    /// Zero-copy sub-rectangle of a shared RGBA image (e.g. font sheet glyphs
    /// or unmasked screen regions).
    RgbaSlice { image: std::sync::Arc<RgbaImage>, x: u32, y: u32, w: u32, h: u32 },
    /// Palette indices, the colours of its own palette row (entry `i` of
    /// `row` for index `i`) and where the indices come from.
    Indexed { image: std::sync::Arc<IndexImage>, row: std::sync::Arc<Vec<u32>>, key: TexelKey },
}

enum PendingPixels {
    RgbaOwned(RgbaImage),
    RgbaSlice { image: std::sync::Arc<RgbaImage>, sx: u32, sy: u32, w: u32, h: u32 },
    IndexArc(std::sync::Arc<IndexImage>),
}

impl PendingPixels {
    fn dims(&self) -> (bool, u32, u32) {
        match self {
            Self::RgbaOwned(i) => (true, i.width, i.height),
            Self::RgbaSlice { w, h, .. } => (true, *w, *h),
            Self::IndexArc(i) => (false, i.width, i.height),
        }
    }
}

struct PendingBlit {
    page: u32,
    x: u32,
    y: u32,
    pixels: PendingPixels,
}

struct SlicedSprite {
    /// The cell's index in the sheet.
    index: u32,
    /// The pixels, if compiled with them.
    image: Option<Cut>,
    size: (u32, u32),
    anchor: (i32, i32),
    /// What a view showing the world smaller samples (x, y, width, height;
    /// see `tile_render_shared::SpriteDesc::box_x`): the whole sprite, or
    /// its box (`sample_from = "box"`, known with the pixels only).
    sample_box: [u32; 4],
    /// Source-image coordinates used to anchor background-only dithering.
    sample_origin: [u32; 2],
    /// The cell drawn instead there (`scaled_origin`): its pixels (with
    /// the pixels) and sample box.
    scaled: Option<(Option<Cut>, [u32; 4])>,
}

/// The sheets of the last [`Description::compile_cached`], by what makes
/// them, so that the next compile of a description that has them too (e.g.
/// one that grew) only loads and slices the new ones. Holds the sprites'
/// pixels (indexed ones one byte a pixel): about the atlas's size.
#[derive(Default)]
pub struct SheetCache {
    sheets: Option<HashMap<String, std::sync::Arc<Sliced>>>,
}

impl SheetCache {
    /// An empty cache (also for statics).
    pub const fn new() -> Self {
        Self { sheets: None }
    }

    /// How many sheets it holds.
    pub fn len(&self) -> usize {
        self.sheets.as_ref().map_or(0, HashMap::len)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Places a compile's sprites: with their pixels into an atlas (a whole
/// compile) or as blits of a growth (indexed sprites of the same pixels
/// sharing them, own palette rows of the same colours shared), or (without
/// pixels) their sizes only.
struct Placer<'a> {
    pixels: bool,
    page_size: u32,
    target: Target,
    /// The id of the first sprite placed (a growth: after those before).
    first: u32,
    /// Existing texel map referenced during a growth (never cloned on grow).
    base_texels: Option<&'a FastMap<TexelKey, SpriteId>>,
    /// Newly added indexed pixel keys (delta during a growth, full map on whole).
    texels: FastMap<TexelKey, SpriteId>,
    /// Palette rows: those of the table before (a growth), the rows this
    /// compile adds (a whole compile: row 0, then one per distinct
    /// colouring), and each colouring's row.
    row_base: u32,
    own: Vec<u32>,
    base_rows: Option<&'a FastMap<std::sync::Arc<Vec<u32>>, u32>>,
    rows: FastMap<std::sync::Arc<Vec<u32>>, u32>,
    /// Last resolved palette row keyed by `Arc::as_ptr(row)` so consecutive
    /// frames sharing one palette skip hashing 1 KiB per sprite.
    last_row: Option<(usize, u32)>,
    /// Sprite ids whose source art could not be placed, even though their
    /// transparent placeholders retain the normal numeric ids.
    unavailable: BTreeSet<u32>,
}

/// Where a [`Placer`] puts sprites.
enum Target {
    /// With pixels (whole compile, overlay, or growth): shelf allocators,
    /// deferred pixel blits, and placed sprite descriptors.
    Pixels { rgba: Shelves, index: Shelves, blits: Vec<PendingBlit>, sprites: Vec<tile_render_shared::SpriteDesc> },
    /// Without pixels: the sprites' sizes and anchors.
    Sizes(Vec<tile_render_shared::SpriteDesc>),
}

impl<'a> Placer<'a> {
    fn new(page_size: u32, pixels: bool) -> Placer<'static> {
        Self::starting_at(page_size, pixels, 0, 0)
    }

    fn starting_at(page_size: u32, pixels: bool, base_rgba_pages: u32, base_index_pages: u32) -> Placer<'static> {
        Placer {
            pixels,
            page_size,
            target: if pixels {
                Target::Pixels {
                    rgba: Shelves::starting_at_page(page_size, base_rgba_pages),
                    index: Shelves::starting_at_page(page_size, base_index_pages),
                    blits: Vec::new(),
                    sprites: Vec::new(),
                }
            } else {
                Target::Sizes(Vec::new())
            },
            first: 0,
            base_texels: None,
            texels: FastMap::default(),
            row_base: 0,
            own: tile_render::atlas::no_palettes(),
            base_rows: None,
            rows: FastMap::default(),
            last_row: None,
            unavailable: BTreeSet::new(),
        }
    }

    /// A delta-only placer for a growth of `growing`'s art, borrowing existing
    /// lookup maps instead of cloning them on every growth.
    fn growing(growing: &'a Growing, first: u32, rows: u32) -> Self {
        Self {
            pixels: growing.pixels,
            page_size: growing.page_size,
            target: if growing.pixels {
                Target::Pixels { rgba: growing.shelves.0.clone(), index: growing.shelves.1.clone(), blits: Vec::new(), sprites: Vec::new() }
            } else {
                Target::Sizes(Vec::new())
            },
            first,
            base_texels: Some(&growing.texels),
            texels: FastMap::default(),
            row_base: rows,
            own: Vec::new(),
            base_rows: Some(&growing.rows),
            rows: FastMap::default(),
            last_row: None,
            unavailable: BTreeSet::new(),
        }
    }

    /// Whether this sprite's art was replaced by a placeholder, including
    /// sprites from the earlier compilation that a growth refers to.
    fn unavailable(&self, id: SpriteId, known: Option<&Compiled>) -> bool {
        self.unavailable.contains(&id.0) || known.is_some_and(|compiled| compiled.unavailable.contains(&id.0))
    }

    /// The sprites placed by this placer.
    fn placed(&self) -> &[tile_render_shared::SpriteDesc] {
        match &self.target {
            Target::Pixels { sprites, .. } | Target::Sizes(sprites) => sprites,
        }
    }

    /// Sprite `id`, placed by this placer or (`known`) before.
    fn sprite(&self, id: SpriteId, known: Option<&Compiled>) -> Option<tile_render_shared::SpriteDesc> {
        if id.0 < self.first {
            return known.and_then(|k| k.atlas.sprites.get(id.0 as usize)).copied();
        }
        match &self.target {
            Target::Pixels { sprites, .. } | Target::Sizes(sprites) => sprites.get((id.0 - self.first) as usize).copied(),
        }
    }

    fn sprite_mut(&mut self, id: SpriteId) -> &mut tile_render_shared::SpriteDesc {
        match &mut self.target {
            Target::Pixels { sprites, .. } | Target::Sizes(sprites) => &mut sprites[(id.0 - self.first) as usize],
        }
    }

    fn push(&mut self, desc: tile_render_shared::SpriteDesc) -> SpriteId {
        match &mut self.target {
            Target::Pixels { sprites, .. } | Target::Sizes(sprites) => {
                sprites.push(desc);
                SpriteId(self.first + sprites.len() as u32 - 1)
            }
        }
    }

    /// A sprite of pixels placed before (part of another sprite's, `desc`
    /// says where).
    fn alias(&mut self, desc: tile_render_shared::SpriteDesc) -> SpriteId {
        self.push(desc)
    }

    /// Interns an indexed sprite's own palette row (256 `u32` entries),
    /// returning its global row index.
    fn intern_palette_row(&mut self, row: &std::sync::Arc<Vec<u32>>) -> u32 {
        let row_ptr = std::sync::Arc::as_ptr(row) as usize;
        if let Some((ptr, r)) = self.last_row && ptr == row_ptr {
            return r;
        }
        let r = match self.rows.get(row).or_else(|| self.base_rows.and_then(|b| b.get(row))) {
            Some(&r) => r,
            None => {
                let r = self.row_base + (self.own.len() / tile_render_shared::PALETTE_SIZE as usize) as u32;
                self.own.extend_from_slice(row);
                self.rows.insert(row.clone(), r);
                r
            }
        };
        self.last_row = Some((row_ptr, r));
        r
    }

    /// Adds sprite `name` (`cut`: its pixels, `None` without pixels),
    /// drawn with `scaling` from `sample_box` by views showing the world
    /// smaller; an indexed one with its indices in `remap` remapped.
    /// `known`: the art a growth is appended to. A sprite larger than the
    /// pages is left out (logged): it keeps its id but is a clear 1×1
    /// pixel, the same with or without the pixels, so that one such sprite
    /// does not cost all the others.
    #[allow(clippy::too_many_arguments)]
    fn add(&mut self, name: &str, cut: Option<&Cut>, (w, h): (u32, u32), anchor: (i32, i32), scaling: u32, sample_box: [u32; 4], remap: u32, known: Option<&Compiled>) -> Result<SpriteId, DescError> {
        if w > self.page_size || h > self.page_size {
            log::warn!("sprite {name} of {w}×{h} does not fit an atlas page of {0}×{0}: left out", self.page_size);
            render_errors::report(render_errors::Kind::Atlas, &format!("sprite {} too large, left out", render_errors::class_of(name)), format_args!("sprite {name} of {w}×{h} does not fit an atlas page of {0}×{0}", self.page_size));
            let blank = cut.map(|_| Cut::Rgba(RgbaImage::new(1, 1)));
            let id = self.add(name, blank.as_ref(), (1, 1), anchor, scaling, [0, 0, 1, 1], 0, known)?;
            self.unavailable.insert(id.0);
            return Ok(id);
        }
        let id = match cut {
            None => {
                if w > self.page_size || h > self.page_size {
                    return Err(tile_render::atlas::AtlasError::TooLarge(w, h, self.page_size).into());
                }
                self.push(tile_render_shared::SpriteDesc { width: w, height: h, anchor_x: anchor.0, anchor_y: anchor.1, ..Default::default() })
            }
            Some(Cut::Rgba(image)) => match &mut self.target {
                Target::Pixels { rgba, blits, .. } => {
                    let at = rgba.place(image.width, image.height)?;
                    blits.push(PendingBlit { page: at.0, x: at.1, y: at.2, pixels: PendingPixels::RgbaOwned(image.clone()) });
                    self.push(tile_render::atlas::sprite_at(at, (image.width, image.height), anchor))
                }
                Target::Sizes(_) => unreachable!("pixels without pixels"),
            },
            Some(Cut::RgbaSlice { image, x, y, w, h }) => match &mut self.target {
                Target::Pixels { rgba, blits, .. } => {
                    let at = rgba.place(*w, *h)?;
                    blits.push(PendingBlit {
                        page: at.0,
                        x: at.1,
                        y: at.2,
                        pixels: PendingPixels::RgbaSlice { image: image.clone(), sx: *x, sy: *y, w: *w, h: *h },
                    });
                    self.push(tile_render::atlas::sprite_at(at, (*w, *h), anchor))
                }
                Target::Sizes(_) => unreachable!("pixels without pixels"),
            },
            Some(Cut::Indexed { image, row, key }) => {
                let own = self.intern_palette_row(row);
                let shared = self.texels.get(key).or_else(|| self.base_texels.and_then(|b| b.get(key))).and_then(|&first| self.sprite(first, known));
                let id = match (shared, &mut self.target) {
                    (Some(s), _) => {
                        let desc = tile_render::atlas::sprite_at((s.page, s.atlas_x, s.atlas_y), (s.width, s.height), anchor);
                        self.alias(desc)
                    }
                    (None, Target::Pixels { index, blits, .. }) => {
                        let at = index.place(image.width, image.height)?;
                        blits.push(PendingBlit { page: at.0, x: at.1, y: at.2, pixels: PendingPixels::IndexArc(image.clone()) });
                        let id = self.push(tile_render::atlas::sprite_at(at, (image.width, image.height), anchor));
                        self.texels.insert(key.clone(), id);
                        id
                    }
                    (None, Target::Sizes(_)) => unreachable!("pixels without pixels"),
                };
                let s = self.sprite_mut(id);
                (s.palette, s.remap) = (own, remap);
                id
            }
        };
        let desc = self.sprite_mut(id);
        (desc.scaling, desc.box_x, desc.box_y, desc.box_w, desc.box_h) = (scaling, sample_box[0], sample_box[1], sample_box[2], sample_box[3]);
        Ok(id)
    }
}

/// The parsed TOML.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Description {
    pub grid: GridDesc,
    /// Options passed to the loader for every image (an image's own keys
    /// override them).
    #[serde(default)]
    pub loader: toml::Table,
    /// Options for the load that finds a sprite's box when its sheet says
    /// `sample_from = "box"` (see [`SampleFrom`]; only that load, made once
    /// at compile time, decides the boxes): they override `loader`
    /// and the image's own, and the pixels the loader then makes transparent
    /// (alpha 0) are the blank ones. A game's sprite format can call fewer
    /// pixels blank than its renderer draws transparent.
    #[serde(default)]
    pub blank_loader: toml::Table,
    #[serde(default)]
    pub images: BTreeMap<String, ImageDesc>,
    #[serde(default)]
    pub sheets: BTreeMap<String, SheetDesc>,
    /// Compact multi-glyph bitmap font sheets expanding to individual glyph
    /// sheets (plus optional underline solids) without hundreds of TOML tables.
    #[serde(default)]
    pub font_sheets: BTreeMap<String, FontSheetDesc>,
    #[serde(default)]
    pub sets: BTreeMap<String, SetDesc>,
    #[serde(default)]
    pub layers: Vec<LayerDesc>,
    /// Font faces text is drawn with from outlines (`tile_render::OutlineGlyph`),
    /// by name: `[fonts."Sans"] source = "sans.ttf"`, loaded with
    /// [`ImageLoader::font`]. A face that does not load is left out (logged):
    /// its text is then not drawn from outlines.
    #[serde(default)]
    pub fonts: BTreeMap<String, FontDesc>,
    /// The largest sprite art grown onto this description may bring (e.g.
    /// a picture of a whole screen), if larger than its own sheets': its
    /// atlas pages are made for it from the start ([`Description::largest_sprite`]),
    /// as pages do not grow.
    #[serde(default)]
    pub largest: u32,
    /// Named palettes (see [`PaletteDesc`]): rows an indexed image's
    /// remapped indices (`remap = [lo, hi]`) are drawn through, picked per
    /// draw: by a layer with `palettes = true` ([`Compiled::value_in`]) or a
    /// free sprite ([`Compiled::palette`]). One copy of the art for every
    /// colouring (e.g. a unit in each nation's colours). Images are indexed
    /// (one byte a pixel, their own palette a row) wherever the loader can
    /// load them so ([`ImageLoader::indexed`]; `indexed = false` asks for
    /// colours).
    #[serde(default)]
    pub palettes: BTreeMap<String, PaletteDesc>,
}

/// A palette row: the colours of `source` (loaded by
/// [`ImageLoader::palette`], with the image options of `loader`), or those of
/// palette `base`; then `copy` entries `[palette, from, to, count]`: `count`
/// entries of another palette from `from` on, written from `to` on.
/// `variants` as for images.
#[derive(Clone, Debug, Deserialize)]
pub struct PaletteDesc {
    pub source: Option<String>,
    pub base: Option<String>,
    #[serde(default)]
    pub copy: Vec<(String, u32, u32, u32)>,
    /// Everything else, for the loader.
    #[serde(flatten)]
    pub options: toml::Table,
}

/// A font face (see [`Description::fonts`]).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FontDesc {
    /// The font file, as the loader finds it.
    pub source: String,
    /// The face in a font collection.
    #[serde(default)]
    pub index: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GridDesc {
    pub layout: LayoutDesc,
    pub step: [u32; 2],
    /// Compose in channels of this many bits (4..=7), e.g. 5 for a game
    /// with an RGB555 frame buffer; see `tile_render::ColorModel`.
    #[serde(default)]
    pub color_bits: Option<u32>,
}

#[derive(Copy, Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LayoutDesc {
    Orthogonal,
    Staggered,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ImageDesc {
    pub source: String,
    /// Everything else, for the loader — except `blank = { ... }`: loader
    /// options for the load that finds sprite boxes (see
    /// [`Description::blank_loader`]), over that table's, for an image the
    /// game's sprite format treats differently (e.g. one whose palette
    /// entries 0 and 1 it clears first).
    #[serde(flatten)]
    pub options: toml::Table,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SheetDesc {
    /// The image the sprites are cut from…
    #[serde(default)]
    pub image: String,
    /// …or a sprite compiled before (of a sheet of an image, or of an
    /// earlier description this one is appended to, see [`Growing`]): the
    /// sprites are then parts of its pixels in the atlas, which they share
    /// (no pixels of their own), e.g. regions of a whole picture.
    pub sprite: Option<String>,
    /// Optional alternative palette source image for an indexed alias sheet
    /// (`sprite = Some(...)`): attaches that image's own palette row while
    /// sharing the base sprite's indexed texels with zero pixel duplication.
    #[serde(default)]
    pub palette_image: Option<String>,
    /// Which of the image's frames (multi-frame sources, e.g. animations).
    #[serde(default)]
    pub frame: usize,
    /// Size of one sprite.
    pub cell: [u32; 2],
    /// Columns × rows of sprites (default: as many as fit).
    pub grid: Option<[u32; 2]>,
    /// Pixel position of sprite (0, 0) in the image.
    #[serde(default)]
    pub origin: [u32; 2],
    /// Where sprite (0, 0) is for a view showing the world smaller
    /// (`tile_render::Camera::downscale`): for art the game keeps in a
    /// second place for its zoomed-out view. Those cells go into the atlas
    /// too, as each sprite's `downscaled` twin.
    pub scaled_origin: Option<[u32; 2]>,
    /// Gap between sprites.
    #[serde(default)]
    pub spacing: [u32; 2],
    /// Where the sprite's top-left goes relative to the cell origin.
    #[serde(default)]
    pub anchor: [i32; 2],
    /// Each sprite's anchor marked in the image next to its cell, as games
    /// mark a mouse cursor's hot spot: a pixel of this colour (RGB, each
    /// channel within 8) in the row just above the cell is the hot spot's
    /// x, one in the column just left of it its y; the sprite's anchor is
    /// minus that offset (`anchor` where a cell has no marks).
    pub anchor_marks: Option<[u8; 3]>,
    /// Only these sprite indices (default: all).
    pub only: Option<Vec<u32>>,
    /// Name sprites `"{group}/{first_index + i}"` instead of
    /// `"{sheet}/{i}"`, so that several files form one numbered collection
    /// (e.g. a game's sprite array spanning nine sheets).
    pub group: Option<String>,
    #[serde(default)]
    pub first_index: u32,
    /// Index step between consecutive sprites of the sheet (2 interleaves
    /// two sheets into one collection).
    #[serde(default = "one")]
    pub index_stride: u32,
    /// Where a view showing the world `n` times smaller
    /// (`tile_render::Camera::downscale`, a game's zoomed-out view) samples
    /// the sprites: every `n`-th pixel of every `n`-th row (nearest
    /// neighbour) from there, from the same art.
    #[serde(default)]
    pub sample_from: SampleFrom,
    /// How such a view draws them.
    #[serde(default)]
    pub scaling: SheetScaling,
    /// Explicit pure UI background role. Ordinary art, controls and text
    /// retain nearest sampling. Does not apply to world-space draws.
    #[serde(default)]
    pub sampling: Sampling,
    /// Preserve source alpha only inside the union of these `[x, y, width,
    /// height]` rectangles, relative to each original, unresized cell.
    /// Elsewhere alpha becomes zero. Applied before outline and resize.
    /// Mutually exclusive with `alpha_clear`; requires cell sampling and an
    /// image source, rather than a sheet aliasing an existing sprite.
    pub alpha_keep: Option<Vec<[u32; 4]>>,
    /// Clear source alpha inside these cell-relative rectangles, preserving
    /// it elsewhere. Complements `alpha_keep` without changing geometry,
    /// retained pixel alpha, or the original source sampling coordinates.
    pub alpha_clear: Option<Vec<[u32; 4]>>,
    /// Each sprite replaced by a band `width` pixels wide just outside its
    /// art, in `color` (a ring around a ring); the sprite grows by `width` on
    /// every side, its anchor moves accordingly.
    pub outline: Option<OutlineDesc>,
    /// Each cell resampled to this size, nearest pixel (e.g. a game's icon
    /// fitted into a smaller picture); after `outline`. A resized or
    /// outlined cell of an indexed image is cut in colours.
    pub resize: Option<[u32; 2]>,
    /// Explicit source increments for a legacy16.16 nearest sampler.
    /// Used only with `resize`; each output pixel samples floor(i*step/65536)
    /// from the original cell rather than inferring scale from its final size.
    pub resize_step: Option<[u32; 2]>,
    /// Initial source position for `resize_step`, in 16.16 units.
    #[serde(default)]
    pub resize_offset: [u32; 2],
    /// See [`Description::parse`].
    pub variants: Option<Vec<i64>>,
    /// Cut every frame of the image (`frame` aside), one after the other:
    /// sprite `f·n + i` is cell `i` of frame `f` (`n` cells a frame).
    #[serde(default)]
    pub all_frames: bool,
}

impl Default for SheetDesc {
    fn default() -> Self {
        Self {
            image: String::new(),
            sprite: None,
            palette_image: None,
            frame: 0,
            cell: [0, 0],
            grid: None,
            origin: [0, 0],
            scaled_origin: None,
            spacing: [0, 0],
            anchor: [0, 0],
            anchor_marks: None,
            only: None,
            group: None,
            first_index: 0,
            index_stride: 1,
            sample_from: SampleFrom::default(),
            scaling: SheetScaling::default(),
            sampling: Sampling::default(),
            alpha_keep: None,
            alpha_clear: None,
            outline: None,
            resize: None,
            resize_step: None,
            resize_offset: [0, 0],
            variants: None,
            all_frames: false,
        }
    }
}

impl SheetDesc {
    fn alpha_mask(&self) -> Option<SourceAlphaMask<'_>> {
        self.alpha_keep.as_deref().map(|rects| SourceAlphaMask { keep: true, rects })
            .or_else(|| self.alpha_clear.as_deref().map(|rects| SourceAlphaMask { keep: false, rects }))
    }

    fn validate_alpha_mask(&self) -> Result<(), String> {
        if self.alpha_keep.is_some() && self.alpha_clear.is_some() {
            return Err("alpha_keep and alpha_clear are mutually exclusive".into());
        }
        let Some(mask) = self.alpha_mask() else { return Ok(()) };
        if self.sample_from == SampleFrom::Box {
            // Complementary masks must share an unchanged sampling grid.
            // Finding separate opaque boxes would change their phase.
            return Err("source alpha masks require sample_from = 'cell'".into());
        }
        if self.sprite.is_some() {
            return Err("source alpha masks require an image source, not sprite parts".into());
        }
        let [cw, ch] = self.cell;
        for &[x, y, w, h] in mask.rects {
            if w == 0 || h == 0 || u64::from(x) + u64::from(w) > u64::from(cw) || u64::from(y) + u64::from(h) > u64::from(ch) {
                return Err(format!("source alpha rectangle [{x}, {y}, {w}, {h}] is empty or outside its {cw}×{ch} cell"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OutlineDesc {
    pub width: u32,
    pub color: [u8; 4],
    /// Smooth coverage mask in all four channels, for a tinted band.
    #[serde(default)]
    pub smooth: bool,
}

/// Compact bitmap font sheet declaration: one image plus a list of glyphs
/// instead of hundreds of separate `[sheets.*]` tables.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FontSheetDesc {
    pub image: String,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub scaling: SheetScaling,
    #[serde(default)]
    pub sampling: Sampling,
    /// Per-glyph entries `[index, x, y, width, height, anchor_x, anchor_y]`.
    pub glyphs: Vec<[i32; 7]>,
}

/// One frame of a set: a sprite name, or `{ sheet, index }`-style shorthand
/// `"sheet/index"`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetDesc {
    pub frames: Vec<String>,
    /// Blend when drawn as a free sprite (layers have their own).
    #[serde(default)]
    pub blend: BlendDesc,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerDesc {
    pub name: String,
    /// Set names drawable on this layer; a value is an index into this list
    /// after expansion. `"sheet/*"` expands to every sprite of a sheet as a
    /// single-frame set named `"sheet/i"`; `"prefix*"` matches named sets.
    pub sets: Vec<String>,
    #[serde(default)]
    pub offset: [i32; 2],
    /// Clock ticks per animation frame; 0: a cell shows the frame its phase
    /// says, whatever the clock.
    #[serde(default = "one")]
    pub ticks_per_frame: u32,
    /// Non-zero: the layer's animations run on the renderer's own clock, a
    /// frame every this many milliseconds from the cell's phase on, whatever
    /// the driver sends (`tile_render_shared::HOST_CLOCK`); replaces
    /// `ticks_per_frame`.
    #[serde(default)]
    pub viewer_ms_per_frame: u32,
    #[serde(default)]
    pub per_cell_phase: bool,
    /// Cells carry a pixel offset each (`TileWorld::set_offset`).
    #[serde(default)]
    pub per_cell_offset: bool,
    /// The pass sweeps rows right to left (all layers of a pass must agree).
    #[serde(default)]
    pub descending: bool,
    #[serde(default)]
    pub hidden: bool,
    /// Render pass; layers must be listed in pass order. Each pass sweeps all
    /// visible cells before the next one starts.
    #[serde(default)]
    pub pass: u32,
    /// Point (relative to the cell origin) a camera cull rectangle is
    /// tested against.
    #[serde(default)]
    pub cull_offset: [i32; 2],
    /// How the layer combines with what is below; all layers of a pass
    /// must agree.
    #[serde(default)]
    pub blend: BlendDesc,
    /// Values also pick the named palette the layer's indexed sprites'
    /// remapped indices are drawn through (see [`Compiled::value_in`]).
    #[serde(default)]
    pub palettes: bool,
    /// Visibility category bit for per-camera clean-map filtering. Zero is
    /// always visible. The value is a bit mask so a layer may belong to more
    /// than one category.
    #[serde(default)]
    pub category: u32,
}

/// `blend = "alpha"` (default) or `blend = { scale = 16 }` (the
/// denominator), see `tile_render::Blend`.
#[derive(Copy, Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum BlendDesc {
    #[default]
    Alpha,
    Scale(u32),
}

/// Sources made without the loader (full colour).
const GENERATED: [&str; 11] = ["solid:", "line:", "arrow:", "gilded_arrow:", "marker_shadow:", "crosshair:", "panes:", "pointer:", "rects:", "glyphs:", "hourglass:"];

/// The characters of a [`glyphs`] image, one cell each, in this order.
pub const GLYPHS: &str = " 0123456789.%fpsmkingartCPUGbuld/~";

/// The rows of each of [`GLYPHS`] in 5 × 7 pixels (bit 4 the left column).
const GLYPH_ROWS: [[u8; 7]; 34] = [
    [0; 7],
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
    [0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110],
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
    [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
    [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
    [0b11000, 0b11001, 0b00010, 0b00100, 0b01000, 0b10011, 0b00011],
    [0b00110, 0b01001, 0b01000, 0b11100, 0b01000, 0b01000, 0b01000],
    [0b00000, 0b00000, 0b11110, 0b10001, 0b11110, 0b10000, 0b10000],
    [0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110],
    [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10001, 0b10001],
    [0b10000, 0b10000, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010],
    [0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b00000, 0b00000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
    [0b00000, 0b00000, 0b01111, 0b10001, 0b01111, 0b00001, 0b01110],
    [0b00000, 0b00000, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111],
    [0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000],
    [0b01000, 0b01000, 0b11100, 0b01000, 0b01000, 0b01001, 0b00110],
    [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110], // C
    [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000], // P
    [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110], // U
    [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110], // G
    [0b10000, 0b10000, 0b10110, 0b11001, 0b10001, 0b10001, 0b11110], // b
    [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b10011, 0b01101], // u
    [0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110], // l
    [0b00001, 0b00001, 0b01101, 0b10011, 0b10001, 0b10001, 0b01111], // d
    [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000], // /
    [0b00000, 0b00000, 0b01001, 0b10110, 0b00000, 0b00000, 0b00000], // ~

];

/// The cell of each glyph of a [`glyphs`] image at scale `n`: a 5 × 7 glyph
/// with a column to its right and a row above and below it, every pixel
/// `n × n`.
pub fn glyph_cell(n: u32) -> (u32, u32) {
    (6 * n, 9 * n)
}

/// `source = "glyphs:R,G,B,A:R,G,B,A:N"`: the characters of [`GLYPHS`] side
/// by side, each in a cell of [`glyph_cell`]`(N)` (1..=8), drawn in the
/// first colour on the second (cells side by side make a box behind a
/// line of text): small text such as a counter, sharp at any size.
fn glyphs(spec: &str) -> Result<RgbaImage, String> {
    let err = || format!("glyphs image {spec:?}: expected R,G,B,A:R,G,B,A:N (N 1..=8)");
    let parts: Vec<&str> = spec.split(':').collect();
    let [fg, bg, n] = parts[..] else { return Err(err()) };
    let color = |s: &str| -> Result<[u8; 4], String> {
        let c: Vec<u8> = s.split(',').map(|v| v.trim().parse().map_err(|_| err())).collect::<Result<_, _>>()?;
        <[u8; 4]>::try_from(c).map_err(|_| err())
    };
    let (fg, bg) = (color(fg)?, color(bg)?);
    let n: u32 = n.trim().parse().ok().filter(|n| (1..=8).contains(n)).ok_or_else(err)?;
    let (cw, ch) = glyph_cell(n);
    Ok(RgbaImage::from_fn(cw * GLYPH_ROWS.len() as u32, ch, |x, y| {
        let (glyph, gx, gy) = ((x / cw) as usize, (x % cw) / n, (y / n) as i32 - 1);
        let on = gx < 5 && (0..7).contains(&gy) && GLYPH_ROWS[glyph][gy as usize] >> (4 - gx) & 1 == 1;
        if on { fg } else { bg }
    }))
}

/// `source = "solid:R,G,B,A:WxH"`: a single-colour image, made without the
/// loader (bars, lines).
fn solid(spec: &str) -> Result<RgbaImage, String> {
    let err = || format!("solid image {spec:?}: expected R,G,B,A:WxH");
    let (rgba, size) = spec.split_once(':').ok_or_else(err)?;
    let c: Vec<u8> = rgba.split(',').map(|v| v.trim().parse().map_err(|_| err())).collect::<Result<_, _>>()?;
    let (w, h) = size.split_once('x').ok_or_else(err)?;
    let (w, h): (u32, u32) = (w.parse().map_err(|_| err())?, h.parse().map_err(|_| err())?);
    let [r, g, b, a] = <[u8; 4]>::try_from(c).map_err(|_| err())?;
    Ok(RgbaImage::from_fn(w, h, |_, _| [r, g, b, a]))
}

/// `source = "arrow:R,G,B,A:WxH"`: an arrow pointing down, `W × H` pixels
/// with its outline (one black pixel around it): a shaft over a head,
/// the tip at the bottom middle.
fn arrow(spec: &str) -> Result<RgbaImage, String> {
    let (color, (w, h)) = shape_spec(spec, "arrow")?;
    let (iw, ih) = (w as i32 - 2, h as i32 - 2);
    let head = ih / 2;
    let inside = |x: i32, y: i32| {
        let (x, y) = (x - 1, y - 1);
        if x < 0 || y < 0 || x >= iw || y >= ih {
            return false;
        }
        let c2 = 2 * x + 1 - iw; // twice the distance from the middle
        if y < ih - head {
            c2.abs() <= iw / 3
        } else {
            // The head narrows from the full width to the tip.
            c2.abs() * head <= iw * (ih - y)
        }
    };
    Ok(outlined(w, h, color, inside))
}

/// A painted, bevelled map marker: warm metal, a brown ink edge and a
/// soft shadow, in the warm palette of a parchment and brass interface.
/// The supplied RGB sets the metal's midtone; alpha applies to the art.
fn gilded_arrow(spec: &str) -> Result<RgbaImage, String> {
    // Optional @N shifts the art by N quarter pixels within an eight-pixel
    // vertical margin. Prepaint these phases so the integer-positioned
    // sprite renderer can bob smoothly, even under magnification.
    let (spec, shift) = match spec.split_once('@') {
        Some((spec, phase)) => (spec, Some(phase.parse::<i32>().map_err(|_| "gilded_arrow: expected a quarter-pixel phase")? as f32/4.0)),
        None => (spec, None),
    };
    let (color, (w, h)) = shape_spec(spec, "gilded_arrow")?;
    if shift.is_some() && h <= 8 { return Err("gilded_arrow: phase art needs an eight-pixel margin".into()); }
    // Painted at the native 33x48 size (`marker::sample`), supersampled for
    // soft edges.
    let midtone = [color[0] as f32, color[1] as f32, color[2] as f32];
    Ok(RgbaImage::from_fn(w, h, |x, y| {
        let mut sum = [0.0; 4];
        for sy in 0..4 { for sx in 0..4 {
            let px = (x as f32+(sx as f32+0.5)/4.0)*33.0/w as f32;
            let py = match shift {
                Some(shift) => (y as f32+(sy as f32+0.5)/4.0-4.0-shift)*48.0/(h-8) as f32,
                None => (y as f32+(sy as f32+0.5)/4.0)*48.0/h as f32,
            };
            let (inside, c) = marker::sample(px, py, midtone, false);
            if !inside { continue; }
            for k in 0..3 { sum[k] += c[k]; }
            sum[3] += 1.0;
        }}
        if sum[3] == 0.0 { return [0; 4]; }
        [(sum[0]/sum[3]).clamp(0.0,255.0) as u8,
            (sum[1]/sum[3]).clamp(0.0,255.0) as u8,
            (sum[2]/sum[3]).clamp(0.0,255.0) as u8, (sum[3]*color[3] as f32/16.0).round() as u8]
    }))
}

/// Soft elliptical ground shadow, separate from the airborne marker.
fn marker_shadow(spec: &str) -> Result<RgbaImage, String> {
    let (color, (w, h)) = shape_spec(spec, "marker_shadow")?;
    Ok(RgbaImage::from_fn(w, h, |x, y| {
        let r = ((x as f32+0.5-w as f32/2.0)/(w as f32/2.0)).powi(2)
            + ((y as f32+0.5-h as f32/2.0)/(h as f32/2.0)).powi(2);
        let alpha = ((-3.5*r).exp()-(-3.5f32).exp()).max(0.0);
        [color[0], color[1], color[2], (alpha*color[3] as f32).round() as u8]
    }))
}

/// `source = "crosshair:R,G,B,A:WxH"`: a cross through the middle with a
/// gap there, outlined like `arrow:`.
fn crosshair(spec: &str) -> Result<RgbaImage, String> {
    let (color, (w, h)) = shape_spec(spec, "crosshair")?;
    let (cx, cy) = (w as i32 / 2, h as i32 / 2);
    let gap = (w.min(h) as i32 / 8).max(1);
    let inside = |x: i32, y: i32| {
        let on_margin = x == 0 || y == 0 || x == w as i32 - 1 || y == h as i32 - 1;
        let horizontal = (y - cy).abs() <= 0 && (x - cx).abs() > gap;
        let vertical = (x - cx).abs() <= 0 && (y - cy).abs() > gap;
        !on_margin && (horizontal || vertical)
    };
    Ok(outlined(w, h, color, inside))
}

/// How a [`panes`] picture divides its screen.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PanesSplit {
    /// One pane.
    Standard,
    /// Side by side, equal widths.
    Vertical1To1,
    /// Side by side, the left twice as wide.
    Vertical2To1,
    /// One over the other, equal heights.
    Horizontal1To1,
}

impl PanesSplit {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "standard" => Self::Standard,
            "vertical11" => Self::Vertical1To1,
            "vertical21" => Self::Vertical2To1,
            "horizontal11" => Self::Horizontal1To1,
            _ => return None,
        })
    }
}

/// The divider of a `w × h` [`panes`] picture: `Some((true, x))` the column
/// of a vertical one, `Some((false, y))` the row of a horizontal one.
fn panes_divider(split: PanesSplit, w: i32, h: i32) -> Option<(bool, i32)> {
    let (iw, ih) = (w - 2, h - 2);
    match split {
        PanesSplit::Standard => None,
        PanesSplit::Vertical1To1 => Some((true, 1 + iw / 2)),
        PanesSplit::Vertical2To1 => Some((true, 1 + iw * 2 / 3)),
        PanesSplit::Horizontal1To1 => Some((false, 1 + ih / 2)),
    }
}

/// The panes of a `w × h` [`panes`] picture (inside its frame and apart from
/// its divider), first pane first: x, y, width, height.
pub fn panes_rects(split: PanesSplit, (w, h): (u32, u32)) -> Vec<[i32; 4]> {
    let (w, h) = (w as i32, h as i32);
    let (iw, ih) = (w - 2, h - 2);
    match panes_divider(split, w, h) {
        None => vec![[1, 1, iw, ih]],
        Some((true, x)) => vec![[1, 1, x - 1, ih], [x + 1, 1, w - 2 - x, ih]],
        Some((false, y)) => vec![[1, 1, iw, y - 1], [1, y + 1, iw, h - 2 - y]],
    }
}

/// The middle of each pane of a [`panes`] picture (where a label goes).
pub fn panes_centres(split: PanesSplit, size: (u32, u32)) -> Vec<(i32, i32)> {
    panes_rects(split, size).iter().map(|[x, y, w, h]| (x + w / 2, y + h / 2)).collect()
}

/// `source = "panes:R,G,B,A:WxH:SPLIT"` or `"…:SPLIT:free"`: a screen
/// divided into panes, as a small picture for choosing among arrangements:
/// a one-pixel frame and divider in the colour, clear inside. `SPLIT`:
/// `standard` (one pane), `vertical11`, `vertical21` (the left twice as
/// wide), `horizontal11`. `free`: panes that move on their own: the middle
/// third of the divider left out and small arrows pointing away from each
/// pane's middle in the four directions ([`panes_centres`]; a label goes
/// there).
fn panes(spec: &str) -> Result<RgbaImage, String> {
    let err = || format!("panes image {spec:?}: expected R,G,B,A:WxH:SPLIT[:free] (SPLIT standard, vertical11, vertical21 or horizontal11; at least 8x8)");
    let mut parts = spec.splitn(3, ':');
    let (Some(rgba), Some(size), Some(rest)) = (parts.next(), parts.next(), parts.next()) else { return Err(err()) };
    let (color, (w, h)) = shape_spec(&format!("{rgba}:{size}"), "panes").map_err(|_| err())?;
    let (split, free) = match rest.split_once(':') {
        Some((s, "free")) => (s, true),
        Some(_) => return Err(err()),
        None => (rest, false),
    };
    let split = PanesSplit::parse(split).ok_or_else(err)?;
    if w < 8 || h < 8 {
        return Err(err());
    }
    let (wi, hi) = (w as i32, h as i32);
    let mut img = RgbaImage::from_fn(w, h, |x, y| if x == 0 || y == 0 || x == w - 1 || y == h - 1 { color } else { [0; 4] });
    let mut put = |x: i32, y: i32| {
        if x >= 0 && y >= 0 && x < wi && y < hi {
            img.put(x as u32, y as u32, color);
        }
    };
    match panes_divider(split, wi, hi) {
        Some((true, x)) => {
            let (from, to) = (1 + (hi - 2) / 3, 1 + 2 * (hi - 2) / 3);
            (1..hi - 1).filter(|&y| !free || y < from || y >= to).for_each(|y| put(x, y));
        }
        Some((false, y)) => {
            let (from, to) = (1 + (wi - 2) / 3, 1 + 2 * (wi - 2) / 3);
            (1..wi - 1).filter(|&x| !free || x < from || x >= to).for_each(|x| put(x, y));
        }
        None => {}
    }
    if free {
        // Arrowheads 4 pixels long, their base 8 pixels from the middle,
        // where the pane has room for them.
        const BASE: i32 = 8;
        const LONG: i32 = 4;
        for [px, py, pw, ph] in panes_rects(split, (w, h)) {
            let (cx, cy) = (px + pw / 2, py + ph / 2);
            for (dx, dy) in [(0, -1), (0, 1), (-1, 0), (1, 0)] {
                let room = if dx != 0 { pw / 2 } else { ph / 2 };
                if room < BASE + LONG + 1 {
                    continue;
                }
                for k in 0..LONG {
                    // Row k from the base: half as wide as the head is long, less k.
                    let along = BASE + k;
                    for across in -(LONG - 1 - k)..=(LONG - 1 - k) {
                        let (x, y) = if dx != 0 { (cx + dx * along, cy + across) } else { (cx + across, cy + dy * along) };
                        put(x, y);
                    }
                }
            }
        }
    }
    Ok(img)
}

/// `source = "pointer:R,G,B,A:WxH"`: a mouse pointer (an arrow head
/// pointing up and left, a tail below it), outlined like `arrow:`, the
/// outline as translucent as the colour; its tip at pixel (1, 1).
fn pointer(spec: &str) -> Result<RgbaImage, String> {
    let (color, (w, h)) = shape_spec(spec, "pointer")?;
    let (iw, ih) = (w as f64 - 2.0, h as f64 - 2.0);
    // The head's left edge is upright, its right edge comes down at 45°
    // (for a pointer as wide as 2/3 of its height), its foot rises to the
    // right; the tail leaves the foot down and to the right.
    let head = (ih * 0.72).round();
    let inside = |x: i32, y: i32| {
        let (x, y) = (x as f64 - 1.0, y as f64 - 1.0);
        if x < 0.0 || y < 0.0 || x >= iw || y >= ih {
            return false;
        }
        let in_head = x <= y * iw / head && y <= head - x * head / (4.0 * iw);
        let tail_from = head * 0.6;
        let middle = iw * 0.3 + (y - tail_from) * 0.45;
        let in_tail = y >= tail_from && (x - middle).abs() <= (iw * 0.14).max(1.0);
        in_head || in_tail
    };
    let outline = [0, 0, 0, color[3]];
    Ok(RgbaImage::from_fn(w, h, |x, y| {
        let (x, y) = (x as i32, y as i32);
        if inside(x, y) {
            color
        } else if [(-1, 0), (1, 0), (0, -1), (0, 1)].iter().any(|(dx, dy)| inside(x + dx, y + dy)) {
            outline
        } else {
            [0; 4]
        }
    }))
}

fn shape_spec(spec: &str, kind: &str) -> Result<([u8; 4], (u32, u32)), String> {
    let err = || format!("{kind} image {spec:?}: expected R,G,B,A:WxH (at least 4x4)");
    let (rgba, size) = spec.split_once(':').ok_or_else(err)?;
    let c: Vec<u8> = rgba.split(',').map(|v| v.trim().parse().map_err(|_| err())).collect::<Result<_, _>>()?;
    let (w, h) = size.split_once('x').ok_or_else(err)?;
    let (w, h): (u32, u32) = (w.parse().map_err(|_| err())?, h.parse().map_err(|_| err())?);
    let color = <[u8; 4]>::try_from(c).map_err(|_| err())?;
    if w < 4 || h < 4 {
        return Err(err());
    }
    Ok((color, (w, h)))
}

/// `color` where `inside`, black on the pixels next to those, clear elsewhere.
fn outlined(w: u32, h: u32, color: [u8; 4], inside: impl Fn(i32, i32) -> bool) -> RgbaImage {
    RgbaImage::from_fn(w, h, |x, y| {
        let (x, y) = (x as i32, y as i32);
        if inside(x, y) {
            color
        } else if [(-1, 0), (1, 0), (0, -1), (0, 1)].iter().any(|(dx, dy)| inside(x + dx, y + dy)) {
            [0, 0, 0, 255]
        } else {
            [0; 4]
        }
    })
}

/// `image` resampled to `w × h`, nearest pixel (each pixel the source
/// pixel under its middle).
fn resize_nearest(image: &RgbaImage, (w, h): (u32, u32)) -> RgbaImage {
    let (sw, sh) = (image.width as u64, image.height as u64);
    RgbaImage::from_fn(w, h, |x, y| image.get(((2 * x as u64 + 1) * sw / (2 * w as u64)) as u32, ((2 * y as u64 + 1) * sh / (2 * h as u64)) as u32))
}

/// The native UI scaler advances exact16.16 source coordinates. Keeping
/// those increments avoids changing its phase after fractional dimension
/// truncation or clipping.
fn resize_fixed(image: &RgbaImage, (w, h): (u32, u32), [sx, sy]: [u32; 2], [ox, oy]: [u32; 2]) -> RgbaImage {
    RgbaImage::from_fn(w, h, |x, y| image.get(
        ((u64::from(x) * u64::from(sx) + u64::from(ox)) >> 16) as u32,
        ((u64::from(y) * u64::from(sy) + u64::from(oy)) >> 16) as u32))
}

/// Exact `O(w * h)` separable Euclidean distance transform for `outline()`.
///
/// For `smooth == false`: exact integer squared Euclidean distance (`d^2 <= t^2 + t`).
/// For `smooth == true`: exact squared distance to nearest opaque pixel square
/// (`f(0) = 0`, `f(d) = (d - 0.5)^2` for `d >= 1`, separable convex function).
fn edt_1d_row(opaque_row: &[bool], w: usize, smooth: bool, out: &mut [f32]) {
    const INF: f32 = 1e20;
    let mut dist = i32::MAX / 4;
    for x in 0..w {
        if opaque_row[x] {
            dist = 0;
        } else {
            dist += 1;
        }
        out[x] = if dist >= i32::MAX / 8 {
            INF
        } else if dist == 0 {
            0.0
        } else if smooth {
            let d = dist as f32 - 0.5;
            d * d
        } else {
            (dist * dist) as f32
        };
    }
    dist = i32::MAX / 4;
    for x in (0..w).rev() {
        if opaque_row[x] {
            dist = 0;
        } else {
            dist += 1;
        }
        if dist < i32::MAX / 8 {
            let val = if dist == 0 {
                0.0
            } else if smooth {
                let d = dist as f32 - 0.5;
                d * d
            } else {
                (dist * dist) as f32
            };
            if val < out[x] {
                out[x] = val;
            }
        }
    }
}

/// 1D column distance transform of `f[y] + cost(|y - q|)` using Felzenszwalb-
/// Huttenlocher lower envelope for `cost(0) = 0`, `cost(d) = d^2` (`smooth=false`),
/// and exact banded scan over `[-t..=t]` (width is small, `1..=16`) for
/// `smooth=true` so floating-point precision matches the brute-force sum
/// `(dx - 0.5)^2 + (dy - 0.5)^2` bit-for-bit.
fn outline(sprite: &RgbaImage, width: u32, color: [u8; 4], smooth: bool) -> RgbaImage {
    let t = width as i32;
    let (w, h) = (sprite.width as i32 + 2 * t, sprite.height as i32 + 2 * t);
    let (wu, hu) = (w as usize, h as usize);
    let mut opaque_grid = vec![false; wu * hu];
    for sy in 0..sprite.height as usize {
        let src_row = &sprite.pixels[sy * sprite.width as usize..(sy + 1) * sprite.width as usize];
        let dst_row = &mut opaque_grid[(sy + width as usize) * wu + width as usize..(sy + width as usize) * wu + width as usize + sprite.width as usize];
        for (o, px) in dst_row.iter_mut().zip(src_row) {
            *o = px[3] != 0;
        }
    }
    // Outside: reachable from the border without crossing the art.
    let mut outside = vec![false; wu * hu];
    let mut stack: Vec<(i32, i32)> = Vec::with_capacity(2 * (wu + hu));
    for x in 0..w {
        stack.push((x, 0));
        stack.push((x, h - 1));
    }
    for y in 0..h {
        stack.push((0, y));
        stack.push((w - 1, y));
    }
    while let Some((x, y)) = stack.pop() {
        if x < 0 || y < 0 || x >= w || y >= h {
            continue;
        }
        let idx = y as usize * wu + x as usize;
        if outside[idx] || opaque_grid[idx] {
            continue;
        }
        outside[idx] = true;
        stack.push((x + 1, y));
        stack.push((x - 1, y));
        stack.push((x, y + 1));
        stack.push((x, y - 1));
    }

    // Stage 1: 1D horizontal squared distance per row in O(w * h).
    let mut row_d2 = vec![0.0f32; wu * hu];
    for y in 0..hu {
        edt_1d_row(&opaque_grid[y * wu..(y + 1) * wu], wu, smooth, &mut row_d2[y * wu..(y + 1) * wu]);
    }

    // Stage 2: 1D vertical pass.
    const INF: f32 = 1e19;
    let mut out = RgbaImage::new(w as u32, h as u32);
    if smooth {
        let mut dy_cost = Vec::with_capacity(width as usize + 1);
        dy_cost.push(0.0f32);
        for d in 1..=width {
            let v = d as f32 - 0.5;
            dy_cost.push(v * v);
        }
        let thresh = t as f32 + 0.5;
        let max_dx2 = if width == 0 { 0.0 } else { let v = t as f32 - 0.5; v * v };
        for y in 0..hu {
            let y_lo = y.saturating_sub(width as usize);
            let y_hi = (y + width as usize).min(hu - 1);
            let out_row = &mut out.pixels[y * wu..(y + 1) * wu];
            let outside_row = &outside[y * wu..(y + 1) * wu];
            for x in 0..wu {
                if !outside_row[x] {
                    continue;
                }
                let mut nearest = f32::MAX;
                for qy in y_lo..=y_hi {
                    let dx2 = row_d2[qy * wu + x];
                    if dx2 <= max_dx2 {
                        let d = dx2 + dy_cost[y.abs_diff(qy)];
                        if d < nearest {
                            nearest = d;
                        }
                    }
                }
                let coverage = (thresh - nearest.sqrt()).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    out_row[x] = color.map(|c| (c as f32 * coverage).round() as u8);
                }
            }
        }
    } else {
        // Exact Felzenszwalb-Huttenlocher 1D parabolic lower envelope along each column: O(w * h) independent of `width`.
        let limit = (t * t + t) as f32;
        let mut v = vec![0usize; hu];
        let mut z = vec![0.0f32; hu + 1];
        let mut col_f = vec![0.0f32; hu];
        for x in 0..wu {
            let mut has_any = false;
            for y in 0..hu {
                let d = row_d2[y * wu + x];
                col_f[y] = d;
                if d < INF {
                    has_any = true;
                }
            }
            if !has_any {
                continue;
            }
            let mut k = 0usize;
            v[0] = 0;
            z[0] = f32::NEG_INFINITY;
            z[1] = f32::INFINITY;
            for q in 1..hu {
                let fq = col_f[q];
                if fq >= INF {
                    continue;
                }
                loop {
                    let vk = v[k];
                    let fvk = col_f[vk];
                    if fvk >= INF {
                        if k == 0 {
                            v[0] = q;
                            z[0] = f32::NEG_INFINITY;
                            z[1] = f32::INFINITY;
                            break;
                        }
                        k -= 1;
                        continue;
                    }
                    let s = ((fq + (q * q) as f32) - (fvk + (vk * vk) as f32)) / (2.0 * (q as f32 - vk as f32));
                    if s <= z[k] {
                        if k == 0 {
                            v[0] = q;
                            z[0] = f32::NEG_INFINITY;
                            z[1] = f32::INFINITY;
                            break;
                        }
                        k -= 1;
                    } else {
                        k += 1;
                        v[k] = q;
                        z[k] = s;
                        z[k + 1] = f32::INFINITY;
                        break;
                    }
                }
            }
            let mut cur = 0usize;
            for y in 0..hu {
                while z[cur + 1] < y as f32 {
                    cur += 1;
                }
                if !outside[y * wu + x] {
                    continue;
                }
                let q = v[cur];
                let dy = y as i32 - q as i32;
                let d2 = col_f[q] + (dy * dy) as f32;
                if d2 <= limit {
                    out.pixels[y * wu + x] = color;
                }
            }
        }
    }
    out
}

/// `source = "hourglass:WxH:N"`: the busy badge's hourglass (the viewer's
/// "working in background" pointer), `N` frames of `W`×`H` side by side,
/// pixel art: a one-pixel dark outline, sand-coloured bars, white glass,
/// gold sand. Upright in every frame: over frames `0..N-1` the sand drains
/// from the upper bulb into the lower one; frame `N-1` is the hourglass
/// flipping over, seen edge on (its box unchanged), after which frame 0
/// is full again.
fn hourglass(spec: &str) -> Result<RgbaImage, String> {
    let err = || format!("hourglass image {spec:?}: expected WxH:N (at least 5x7, 2 frames)");
    let (size, n) = spec.split_once(':').ok_or_else(err)?;
    let (w, h) = size.split_once('x').ok_or_else(err)?;
    let (w, h, n): (u32, u32, u32) = (w.parse().map_err(|_| err())?, h.parse().map_err(|_| err())?, n.parse().map_err(|_| err())?);
    if w < 5 || h < 7 || n < 2 || w * n > 4096 {
        return Err(err());
    }
    const OUTLINE: [u8; 4] = [28, 20, 10, 255];
    const BAR: [u8; 4] = [204, 160, 82, 255];
    const GLASS: [u8; 4] = [252, 248, 236, 255];
    const SAND: [u8; 4] = [232, 182, 58, 255];
    // (Half sizes inside the outline, in pixels from the middle.)
    let (hw, hh) = (w as f64 / 2.0 - 1.0, h as f64 / 2.0 - 1.0);
    let bar = (h as f64 * 0.12).max(1.0).round();
    let inner = hh - bar;
    let neck = (hw * 0.18).max(0.5);
    let bulb = hw - 1.0;
    // The part at (u, v) from the middle of frame `k`: 0 nothing, 1 bar,
    // 2 glass, 3 sand.
    let part = |u: f64, v: f64, k: u32| -> u8 {
        // Flipping: the hourglass squashed to an edge-on sliver.
        let v = if k == n - 1 { v / 0.3 } else { v };
        if v.abs() > hh || u.abs() > hw { return 0; }
        if v.abs() > inner { return 1; }
        let t = (v.abs() / inner).clamp(0.0, 1.0);
        if u.abs() > neck + (bulb - neck) * t.powf(0.8) { return 0; }
        if k == n - 1 { return 2; }
        let drained = k as f64 / (n - 2).max(1) as f64;
        // The upper bulb's sand sinks towards the neck; the lower bulb's
        // pile grows from the bottom; a stream runs between while it drains.
        let top = v < 0.0 && v > -inner * 0.9 * (1.0 - drained);
        let pile = v > inner * (1.0 - 0.9 * drained) - 0.01;
        let stream = drained > 0.0 && drained < 1.0 && u.abs() < 0.5 && v >= 0.0;
        if top || pile || stream { 3 } else { 2 }
    };
    Ok(RgbaImage::from_fn(w * n, h, |x, y| {
        let k = x / w;
        let at = |x: i32, y: i32| -> u8 {
            if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 { return 0; }
            part(x as f64 + 0.5 - w as f64 / 2.0, y as f64 + 0.5 - h as f64 / 2.0, k)
        };
        let (x, y) = ((x % w) as i32, y as i32);
        match at(x, y) {
            1 => BAR,
            2 => GLASS,
            3 => SAND,
            _ if (-1..=1).any(|dy| (-1..=1).any(|dx| at(x + dx, y + dy) != 0)) => OUTLINE,
            _ => [0; 4],
        }
    }))
}

/// `source = "rects:WxH;R,G,B,A:X,Y,W,H;..."`: a clear `W × H` image with
/// rectangles filled in order (later ones over earlier ones), each given as
/// its colour and its top-left and size; `R,G,B,A:X,Y,W,H*N,DX,DY` fills it
/// `N` times, each copy moved by `(DX, DY)` from the one before (a column
/// of bars, say). Parts outside the image are left out. For pictures made
/// of a few rectangles (bars, frames, lines) that a driver describes.
fn rects(spec: &str) -> Result<RgbaImage, String> {
    let err = |what: &str| format!("rects image: {what} (expected WxH;R,G,B,A:X,Y,W,H[*N,DX,DY];...)");
    let mut items = spec.split(';').map(str::trim).filter(|s| !s.is_empty());
    let size = items.next().ok_or_else(|| err("no size"))?;
    let (w, h) = size.split_once('x').ok_or_else(|| err(size))?;
    let (w, h): (u32, u32) = (w.parse().map_err(|_| err(size))?, h.parse().map_err(|_| err(size))?);
    let mut img = RgbaImage::from_fn(w, h, |_, _| [0; 4]);
    let numbers = |s: &str, n: usize| -> Result<Vec<i32>, String> {
        let v: Vec<i32> = s.split(',').map(|v| v.trim().parse().map_err(|_| err(s))).collect::<Result<_, _>>()?;
        if v.len() == n { Ok(v) } else { Err(err(s)) }
    };
    for item in items {
        let (color, rest) = item.split_once(':').ok_or_else(|| err(item))?;
        let c = numbers(color, 4)?;
        let color = [0, 1, 2, 3].map(|i| c[i].clamp(0, 255) as u8);
        let (rect, repeat) = match rest.split_once('*') {
            Some((rect, repeat)) => (rect, numbers(repeat, 3)?),
            None => (rest, vec![1, 0, 0]),
        };
        let r = numbers(rect, 4)?;
        for k in 0..repeat[0].max(0) {
            let (x0, y0) = (r[0] + k * repeat[1], r[1] + k * repeat[2]);
            for y in y0.max(0)..(y0 + r[3]).min(h as i32) {
                for x in x0.max(0)..(x0 + r[2]).min(w as i32) {
                    img.put(x as u32, y as u32, color);
                }
            }
        }
    }
    Ok(img)
}

/// `source = "line:R,G,B,A:DX,DY:W"`: a line `W` pixels thick from a start
/// point to the point `(DX, DY)` away, mostly horizontal (`|DY| <= |DX|`),
/// rasterized like simple software renderers do: every column from the
/// start's x up to (not including) the end's x — counted `j = 0, 1, ...`
/// from the start — gets `W` pixels from row `j·|DY|/|DX|` (rounded down)
/// on, towards the end. The image's top-left is [`line_origin`] relative to
/// the start, so a sheet with that anchor places the line at its start.
fn line(spec: &str) -> Result<RgbaImage, String> {
    let (color, (dx, dy), w) = line_spec(spec)?;
    let pixels = line_pixels(dx, dy, w);
    let (ox, oy) = line_origin(dx, dy, w);
    let width = pixels.iter().map(|p| p.0 - ox + 1).max().unwrap_or(0) as u32;
    let height = pixels.iter().map(|p| p.1 - oy + 1).max().unwrap_or(0) as u32;
    let mut img = RgbaImage::from_fn(width, height, |_, _| [0; 4]);
    for (x, y) in pixels {
        img.put((x - ox) as u32, (y - oy) as u32, color);
    }
    Ok(img)
}

fn line_spec(spec: &str) -> Result<([u8; 4], (i32, i32), i32), String> {
    let err = || format!("line image {spec:?}: expected R,G,B,A:DX,DY:W with |DY| <= |DX|");
    let mut parts = spec.split(':');
    let mut numbers = |n: usize| -> Result<Vec<i32>, String> {
        let v: Vec<i32> = parts.next().ok_or_else(err)?.split(',').map(|v| v.trim().parse().map_err(|_| err())).collect::<Result<_, _>>()?;
        if v.len() == n { Ok(v) } else { Err(err()) }
    };
    let c = numbers(4)?;
    let d = numbers(2)?;
    let w = numbers(1)?[0];
    let color = c.iter().map(|&v| u8::try_from(v).map_err(|_| err())).collect::<Result<Vec<_>, _>>()?;
    if d[1].abs() > d[0].abs() || w < 1 {
        return Err(err());
    }
    Ok(([color[0], color[1], color[2], color[3]], (d[0], d[1]), w))
}

/// The pixels of a `line:` image relative to its start.
fn line_pixels(dx: i32, dy: i32, w: i32) -> Vec<(i32, i32)> {
    let mut out = Vec::new();
    for j in 0..dx.abs() {
        let x = if dx < 0 { -1 - j } else { j };
        let row = j * dy.abs() / dx.abs();
        for t in 0..w {
            out.push((x, if dy < 0 { -(row + t) } else { row + t }));
        }
    }
    out
}

/// Top-left of a `line:` image relative to its start (the anchor of a
/// sheet that draws the line from its start point).
pub fn line_origin(dx: i32, dy: i32, w: i32) -> (i32, i32) {
    let pixels = line_pixels(dx, dy, w);
    (pixels.iter().map(|p| p.0).min().unwrap_or(0), pixels.iter().map(|p| p.1).min().unwrap_or(0))
}

fn blend_of(desc: BlendDesc) -> Option<Blend> {
    match desc {
        BlendDesc::Alpha => Some(Blend::Alpha),
        BlendDesc::Scale(d) if (1..=tile_render_shared::MAX_SCALE_DENOMINATOR).contains(&d) => Some(Blend::Scale { denominator: d }),
        BlendDesc::Scale(_) => None,
    }
}

/// `{v}` and `{v:02}` in `s` replaced by `v`.
fn substitute(s: &str, v: i64) -> String {
    s.replace("{v:02}", &format!("{v:02}")).replace("{v}", &v.to_string())
}

fn substitute_value(value: &toml::Value, v: i64) -> toml::Value {
    match value {
        toml::Value::String(s) => toml::Value::String(substitute(s, v)),
        toml::Value::Array(a) => toml::Value::Array(a.iter().map(|x| substitute_value(x, v)).collect()),
        toml::Value::Table(t) => toml::Value::Table(t.iter().map(|(k, x)| (k.clone(), substitute_value(x, v))).collect()),
        other => other.clone(),
    }
}

fn one() -> u32 {
    1
}

impl Description {
    /// Parses a description and expands *variants*: an image or sheet with
    /// `variants = [0, 1, ...]` stands for one copy per value, named
    /// `"name@value"`, in which `{v}` (or zero-padded `{v:02}`) in every
    /// string is replaced by the value — e.g. a sprite sheet recoloured with
    /// each player's palette:
    ///
    /// ```toml
    /// [images.border]
    /// source = "Art/border.pcx"
    /// palette = "Art/Palettes/player{v:02}.pcx"
    /// variants = [0, 1, 2]
    ///
    /// [sheets.border]
    /// image = "border@{v}"
    /// group = "Border@{v}"   # sprites "Border@0/0", "Border@1/0", ...
    /// variants = [0, 1, 2]
    /// ```
    pub fn parse(text: &str) -> Result<Self, DescError> {
        let mut desc: Description = if text.starts_with(fast_wire::FAST_DESCRIPTION_MAGIC) {
            fast_wire::parse_fast_description(text)?
        } else {
            toml::from_str(text)?
        };
        desc.expand_variants()?;
        Ok(desc)
    }

    /// Encodes this description in the compact `#!rd-fast-v2` UTF-8 wire format
    /// accepted by [`Description::parse`].
    pub fn encode_fast(&self) -> String {
        fast_wire::encode_fast_description(self)
    }

    /// Expands the variants of images, sheets and palettes (see
    /// [`Description::parse`]).
    fn expand_variants(&mut self) -> Result<(), DescError> {
        let desc = self;
        let mut images = BTreeMap::new();
        for (name, mut img) in std::mem::take(&mut desc.images) {
            match img.options.remove("variants") {
                None => {
                    images.insert(name, img);
                }
                Some(values) => {
                    let values: Vec<i64> = values.try_into().map_err(|e: toml::de::Error| DescError::Toml(e))?;
                    for v in values {
                        let source = substitute(&img.source, v);
                        let options = img.options.iter().map(|(k, o)| (k.clone(), substitute_value(o, v))).collect();
                        images.insert(format!("{name}@{v}"), ImageDesc { source, options });
                    }
                }
            }
        }
        desc.images = images;
        let mut sheets = BTreeMap::new();
        for (name, sheet) in std::mem::take(&mut desc.sheets) {
            match &sheet.variants {
                None => {
                    sheets.insert(name, sheet);
                }
                Some(values) => {
                    for &v in values {
                        let mut copy = sheet.clone();
                        copy.variants = None;
                        copy.image = substitute(&sheet.image, v);
                        copy.palette_image = sheet.palette_image.as_ref().map(|p| substitute(p, v));
                        copy.group = sheet.group.as_ref().map(|g| substitute(g, v));
                        sheets.insert(format!("{name}@{v}"), copy);
                    }
                }
            }
        }
        desc.sheets = sheets;
        let mut palettes = BTreeMap::new();
        for (name, mut p) in std::mem::take(&mut desc.palettes) {
            match p.options.remove("variants") {
                None => {
                    palettes.insert(name, p);
                }
                Some(values) => {
                    let values: Vec<i64> = values.try_into().map_err(|e: toml::de::Error| DescError::Toml(e))?;
                    for v in values {
                        let copy = p.copy.iter().map(|(n, a, b, c)| (substitute(n, v), *a, *b, *c)).collect();
                        let options = p.options.iter().map(|(k, o)| (k.clone(), substitute_value(o, v))).collect();
                        let (source, base) = (p.source.as_deref().map(|s| substitute(s, v)), p.base.as_deref().map(|s| substitute(s, v)));
                        palettes.insert(format!("{name}@{v}"), PaletteDesc { source, base, copy, options });
                    }
                }
            }
        }
        desc.palettes = palettes;
        for (name, fs) in &desc.font_sheets {
            for &[idx, x, y, w, h, ax, ay] in &fs.glyphs {
                if idx < 0 || x < 0 || y < 0 || w <= 0 || h <= 0 {
                    return Err(DescError::Sheet {
                        sheet: name.clone(),
                        message: format!("invalid font_sheet glyph entry [{idx}, {x}, {y}, {w}, {h}, {ax}, {ay}]"),
                    });
                }
            }
        }
        Ok(())
    }

    /// Size-only validator for all 11 procedural [`GENERATED`] image prefixes
    /// so layout-only (`pixels = false`) compiles skip pixel rasterization.
    fn generated_size(source: &str) -> Option<Result<(u32, u32), String>> {
        if let Some(spec) = source.strip_prefix("solid:") {
            let err = || format!("solid image {spec:?}: expected R,G,B,A:WxH");
            return Some((|| {
                let (rgba, size) = spec.split_once(':').ok_or_else(err)?;
                let c: Vec<u8> = rgba.split(',').map(|v| v.trim().parse().map_err(|_| err())).collect::<Result<_, _>>()?;
                let _ = <[u8; 4]>::try_from(c).map_err(|_| err())?;
                let (w, h) = size.split_once('x').ok_or_else(err)?;
                Ok((w.parse().map_err(|_| err())?, h.parse().map_err(|_| err())?))
            })());
        }
        if let Some(spec) = source.strip_prefix("line:") {
            return Some((|| {
                let (_, (dx, dy), w) = line_spec(spec)?;
                let pixels = line_pixels(dx, dy, w);
                let (ox, oy) = line_origin(dx, dy, w);
                let width = pixels.iter().map(|p| p.0 - ox + 1).max().unwrap_or(0) as u32;
                let height = pixels.iter().map(|p| p.1 - oy + 1).max().unwrap_or(0) as u32;
                Ok((width, height))
            })());
        }
        for (prefix, kind) in [("arrow:", "arrow"), ("marker_shadow:", "marker_shadow"), ("crosshair:", "crosshair"), ("pointer:", "pointer")] {
            if let Some(spec) = source.strip_prefix(prefix) {
                return Some(shape_spec(spec, kind).map(|(_, sz)| sz));
            }
        }
        if let Some(spec) = source.strip_prefix("gilded_arrow:") {
            return Some((|| {
                let (spec, shift) = match spec.split_once('@') {
                    Some((spec, phase)) => (spec, Some(phase.parse::<i32>().map_err(|_| "gilded_arrow: expected a quarter-pixel phase".to_owned())?)),
                    None => (spec, None),
                };
                let (_, (w, h)) = shape_spec(spec, "gilded_arrow")?;
                if shift.is_some() && h <= 8 {
                    return Err("gilded_arrow: phase art needs an eight-pixel margin".into());
                }
                Ok((w, h))
            })());
        }
        if let Some(spec) = source.strip_prefix("panes:") {
            let err = || format!("panes image {spec:?}: expected R,G,B,A:WxH:SPLIT[:free] (SPLIT standard, vertical11, vertical21 or horizontal11; at least 8x8)");
            return Some((|| {
                let mut parts = spec.splitn(3, ':');
                let (Some(rgba), Some(size), Some(rest)) = (parts.next(), parts.next(), parts.next()) else { return Err(err()) };
                let (_, (w, h)) = shape_spec(&format!("{rgba}:{size}"), "panes").map_err(|_| err())?;
                let split = match rest.split_once(':') {
                    Some((s, "free")) => s,
                    Some(_) => return Err(err()),
                    None => rest,
                };
                let _ = PanesSplit::parse(split).ok_or_else(err)?;
                if w < 8 || h < 8 { return Err(err()); }
                Ok((w, h))
            })());
        }
        if let Some(spec) = source.strip_prefix("rects:") {
            let err = |what: &str| format!("rects image: {what} (expected WxH;R,G,B,A:X,Y,W,H[*N,DX,DY];...)");
            return Some((|| {
                let mut items = spec.split(';').map(str::trim).filter(|s| !s.is_empty());
                let size = items.next().ok_or_else(|| err("no size"))?;
                let (w, h) = size.split_once('x').ok_or_else(|| err(size))?;
                let (w, h): (u32, u32) = (w.parse().map_err(|_| err(size))?, h.parse().map_err(|_| err(size))?);
                let numbers = |s: &str, n: usize| -> Result<(), String> {
                    let v: Vec<i32> = s.split(',').map(|v| v.trim().parse().map_err(|_| err(s))).collect::<Result<_, _>>()?;
                    if v.len() == n { Ok(()) } else { Err(err(s)) }
                };
                for item in items {
                    let (color, rest) = item.split_once(':').ok_or_else(|| err(item))?;
                    numbers(color, 4)?;
                    let rect = match rest.split_once('*') {
                        Some((rect, repeat)) => { numbers(repeat, 3)?; rect }
                        None => rest,
                    };
                    numbers(rect, 4)?;
                }
                Ok((w, h))
            })());
        }
        if let Some(spec) = source.strip_prefix("glyphs:") {
            let err = || format!("glyphs image {spec:?}: expected R,G,B,A:R,G,B,A:N (N 1..=8)");
            return Some((|| {
                let parts: Vec<&str> = spec.split(':').collect();
                let [fg, bg, n] = parts[..] else { return Err(err()) };
                let color = |s: &str| -> Result<(), String> {
                    let c: Vec<u8> = s.split(',').map(|v| v.trim().parse().map_err(|_| err())).collect::<Result<_, _>>()?;
                    let _ = <[u8; 4]>::try_from(c).map_err(|_| err())?;
                    Ok(())
                };
                color(fg)?;
                color(bg)?;
                let n: u32 = n.trim().parse().ok().filter(|n| (1..=8).contains(n)).ok_or_else(err)?;
                let (cw, ch) = glyph_cell(n);
                Ok((cw * GLYPH_ROWS.len() as u32, ch))
            })());
        }
        if let Some(spec) = source.strip_prefix("hourglass:") {
            let err = || format!("hourglass image {spec:?}: expected WxH:N (at least 5x7, 2 frames)");
            return Some((|| {
                let (size, n) = spec.split_once(':').ok_or_else(err)?;
                let (w, h) = size.split_once('x').ok_or_else(err)?;
                let (w, h, n): (u32, u32, u32) = (w.parse().map_err(|_| err())?, h.parse().map_err(|_| err())?, n.parse().map_err(|_| err())?);
                if w < 5 || h < 7 || n < 2 || w * n > 4096 { return Err(err()); }
                Ok((w * n, h))
            })());
        }
        None
    }

    /// Generates a procedural image from its source string if it matches a
    /// built-in prefix.
    fn generate_image(source: &str) -> Option<Result<RgbaImage, String>> {
        let generators: [(&str, fn(&str) -> Result<RgbaImage, String>); 11] = [
            ("solid:", solid),
            ("line:", line),
            ("arrow:", arrow),
            ("gilded_arrow:", gilded_arrow),
            ("marker_shadow:", marker_shadow),
            ("crosshair:", crosshair),
            ("panes:", panes),
            ("pointer:", pointer),
            ("rects:", rects),
            ("glyphs:", glyphs),
            ("hourglass:", hourglass),
        ];
        generators.iter().find_map(|(prefix, make)| source.strip_prefix(prefix).map(make))
    }

    /// The frames of image `name`; with `blank`, as the load that finds
    /// boxes makes them (`blank_loader`, then the image's own `blank`).
    fn load_frames(&self, loader: &dyn ImageLoader, name: &str, img: &ImageDesc, blank: bool) -> Result<Vec<RgbaImage>, DescError> {
        let options = self.image_options(img, blank);
        let image_error = |message: String| DescError::Image { name: name.to_owned(), message };
        Ok(match Self::generate_image(&img.source) {
            Some(image) => vec![image.map_err(image_error)?],
            None => loader.load(&img.source, &options).map_err(image_error)?,
        })
    }

    /// The sizes of image `name`'s frames, without its pixels where the
    /// loader can tell them so (see [`ImageLoader::sizes`]).
    fn frame_sizes(&self, loader: &dyn ImageLoader, name: &str, img: &ImageDesc) -> Result<Vec<(u32, u32)>, DescError> {
        if let Some(res) = Self::generated_size(&img.source) {
            return Ok(vec![res.map_err(|message| DescError::Image { name: name.to_owned(), message })?]);
        }
        if let (Some(sz), Some(count)) = (
            img.options.get("frame_size").and_then(toml::Value::as_array),
            img.options.get("frame_count").and_then(toml::Value::as_integer),
        ) {
            if sz.len() == 2 && count > 0 {
                if let (Some(w), Some(h)) = (sz[0].as_integer(), sz[1].as_integer()) {
                    if w > 0 && h > 0 {
                        return Ok(vec![(w as u32, h as u32); count as usize]);
                    }
                }
            }
        }
        let mut options = self.loader.clone();
        options.extend(img.options.clone());
        options.remove("blank");
        loader.sizes(&img.source, &options).map_err(|message| DescError::Image { name: name.to_owned(), message })
    }

    /// Loads the images, slices the sheets and builds the tile renderer's
    /// tables. `max_page` is the largest atlas page the renderer can take
    /// (its device's `max_texture_dimension_2d`); the pages are as big as
    /// [`page_size`] makes them for the description's largest sprite.
    pub fn compile(&self, loader: &dyn ImageLoader, max_page: u32) -> Result<Compiled, DescError> {
        self.compile_with(loader, max_page, true, None)
    }

    /// The side of the largest sprite the sheets cut (outlines included),
    /// from the description alone.
    pub fn largest_sprite(&self) -> u32 {
        let grow = |s: &SheetDesc| 2 * s.outline.as_ref().map_or(0, |o| o.width);
        let sheet_max = self
            .sheets
            .values()
            .map(|s| {
                let h = s.cell[1] + grow(s);
                let packed_h = if s.sampling == Sampling::SubpixelDualMask && s.sprite.is_none() {
                    h.saturating_mul(2)
                } else {
                    h
                };
                (s.cell[0] + grow(s)).max(packed_h)
            })
            .max()
            .unwrap_or(0);
        let font_max = self
            .font_sheets
            .values()
            .flat_map(|fs| {
                let dual = fs.sampling == Sampling::SubpixelDualMask;
                fs.glyphs.iter().map(move |g| {
                    let h = g[4].max(0) as u32;
                    let packed_h = if dual { h.saturating_mul(2) } else { h };
                    (g[3].max(0) as u32).max(packed_h)
                })
            })
            .max()
            .unwrap_or(0);
        sheet_max.max(font_max).max(self.largest)
    }

    /// Like [`Description::compile`], reusing the sprites of every sheet
    /// `cache` has from an earlier compile (the same sheet of the same image,
    /// loaded the same way): only new sheets load their images. The cache
    /// keeps this compile's sheets afterwards, no others.
    pub fn compile_cached(&self, loader: &dyn ImageLoader, max_page: u32, cache: &mut SheetCache) -> Result<Compiled, DescError> {
        self.compile_with(loader, max_page, true, Some(cache))
    }

    /// The tables [`Description::compile`] makes without the pixels: sprite
    /// names, sizes and anchors, sets and layers, as
    /// [`Compiled::without_pixels`] keeps them (the sprites' places in the
    /// atlas are not decided). Only the images' sizes are needed
    /// ([`ImageLoader::sizes`]), not their pixels: for a side that draws
    /// nothing itself.
    pub fn compile_layout(&self, loader: &dyn ImageLoader, max_page: u32) -> Result<Compiled, DescError> {
        self.compile_with(loader, max_page, false, None)
    }

    /// What `sheet`'s sprites are made from, beyond `self.loader` and
    /// `self.blank_loader` (`globals`, the same for all sheets): its image
    /// and how it is cut, not what the sheet, its image or its sprites are
    /// called (names are given in the order things were added, and move as
    /// art is added). For [`SheetCache`]. `identity`: what the image stands for
    /// now (see [`ImageLoader::identity`]).
    fn sheet_key(&self, sheet: &SheetDesc, globals: &str, identity: &str, pal_identity: &str) -> String {
        let shape = SheetDesc { image: String::new(), group: None, first_index: 0, index_stride: 1, ..sheet.clone() };
        let pal_img = sheet.palette_image.as_deref().and_then(|p| self.images.get(p));
        format!("{shape:?}|{:?}|{identity}|{pal_img:?}|{pal_identity}|{globals}", self.images.get(&sheet.image))
    }

    /// Direct allocation-free hash of a sheet's pixel-defining content (independent
    /// of sheet/group naming) for differential overlay reuse (`compile_overlay_from_base`).
    fn sheet_content_hash(&self, sheet: &SheetDesc, globals_hash: u64, identity: &str, pal_identity: &str) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        0xC0_DE_u16.hash(&mut h);
        globals_hash.hash(&mut h);
        identity.hash(&mut h);
        if let Some(img) = self.images.get(&sheet.image) {
            img.source.hash(&mut h);
            hash_toml_table(&img.options, &mut h);
        } else {
            0u8.hash(&mut h);
        }
        sheet.sprite.hash(&mut h);
        if let Some(pi) = &sheet.palette_image {
            1u8.hash(&mut h);
            pal_identity.hash(&mut h);
            if let Some(img) = self.images.get(pi) {
                img.source.hash(&mut h);
                hash_toml_table(&img.options, &mut h);
            }
        } else {
            0u8.hash(&mut h);
        }
        sheet.frame.hash(&mut h);
        sheet.cell.hash(&mut h);
        sheet.grid.hash(&mut h);
        sheet.origin.hash(&mut h);
        sheet.scaled_origin.hash(&mut h);
        sheet.spacing.hash(&mut h);
        sheet.anchor.hash(&mut h);
        sheet.anchor_marks.hash(&mut h);
        sheet.only.hash(&mut h);
        sheet.sample_from.hash(&mut h);
        sheet.scaling.hash(&mut h);
        (sheet.sampling.flag()).hash(&mut h);
        sheet.alpha_keep.hash(&mut h);
        sheet.alpha_clear.hash(&mut h);
        if let Some(o) = &sheet.outline {
            (1u8, o.width, o.color, o.smooth).hash(&mut h);
        } else {
            0u8.hash(&mut h);
        }
        sheet.resize.hash(&mut h);
        sheet.resize_step.hash(&mut h);
        sheet.resize_offset.hash(&mut h);
        sheet.all_frames.hash(&mut h);
        h.finish()
    }

    /// Direct allocation-free hash of a sheet's defining fields + image options +
    /// loader identity + globals hash, used for `seen_key` without formatting
    /// debug strings.
    fn sheet_seen_hash(&self, sheet_name: &str, sheet: &SheetDesc, globals_hash: u64, identity: &str, pal_identity: &str) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.sheet_content_hash(sheet, globals_hash, identity, pal_identity).hash(&mut h);
        sheet.group.hash(&mut h);
        if sheet.group.is_none() {
            sheet_name.hash(&mut h);
        }
        sheet.first_index.hash(&mut h);
        sheet.index_stride.hash(&mut h);
        h.finish()
    }

    /// Direct allocation-free hash of a `FontSheetDesc`'s content (independent
    /// of sheet/group naming) for differential overlay reuse.
    fn font_sheet_content_hash(&self, fs: &FontSheetDesc, globals_hash: u64, identity: &str) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        0xF0_57_u16.hash(&mut h);
        globals_hash.hash(&mut h);
        identity.hash(&mut h);
        if let Some(img) = self.images.get(&fs.image) {
            img.source.hash(&mut h);
            hash_toml_table(&img.options, &mut h);
        }
        fs.scaling.hash(&mut h);
        fs.sampling.flag().hash(&mut h);
        fs.glyphs.hash(&mut h);
        h.finish()
    }

    /// The sprites of sheet `name` (`pixels`: with their pixels, else their
    /// sizes only), from the frames of its image (`frames` loads an image's
    /// frames, `blank` them as the load that finds boxes makes them, `sizes`
    /// gives their sizes).
    #[allow(clippy::too_many_arguments)]
    fn slice(
        &self,
        name: &str,
        sheet: &SheetDesc,
        pixels: bool,
        frames: &mut dyn FnMut(&str, bool) -> Result<Frames, DescError>,
        sizes: &mut dyn FnMut(&str) -> Result<std::sync::Arc<Vec<(u32, u32)>>, DescError>,
        shared: &mut SharedTexels,
        source_id: &std::sync::Arc<str>,
    ) -> Result<Sliced, DescError> {
        // (The image is read for its anchor marks even without pixels: the
        // anchors are the same either way.)
        let all = if pixels || sheet.anchor_marks.is_some() { Some(frames(&sheet.image, false)?) } else { None };
        // The images again as the sprite format sees them, for the sheets
        // that sample from their boxes (the boxes are found once, here).
        let boxed = sheet.sample_from == SampleFrom::Box;
        let all_blank = if boxed && pixels { Some(frames(&sheet.image, true)?) } else { None };
        // (`all_frames`: every frame of the image, one after the other.)
        let count = if !sheet.all_frames { 1 } else if let Some(all) = &all { all.len() } else { sizes(&sheet.image)?.len() };
        let mut out = Sliced { sprites: Vec::new(), cells: 0 };
        for k in 0..count {
            let frame = if sheet.all_frames { k } else { sheet.frame };
            let one = self.slice_frame(name, sheet, frame, (all.as_ref(), pixels), all_blank.as_ref(), sizes, shared, source_id)?;
            out.sprites.extend(one.sprites.into_iter().map(|s| SlicedSprite { index: s.index + out.cells, ..s }));
            out.cells += one.cells;
        }
        Ok(out)
    }

    /// [`Description::slice`] for frame `frame` of the image (`all`,
    /// `all_blank`: its frames, if made).
    #[allow(clippy::too_many_arguments)]
    fn slice_frame(
        &self,
        name: &str,
        sheet: &SheetDesc,
        frame: usize,
        (all, pixels): (Option<&Frames>, bool),
        all_blank: Option<&Frames>,
        sizes: &mut dyn FnMut(&str) -> Result<std::sync::Arc<Vec<(u32, u32)>>, DescError>,
        shared: &mut SharedTexels,
        source: &std::sync::Arc<str>,
    ) -> Result<Sliced, DescError> {
        let err = |message: String| DescError::Sheet { sheet: name.to_owned(), message };
        let no_frame = || err(format!("image has no frame {frame}"));
        if let Some(f) = all.filter(|f| frame >= f.len()) {
            let _ = f;
            return Err(no_frame());
        }
        let (iw, ih) = match all {
            Some(f) => f.size(frame),
            None => *sizes(&sheet.image)?.get(frame).ok_or_else(no_frame)?,
        };
        if let Some(blank) = all_blank {
            if frame >= blank.len() {
                return Err(no_frame());
            }
            let (bw, bh) = blank.size(frame);
            if (bw, bh) != (iw, ih) {
                return Err(err(format!("the image loads as {bw}×{bh} for its box but as {iw}×{ih} to draw")));
            }
        }
        let [cw, ch] = sheet.cell;
        let [ox, oy] = sheet.origin;
        let [sx, sy] = sheet.spacing;
        if cw == 0 || ch == 0 {
            return Err(err(format!("empty cell {cw}×{ch}")));
        }
        let fit = |total: u32, o: u32, c: u32, s: u32| if total < o + c { 0 } else { (total - o + s) / (c + s) };
        let [cols, rows] = sheet.grid.unwrap_or_else(|| [fit(iw, ox, cw, sx), fit(ih, oy, ch, sy)]);
        let exceeds = |[ox, oy]: [u32; 2]| ox + cols * (cw + sx) - sx > iw || oy + rows * (ch + sy) - sy > ih;
        if exceeds(sheet.origin) || sheet.scaled_origin.is_some_and(exceeds) {
            return Err(err(format!("{cols}×{rows} cells of {cw}×{ch} exceed the {iw}×{ih} image")));
        }
        // Outlines and resizes make new colours: an indexed image's cells are
        // cut in colours for them (each index as its palette draws it), the
        // image's other sheets stay indexed. (Not an error: a layout-only
        // compile cannot tell, and a renderer refusing what the tables
        // accepted waits for that art forever.)
        let in_colours = sheet.outline.is_some() || sheet.resize.is_some();
        if sheet.resize.is_some_and(|[w, h]| w == 0 || h == 0) {
            return Err(err("resized to nothing".into()));
        }
        let grow = sheet.outline.as_ref().map_or(0, |o| o.width);
        if sheet.resize_offset != [0; 2] && sheet.resize_step.is_none() { return Err(err("resize_offset requires resize_step".into())); }
        if let Some([sx, sy]) = sheet.resize_step {
            let Some([w, h]) = sheet.resize else { return Err(err("resize_step requires resize".into())) };
            if sx == 0 || sy == 0 || ((u64::from(w - 1) * u64::from(sx) + u64::from(sheet.resize_offset[0])) >> 16) >= u64::from(cw + 2 * grow)
                || ((u64::from(h - 1) * u64::from(sy) + u64::from(sheet.resize_offset[1])) >> 16) >= u64::from(ch + 2 * grow) {
                return Err(err("resize_step samples outside its source cell".into()));
            }
        }
        let (gw, gh) = match sheet.resize {
            Some([w, h]) => (w, h),
            None => (cw + 2 * grow, ch + 2 * grow),
        };
        let alpha_mask = sheet.alpha_mask();
        let shape = |cell: RgbaImage| {
            let cell = match alpha_mask {
                Some(mask) => mask.rgba(cell),
                None => cell,
            };
            let cell = match &sheet.outline {
                Some(o) => outline(&cell, o.width, o.color, o.smooth),
                None => cell,
            };
            match sheet.resize {
                Some([w, h]) => match sheet.resize_step {
                    Some(step) => resize_fixed(&cell, (w, h), step, sheet.resize_offset),
                    None => resize_nearest(&cell, (w, h)),
                },
                None => cell,
            }
        };
        // A cell's pixels and what a view showing the world smaller samples
        // of it: its box (empty if it is all blank) or all of it.
        let dual_mask = sheet.sampling == Sampling::SubpixelDualMask;
        let dual_light_dy = if dual_mask {
            if ih % 2 == 0 && oy + rows * (ch + sy) - sy <= ih / 2 {
                ih / 2
            } else if oy + rows * (ch + sy) - sy + ch <= ih {
                ch
            } else {
                return Err(err(format!("dual-mask {cols}×{rows} cells of {cw}×{ch} exceed the {iw}×{ih} image")));
            }
        } else {
            0
        };
        let needs_shape = alpha_mask.is_some() || sheet.outline.is_some() || sheet.resize.is_some();
        let mut cut = |x: u32, y: u32| -> Result<(Option<Cut>, [u32; 4]), DescError> {
            let image = all.filter(|_| pixels).map(|f| match f {
                Frames::Rgba(frames) if dual_mask && !needs_shape => {
                    let mut stacked = RgbaImage::new(cw, ch * 2);
                    stacked.blit(&frames[frame], x, y, cw, ch, 0, 0);
                    stacked.blit(&frames[frame], x, y + dual_light_dy, cw, ch, 0, ch);
                    Ok(Cut::Rgba(stacked))
                }
                Frames::Rgba(frames) if !needs_shape => Ok(Cut::RgbaSlice {
                    image: frames[frame].clone(),
                    x,
                    y,
                    w: cw,
                    h: ch,
                }),
                Frames::Rgba(frames) => Ok(Cut::Rgba(shape(frames[frame].crop(x, y, cw, ch)))),
                Frames::Indexed { .. } if in_colours || dual_mask => {
                    if dual_mask && !needs_shape {
                        let mut stacked = RgbaImage::new(cw, ch * 2);
                        for j in 0..ch {
                            for i in 0..cw {
                                stacked.put(i, j, f.pixel(frame, x + i, y + j));
                                stacked.put(i, j + ch, f.pixel(frame, x + i, y + dual_light_dy + j));
                            }
                        }
                        Ok(Cut::Rgba(stacked))
                    } else {
                        Ok(Cut::Rgba(shape(RgbaImage::from_fn(cw, ch, |i, j| f.pixel(frame, x + i, y + j)))))
                    }
                }
                Frames::Indexed { frames, rows } => {
                    let key = (source.clone(), frame, [x, y, cw, ch], None);
                    let src_img = &frames[frame];
                    let row = rows[frame].clone();
                    if x == 0 && y == 0 && cw == src_img.width && ch == src_img.height && alpha_mask.is_none() {
                        Ok(Cut::Indexed { image: src_img.clone(), row, key })
                    } else {
                        let image = if x == 0 && y == 0 && cw == src_img.width && ch == src_img.height {
                            shared.entry(key.clone()).or_insert_with(|| src_img.clone()).clone()
                        } else {
                            shared.entry(key.clone()).or_insert_with(|| std::sync::Arc::new(src_img.crop(x, y, cw, ch))).clone()
                        };
                        match alpha_mask {
                            Some(mask) => mask.indexed(image, row, key, self.remap(&sheet.image), shared).map_err(&err),
                            None => Ok(Cut::Indexed { image, row, key }),
                        }
                    }
                }
            }).transpose()?;
            let sample_box = match all_blank {
                Some(Frames::Rgba(blank)) => opaque_box(&shape(blank[frame].crop(x, y, cw, ch))).unwrap_or_default(),
                Some(f @ Frames::Indexed { .. }) if in_colours => opaque_box(&shape(RgbaImage::from_fn(cw, ch, |i, j| f.pixel(frame, x + i, y + j)))).unwrap_or_default(),
                Some(Frames::Indexed { frames, rows }) => {
                    opaque_box_indexed(&frames[frame], &rows[frame], x, y, cw, ch).unwrap_or_default()
                }
                None => [0, 0, gw, gh],
            };
            Ok((image, sample_box))
        };
        let mut sprites = Vec::new();
        for i in 0..cols * rows {
            if sheet.only.as_ref().is_some_and(|o| !o.contains(&i)) {
                continue;
            }
            let (c, r) = (i % cols, i / cols);
            let at = |[ox, oy]: [u32; 2]| (ox + c * (cw + sx), oy + r * (ch + sy));
            let (x, y) = at(sheet.origin);
            let (image, sample_box) = cut(x, y)?;
            let scaled = sheet.scaled_origin.map(|o| {
                let (x, y) = at(o);
                cut(x, y)
            }).transpose()?;
            let marked = match (sheet.anchor_marks, all) {
                (Some(mark), Some(f)) => anchor_marked(f, frame, (iw, ih), (x, y), (cw, ch), mark),
                _ => None,
            };
            let [ax, ay] = marked.unwrap_or(sheet.anchor);
            let anchor = (ax - grow as i32, ay - grow as i32);
            sprites.push(SlicedSprite { index: i, image, size: (gw, gh), anchor, sample_box, sample_origin: [x, y], scaled });
        }
        Ok(Sliced { sprites, cells: cols * rows })
    }

    /// The remapped range of image `name`'s indexed sprites (`remap = [lo,
    /// hi]`, default none; see `tile_render_shared::SpriteDesc::remap`).
    fn remap(&self, name: &str) -> u32 {
        let r = self.images.get(name).and_then(|i| i.options.get("remap")).and_then(toml::Value::as_array);
        let n = |i: usize| r.and_then(|r| r.get(i)).and_then(toml::Value::as_integer).unwrap_or(0).clamp(0, 256) as u32;
        tile_render_shared::remap_range(n(0), n(1))
    }

    /// The frames of image `name` (`blank`: as the load that finds boxes
    /// makes them): indexed where the loader can make them so (see
    /// [`ImageLoader::indexed`]) and the image does not say `indexed =
    /// false`, else colours.
    fn load_any(&self, loader: &dyn ImageLoader, name: &str, img: &ImageDesc, blank: bool) -> Result<Frames, DescError> {
        let generated = GENERATED.iter().any(|p| img.source.starts_with(p));
        let wanted = img.options.get("indexed").and_then(toml::Value::as_bool).unwrap_or(true);
        if !generated && wanted {
            let options = self.image_options(img, blank);
            let image_error = |message: String| DescError::Image { name: name.to_owned(), message };
            if let Some(shared_frames) = loader.indexed_shared(&img.source, &options).map_err(image_error)? {
                let mut rows: Vec<std::sync::Arc<Vec<u32>>> = Vec::with_capacity(shared_frames.len());
                let mut pixel_arcs: Vec<std::sync::Arc<IndexImage>> = Vec::with_capacity(shared_frames.len());
                let mut last_pal: Option<&[[u8; 4]]> = None;
                for f in &shared_frames {
                    pixel_arcs.push(f.pixels.clone());
                    if last_pal.is_some_and(|p| p == f.palette.as_slice()) {
                        if let Some(r) = rows.last() {
                            rows.push(r.clone());
                            continue;
                        }
                    }
                    let mut row: Vec<u32> = f.palette.iter().map(|&c| tile_render::atlas::palette_entry(c)).collect();
                    row.resize(tile_render_shared::PALETTE_SIZE as usize, 0);
                    match rows.last().filter(|r| ***r == row) {
                        Some(r) => rows.push(r.clone()),
                        None => rows.push(std::sync::Arc::new(row)),
                    }
                    last_pal = Some(f.palette.as_slice());
                }
                return Ok(Frames::Indexed { frames: std::sync::Arc::new(pixel_arcs), rows });
            }
        }
        let imgs = self.load_frames(loader, name, img, blank)?;
        Ok(Frames::Rgba(std::sync::Arc::new(imgs.into_iter().map(std::sync::Arc::new).collect())))
    }

    /// Reuses already-decoded indexed pixel buffers when computing `blank`
    /// frames if the loader supplies [`ImageLoader::indexed_palettes`].
    fn load_blank_reusing(
        &self,
        loader: &dyn ImageLoader,
        name: &str,
        img: &ImageDesc,
        normal: Option<&Frames>,
    ) -> Result<Frames, DescError> {
        if let Some(Frames::Indexed { frames, .. }) = normal {
            let generated = GENERATED.iter().any(|p| img.source.starts_with(p));
            let wanted = img.options.get("indexed").and_then(toml::Value::as_bool).unwrap_or(true);
            if !generated && wanted {
                let options = self.image_options(img, true);
                let image_error = |message: String| DescError::Image { name: name.to_owned(), message };
                if let Some(palettes) = loader.indexed_palettes(&img.source, &options).map_err(image_error)? {
                    if palettes.len() == frames.len() {
                        let mut rows: Vec<std::sync::Arc<Vec<u32>>> = Vec::with_capacity(palettes.len());
                        let mut last_pal: Option<&[[u8; 4]]> = None;
                        for pal in &palettes {
                            if last_pal.is_some_and(|p| p == pal.as_slice()) {
                                if let Some(r) = rows.last() {
                                    rows.push(r.clone());
                                    continue;
                                }
                            }
                            let mut row: Vec<u32> = pal.iter().map(|&c| tile_render::atlas::palette_entry(c)).collect();
                            row.resize(tile_render_shared::PALETTE_SIZE as usize, 0);
                            match rows.last().filter(|r| ***r == row) {
                                Some(r) => rows.push(r.clone()),
                                None => rows.push(std::sync::Arc::new(row)),
                            }
                            last_pal = Some(pal.as_slice());
                        }
                        return Ok(Frames::Indexed { frames: frames.clone(), rows });
                    }
                }
            }
        }
        self.load_any(loader, name, img, true)
    }

    /// The loader options of `img` (`blank`: for the load that finds boxes).
    fn image_options(&self, img: &ImageDesc, blank: bool) -> toml::Table {
        let mut options = self.loader.clone();
        options.extend(img.options.clone());
        // (`blank` is no loader option.)
        let image_blank = match options.remove("blank") {
            Some(toml::Value::Table(table)) => table,
            _ => toml::Table::new(),
        };
        if blank {
            options.extend(self.blank_loader.clone());
            options.extend(image_blank);
        }
        options
    }

    fn compile_with(&self, loader: &dyn ImageLoader, max_page: u32, pixels: bool, cache: Option<&mut SheetCache>) -> Result<Compiled, DescError> {
        self.compile_full(loader, page_size(self.largest_sprite(), max_page), pixels, cache, None, HashMap::new(), HashMap::new(), 1)
    }

    /// Parallel counterpart of [`Description::compile`] when `loader` is `Sync`:
    /// Stage 1 decodes unique images, blank palettes, procedural art, and fonts
    /// across worker threads (lock-free via `std::thread::scope`), and Stage 2
    /// performs deterministic shelf packing identical to sequential `compile`.
    pub fn compile_parallel<L: ImageLoader + Sync>(&self, loader: &L, max_page: u32) -> Result<Compiled, DescError> {
        self.compile_with_threads(loader, max_page, default_threads())
    }

    /// Like [`Description::compile_parallel`], bounding worker threads to
    /// `max_threads` (`<= 1` runs strictly single-threaded with zero
    /// `std::thread::scope` spawns).
    pub fn compile_with_threads<L: ImageLoader + Sync>(&self, loader: &L, max_page: u32, max_threads: usize) -> Result<Compiled, DescError> {
        let threads = effective_threads(max_threads);
        let preloaded = self.preload_images_parallel(loader, true, threads, None)?;
        self.compile_full(loader, page_size(self.largest_sprite(), max_page), true, None, None, preloaded, HashMap::new(), threads)
    }

    /// Parallel counterpart of [`Description::compile_growing`] when `loader` is
    /// `Sync`: decodes unique images in parallel, then packs deterministically.
    pub fn compile_growing_parallel<L: ImageLoader + Sync>(&self, loader: &L, max_page: u32, pixels: bool) -> Result<(Compiled, Growing), DescError> {
        self.compile_growing_with_threads(loader, max_page, pixels, default_threads())
    }

    /// Like [`Description::compile_growing_parallel`], bounding worker threads
    /// to `max_threads` (`<= 1` runs strictly single-threaded with zero
    /// `std::thread::scope` spawns; when `pixels == false && max_threads > 1`,
    /// `loader.sizes()` runs in parallel via `preload_sizes_parallel`).
    pub fn compile_growing_with_threads<L: ImageLoader + Sync>(
        &self,
        loader: &L,
        max_page: u32,
        pixels: bool,
        max_threads: usize,
    ) -> Result<(Compiled, Growing), DescError> {
        let threads = effective_threads(max_threads);
        let page_size = page_size(self.largest_sprite(), max_page);
        let preloaded = self.preload_images_parallel(loader, pixels, threads, None)?;
        let preloaded_sizes = if !pixels && threads > 1 {
            self.preload_sizes_parallel(loader, threads)?
        } else {
            HashMap::new()
        };
        let mut growing = Growing {
            pixels,
            page_size,
            shelves: (Shelves::new(page_size), Shelves::new(page_size)),
            texels: FastMap::default(),
            rows: FastMap::default(),
            grid: self.grid.clone(),
            loader: self.loader.clone(),
            blank_loader: self.blank_loader.clone(),
            patterns: self.layers.iter().map(|l| l.sets.iter().filter(|p| p.ends_with('*')).cloned().collect()).collect(),
            seen: FastSet::default(),
            sheet_len: HashMap::new(),
            font_sources: Vec::new(),
            base_sheets: FastMap::default(),
            base_font_sheets: FastMap::default(),
            state_hash: 0,
        };
        let mut compiled = self.compile_full(loader, page_size, pixels, None, Some(&mut growing), preloaded, preloaded_sizes, threads)?;
        for (layer, patterns) in compiled.layers.iter_mut().zip(&growing.patterns) {
            if layer.palette_bits > 0 && !patterns.is_empty() {
                layer.index_bits = GROWING_INDEX_BITS;
                layer.palette_bits = layer.palette_bits.max(GROWING_PALETTE_BITS);
            }
        }
        growing.state_hash = growing.compute_initial_state_hash(&compiled);
        Ok((compiled, growing))
    }

    /// Differentially compiles `self` on top of an already-compiled immutable
    /// base (`base_compiled`, `base_growing`): unchanged sheets (matched by
    /// `(loader.identity(), sheet_content_hash)`) reuse their existing
    /// descriptors on immutable base pages `0..base_pages` / `0..base_index_pages`
    /// with zero re-decode and zero re-upload, while changed/new sheets pack
    /// onto overlay pages via `Shelves::starting_at_page` into an
    /// [`tile_render::AtlasOverlay`].
    pub fn compile_overlay_from_base<L: ImageLoader + Sync>(
        &self,
        base_compiled: &Compiled,
        base_growing: &Growing,
        loader: &L,
        max_page: u32,
        max_threads: usize,
    ) -> Result<CompiledOverlay, DescError> {
        let threads = effective_threads(max_threads);
        let page_size = page_size(self.largest_sprite(), max_page);
        let can_reuse = base_growing.pixels && base_growing.page_size == page_size;
        let base_pages = if can_reuse { base_growing.shelves.0.pages } else { 0 };
        let base_index_pages = if can_reuse { base_growing.shelves.1.pages } else { 0 };

        // Determine which image sheets and font_sheets will hit `base_growing`
        // so `preload_images_parallel` skips decoding unchanged base files.
        let globals_hash = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            hash_toml_table(&self.loader, &mut h);
            hash_toml_table(&self.blank_loader, &mut h);
            h.finish()
        };
        let mut skip_sheets: HashSet<String> = HashSet::new();
        let mut skip_font_sheets: HashSet<String> = HashSet::new();
        if can_reuse && (!base_growing.base_sheets.is_empty() || !base_growing.base_font_sheets.is_empty()) {
            let mut ident_cache: FastMap<String, String> = FastMap::default();
            let mut ident_of = |img_name: &str| -> String {
                if let Some(id) = ident_cache.get(img_name) {
                    return id.clone();
                }
                let val = match self.images.get(img_name) {
                    Some(img) if !GENERATED.iter().any(|p| img.source.starts_with(p)) => {
                        let options = self.image_options(img, false);
                        loader.identity(&img.source, &options)
                    }
                    Some(img) => img.source.clone(),
                    None => String::new(),
                };
                ident_cache.insert(img_name.to_owned(), val.clone());
                val
            };
            for (name, sheet) in &self.sheets {
                if sheet.sprite.is_some() {
                    continue;
                }
                let ident = ident_of(&sheet.image);
                let pal_ident = sheet.palette_image.as_deref().map(&mut ident_of).unwrap_or_default();
                let chash = self.sheet_content_hash(sheet, globals_hash, &ident, &pal_ident);
                if let Some(entry) = base_growing.base_sheets.get(&chash) {
                    let valid = entry.sprites.iter().all(|&(_, sid, twin)| {
                        let ok_one = |id: SpriteId| {
                            base_compiled.atlas.sprites.get(id.0 as usize).is_some_and(|s| {
                                if s.palette == 0 { s.page < base_pages } else { s.page < base_index_pages }
                            })
                        };
                        ok_one(sid) && twin.is_none_or(ok_one)
                    });
                    if valid {
                        skip_sheets.insert(name.clone());
                    }
                }
            }
            for (name, fs) in &self.font_sheets {
                let ident = ident_of(&fs.image);
                let chash = self.font_sheet_content_hash(fs, globals_hash, &ident);
                if let Some(entry) = base_growing.base_font_sheets.get(&chash) {
                    let valid = entry.iter().all(|&(_, sid)| {
                        base_compiled.atlas.sprites.get(sid.0 as usize).is_some_and(|s| {
                            if s.palette == 0 { s.page < base_pages } else { s.page < base_index_pages }
                        })
                    });
                    if valid {
                        skip_font_sheets.insert(name.clone());
                    }
                }
            }
        }

        let skip_ref = (!skip_sheets.is_empty() || !skip_font_sheets.is_empty()).then_some((&skip_sheets, &skip_font_sheets));
        let preloaded = self.preload_images_parallel(loader, true, threads, skip_ref)?;

        let mut placer = Placer::starting_at(page_size, true, base_pages, base_index_pages);
        let mut sprites: FastMap<String, SpriteId> = FastMap::default();
        let mut sheet_len: HashMap<String, u32> = HashMap::new();
        let mut seen: FastSet<u64> = FastSet::default();
        let mut base_sheets: FastMap<u64, BaseSheetEntry> = FastMap::default();
        let mut base_font_sheets: FastMap<u64, Vec<(i32, SpriteId)>> = FastMap::default();

        let overlay_reuse = can_reuse.then_some(OverlayBaseRef {
            base_compiled,
            base_growing,
            base_pages,
            base_index_pages,
        });
        self.add_sheets(
            loader,
            &mut placer,
            None,
            &mut sprites,
            &mut sheet_len,
            None,
            None,
            None,
            Some(&mut seen),
            preloaded,
            HashMap::new(),
            threads,
            overlay_reuse,
            Some((&mut base_sheets, &mut base_font_sheets)),
        )?;

        let (named, palette_rows) = self.palette_rows(loader)?;
        let Placer { target, mut own, texels, rows, unavailable, .. } = placer;
        let (shelves, placed_sprites, pending_blits) = match target {
            Target::Pixels { rgba, index, blits, sprites } => ((rgba, index), sprites, blits),
            Target::Sizes(_) => unreachable!("overlay compile always has pixels"),
        };
        let named_palettes = (own.len() / tile_render_shared::PALETTE_SIZE as usize) as u32;
        own.extend_from_slice(&named[tile_render_shared::PALETTE_SIZE as usize..]);
        let blits = coalesce_pending_blits_parallel(pending_blits, threads);

        let mut overlay = AtlasOverlay {
            base_pages,
            base_index_pages,
            pages: shelves.0.pages,
            index_pages: shelves.1.pages,
            sprites: placed_sprites,
            blits,
            palettes: own,
            named_palettes,
        };
        trim::trim_overlay_blank(&mut overlay, threads);

        let (fonts, font_sources) = self.load_fonts_with_sources(loader, |_| false);
        let mut growing = Growing {
            pixels: true,
            page_size,
            shelves,
            texels,
            rows,
            grid: self.grid.clone(),
            loader: self.loader.clone(),
            blank_loader: self.blank_loader.clone(),
            patterns: self.layers.iter().map(|l| l.sets.iter().filter(|p| p.ends_with('*')).cloned().collect()).collect(),
            seen,
            sheet_len: sheet_len.clone(),
            font_sources,
            base_sheets,
            base_font_sheets,
            state_hash: 0,
        };

        let atlas = tile_render::Atlas {
            page_size,
            pages: Vec::new(),
            index_pages: Vec::new(),
            sprites: overlay.sprites.clone(),
            palettes: overlay.palettes.clone(),
            named_palettes: overlay.named_palettes,
        };
        let mut compiled = self.finish_compiled(atlas, sprites, &sheet_len, fonts, palette_rows, unavailable)?;
        for (layer, patterns) in compiled.layers.iter_mut().zip(&growing.patterns) {
            if layer.palette_bits > 0 && !patterns.is_empty() {
                layer.index_bits = GROWING_INDEX_BITS;
                layer.palette_bits = layer.palette_bits.max(GROWING_PALETTE_BITS);
            }
        }
        growing.state_hash = growing.compute_initial_state_hash(&compiled);
        Ok(CompiledOverlay { compiled, growing, overlay, base_generation: 0 })
    }

    /// Preloads needed images (from both `sheets` and `font_sheets`) in parallel
    /// when `loader: Sync`, using dynamic work-stealing across threads.
    fn preload_images_parallel<L: ImageLoader + Sync>(
        &self,
        loader: &L,
        pixels: bool,
        max_threads: usize,
        skip: Option<(&HashSet<String>, &HashSet<String>)>,
    ) -> Result<HashMap<(String, bool), Frames>, DescError> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let threads = effective_threads(max_threads);
        if threads <= 1 {
            return Ok(HashMap::new());
        }
        let mut needed: Vec<(String, bool)> = Vec::new();
        let mut seen_img: HashSet<(String, bool)> = HashSet::new();
        for (name, sheet) in &self.sheets {
            if skip.is_some_and(|(s, _)| s.contains(name)) {
                continue;
            }
            if sheet.sprite.is_some() || sheet.image.is_empty() {
                continue;
            }
            if pixels || sheet.anchor_marks.is_some() {
                if seen_img.insert((sheet.image.clone(), false)) {
                    needed.push((sheet.image.clone(), false));
                }
            }
            if pixels && sheet.sample_from == SampleFrom::Box {
                if seen_img.insert((sheet.image.clone(), true)) {
                    needed.push((sheet.image.clone(), true));
                }
            }
        }
        if pixels {
            for (name, fs) in &self.font_sheets {
                if skip.is_some_and(|(_, f)| f.contains(name)) {
                    continue;
                }
                if !fs.image.is_empty() && seen_img.insert((fs.image.clone(), false)) {
                    needed.push((fs.image.clone(), false));
                }
            }
        }
        let normal_names: Vec<String> = needed.iter().filter(|(n, b)| !b && self.images.contains_key(n)).map(|(n, _)| n.clone()).collect();
        let blank_names: Vec<String> = needed.iter().filter(|(n, b)| *b && self.images.contains_key(n)).map(|(n, _)| n.clone()).collect();
        let mut map: HashMap<(String, bool), Frames> = HashMap::with_capacity(normal_names.len() + blank_names.len());
        if normal_names.len() >= 2 {
            // Group image names sharing the same source (e.g. body/shadow/smoke
            // of one FLC, or keyed/opaque views of one PCX) so one worker decodes
            // the underlying file once and reuses its cache without locks.
            let mut groups: Vec<Vec<usize>> = Vec::new();
            let mut by_source: HashMap<&str, usize> = HashMap::new();
            for (i, name) in normal_names.iter().enumerate() {
                let src = self.images[name].source.as_str();
                if let Some(&gi) = by_source.get(src) {
                    groups[gi].push(i);
                } else {
                    let gi = groups.len();
                    by_source.insert(src, gi);
                    groups.push(vec![i]);
                }
            }
            let next = AtomicUsize::new(0);
            let names_ref = &normal_names;
            let groups_ref = &groups;
            let worker_count = threads.min(groups.len());
            let partials: Vec<Vec<(usize, Result<Frames, DescError>)>> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(worker_count);
                for _ in 0..worker_count {
                    let next = &next;
                    handles.push(scope.spawn(move || {
                        let mut local = Vec::new();
                        loop {
                            let gi = next.fetch_add(1, Ordering::Relaxed);
                            if gi >= groups_ref.len() {
                                break;
                            }
                            for &i in &groups_ref[gi] {
                                let name = &names_ref[i];
                                let img = &self.images[name];
                                local.push((i, self.load_any(loader, name, img, false)));
                            }
                        }
                        local
                    }));
                }
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let mut results: Vec<Option<Result<Frames, DescError>>> =
                (0..normal_names.len()).map(|_| None).collect();
            for local in partials {
                for (i, res) in local {
                    results[i] = Some(res);
                }
            }
            for (name, res) in normal_names.into_iter().zip(results) {
                match res {
                    Some(Ok(f)) => {
                        map.insert((name, false), f);
                    }
                    Some(Err(e)) if e.to_string().contains(CANCELLED) => return Err(e),
                    _ => {}
                }
            }
        }
        if !blank_names.is_empty() {
            let next = AtomicUsize::new(0);
            let names_ref = &blank_names;
            let map_ref = &map;
            let worker_count = threads.min(blank_names.len());
            let partials: Vec<Vec<(usize, Result<Frames, DescError>)>> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(worker_count);
                for _ in 0..worker_count {
                    let next = &next;
                    handles.push(scope.spawn(move || {
                        let mut local = Vec::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            if i >= names_ref.len() {
                                break;
                            }
                            let name = &names_ref[i];
                            let img = &self.images[name];
                            let normal = map_ref.get(&(name.clone(), false));
                            local.push((i, self.load_blank_reusing(loader, name, img, normal)));
                        }
                        local
                    }));
                }
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let mut results: Vec<Option<Result<Frames, DescError>>> =
                (0..blank_names.len()).map(|_| None).collect();
            for local in partials {
                for (i, res) in local {
                    results[i] = Some(res);
                }
            }
            for (name, res) in blank_names.into_iter().zip(results) {
                match res {
                    Some(Ok(f)) => {
                        map.insert((name, true), f);
                    }
                    Some(Err(e)) if e.to_string().contains(CANCELLED) => return Err(e),
                    _ => {}
                }
            }
        }
        Ok(map)
    }

    /// Preloads `loader.sizes()` in parallel for `pixels == false` layout-only
    /// compiles when `max_threads > 1` and `loader: Sync`.
    fn preload_sizes_parallel<L: ImageLoader + Sync>(
        &self,
        loader: &L,
        max_threads: usize,
    ) -> Result<HashMap<String, std::sync::Arc<Vec<(u32, u32)>>>, DescError> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let threads = effective_threads(max_threads);
        if threads <= 1 {
            return Ok(HashMap::new());
        }
        let mut needed: Vec<String> = Vec::new();
        let mut seen_img: HashSet<String> = HashSet::new();
        for sheet in self.sheets.values() {
            if sheet.sprite.is_some() || sheet.image.is_empty() || sheet.anchor_marks.is_some() {
                continue;
            }
            if self.images.contains_key(&sheet.image) && seen_img.insert(sheet.image.clone()) {
                needed.push(sheet.image.clone());
            }
        }
        for fs in self.font_sheets.values() {
            if !fs.image.is_empty() && self.images.contains_key(&fs.image) && seen_img.insert(fs.image.clone()) {
                needed.push(fs.image.clone());
            }
        }
        if needed.len() < 2 {
            return Ok(HashMap::new());
        }
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut by_source: HashMap<&str, usize> = HashMap::new();
        for (i, name) in needed.iter().enumerate() {
            let src = self.images[name].source.as_str();
            if let Some(&gi) = by_source.get(src) {
                groups[gi].push(i);
            } else {
                let gi = groups.len();
                by_source.insert(src, gi);
                groups.push(vec![i]);
            }
        }
        let next = AtomicUsize::new(0);
        let names_ref = &needed;
        let groups_ref = &groups;
        let worker_count = threads.min(groups.len());
        let partials: Vec<Vec<(usize, Result<Vec<(u32, u32)>, DescError>)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                let next = &next;
                handles.push(scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let gi = next.fetch_add(1, Ordering::Relaxed);
                        if gi >= groups_ref.len() {
                            break;
                        }
                        for &i in &groups_ref[gi] {
                            let name = &names_ref[i];
                            let img = &self.images[name];
                            local.push((i, self.frame_sizes(loader, name, img)));
                        }
                    }
                    local
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut results: Vec<Option<Result<Vec<(u32, u32)>, DescError>>> =
            (0..needed.len()).map(|_| None).collect();
        for local in partials {
            for (i, res) in local {
                results[i] = Some(res);
            }
        }
        let mut map = HashMap::with_capacity(needed.len());
        for (name, res) in needed.into_iter().zip(results) {
            match res {
                Some(Ok(sz)) => {
                    map.insert(name, std::sync::Arc::new(sz));
                }
                Some(Err(e)) if e.to_string().contains(CANCELLED) => return Err(e),
                _ => {}
            }
        }
        Ok(map)
    }

    /// Pre-generates procedural (`GENERATED`) images in parallel (no `ImageLoader`
    /// needed, so this runs automatically when `max_threads > 1`).
    fn preload_generated_parallel(&self, pixels: bool, loaded: &mut HashMap<(String, bool), Frames>, max_threads: usize) {
        let threads = effective_threads(max_threads);
        if !pixels || threads <= 1 {
            return;
        }
        let mut todo: Vec<String> = Vec::new();
        let mut seen_gen: HashSet<String> = HashSet::new();
        for img_name in self
            .sheets
            .values()
            .filter(|s| s.sprite.is_none() && !s.image.is_empty())
            .map(|s| s.image.as_str())
            .chain(self.font_sheets.values().filter(|f| !f.image.is_empty()).map(|f| f.image.as_str()))
        {
            if loaded.contains_key(&(img_name.to_owned(), false)) {
                continue;
            }
            if let Some(img) = self.images.get(img_name) {
                if GENERATED.iter().any(|p| img.source.starts_with(p)) && seen_gen.insert(img_name.to_owned()) {
                    todo.push(img_name.to_owned());
                }
            }
        }
        if todo.len() < 4 {
            return;
        }
        let mut results: Vec<Option<RgbaImage>> = (0..todo.len()).map(|_| None).collect();
        let chunk = todo.len().div_ceil(threads);
        std::thread::scope(|scope| {
            for (in_chunk, out_chunk) in todo.chunks(chunk).zip(results.chunks_mut(chunk)) {
                scope.spawn(move || {
                    for (name, slot) in in_chunk.iter().zip(out_chunk.iter_mut()) {
                        if let Some(Ok(img)) = Self::generate_image(&self.images[name].source) {
                            *slot = Some(img);
                        }
                    }
                });
            }
        });
        for (name, img) in todo.into_iter().zip(results) {
            if let Some(img) = img {
                loaded.insert((name, false), Frames::Rgba(std::sync::Arc::new(vec![std::sync::Arc::new(img)])));
            }
        }
    }

    /// A whole compile ([`Description::compile_with`]); with `growing`, the
    /// state to grow it from is kept there (where the next sprites go, the
    /// sheets compiled, shared pixels and palette rows).
    #[allow(clippy::too_many_arguments)]
    fn compile_full(
        &self,
        loader: &dyn ImageLoader,
        page_size: u32,
        pixels: bool,
        cache: Option<&mut SheetCache>,
        growing: Option<&mut Growing>,
        preloaded: HashMap<(String, bool), Frames>,
        preloaded_sizes: HashMap<String, std::sync::Arc<Vec<(u32, u32)>>>,
        max_threads: usize,
    ) -> Result<Compiled, DescError> {
        let mut placer = Placer::new(page_size, pixels);
        let mut sprites: FastMap<String, SpriteId> = FastMap::default();
        let mut sheet_len: HashMap<String, u32> = HashMap::new();
        let mut seen = growing.as_ref().map(|_| FastSet::default());
        let mut base_sheets = growing.as_ref().map(|_| FastMap::<u64, BaseSheetEntry>::default());
        let mut base_font_sheets = growing.as_ref().map(|_| FastMap::<u64, Vec<(i32, SpriteId)>>::default());
        let record_base = match (&mut base_sheets, &mut base_font_sheets) {
            (Some(bs), Some(bfs)) => Some((bs, bfs)),
            _ => None,
        };
        self.add_sheets(
            loader,
            &mut placer,
            None,
            &mut sprites,
            &mut sheet_len,
            None,
            cache,
            None,
            seen.as_mut(),
            preloaded,
            preloaded_sizes,
            max_threads,
            None,
            record_base,
        )?;
        // The palette table: row 0, the sprites' own rows, the named ones.
        let (named, palette_rows) = self.palette_rows(loader)?;
        let Placer { target, own, texels, rows, unavailable, .. } = placer;
        let (shelves, mut atlas) = match target {
            Target::Pixels { rgba, index, blits, sprites: placed } => {
                let (pages, index_pages) = build_pages_parallel(page_size, rgba.pages, index.pages, blits, max_threads);
                let atlas = tile_render::Atlas {
                    page_size,
                    pages,
                    index_pages,
                    sprites: placed,
                    palettes: Vec::new(),
                    named_palettes: 1,
                };
                ((rgba, index), atlas)
            }
            Target::Sizes(placed) => (
                (Shelves::new(page_size), Shelves::new(page_size)),
                tile_render::Atlas { page_size, pages: Vec::new(), index_pages: Vec::new(), sprites: placed, palettes: Vec::new(), named_palettes: 1 },
            ),
        };
        atlas.named_palettes = (own.len() / tile_render_shared::PALETTE_SIZE as usize) as u32;
        atlas.palettes = own;
        atlas.palettes.extend_from_slice(&named[tile_render_shared::PALETTE_SIZE as usize..]);
        // What of each sprite draws nothing: left out of its drawn rectangle.
        if pixels {
            trim::trim_atlas_blank(&mut atlas, max_threads);
        }
        let (fonts, font_sources) = self.load_fonts_with_sources(loader, |_| false);
        if let Some(g) = growing {
            g.shelves = shelves;
            g.texels = texels;
            g.rows = rows;
            g.seen = seen.unwrap_or_default();
            g.sheet_len = sheet_len.clone();
            g.font_sources = font_sources;
            g.base_sheets = base_sheets.unwrap_or_default();
            g.base_font_sheets = base_font_sheets.unwrap_or_default();
        }
        self.finish_compiled(atlas, sprites, &sheet_len, fonts, palette_rows, unavailable)
    }

    fn finish_compiled(
        &self,
        atlas: tile_render::Atlas,
        sprites: FastMap<String, SpriteId>,
        sheet_len: &HashMap<String, u32>,
        fonts: Vec<(String, std::sync::Arc<tile_render::gpu_text::Face>)>,
        palette_rows: HashMap<String, u32>,
        unavailable: BTreeSet<u32>,
    ) -> Result<Compiled, DescError> {
        // Sets: explicit ones, plus an implicit single-frame set per sprite
        // (assigned in alphabetical sprite-name order for deterministic IDs).
        let mut sorted_sprites: Vec<(&String, SpriteId)> = sprites.iter().map(|(k, &v)| (k, v)).collect();
        sorted_sprites.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let mut sets = SpriteSets::default();
        let mut names_map: FastMap<std::sync::Arc<str>, (Option<SpriteId>, SpriteSetId)> =
            FastMap::with_capacity_and_hasher(sprites.len() + self.sets.len(), FastBuildHasher);
        let mut set_blend: FastMap<SpriteSetId, Blend> = FastMap::default();
        for &(name, sprite) in &sorted_sprites {
            let key: std::sync::Arc<str> = std::sync::Arc::from(name.as_str());
            names_map.insert(key, (Some(sprite), sets.single(sprite)));
        }
        for (name, set) in &self.sets {
            let blend = blend_of(set.blend).ok_or_else(|| DescError::Unknown { kind: "blend of set", name: name.clone() })?;
            let frames = set
                .frames
                .iter()
                .map(|f| sprites.get(f).copied().ok_or(DescError::Unknown { kind: "sprite", name: f.clone() }))
                .collect::<Result<Vec<_>, _>>()?;
            let id = sets.add(&frames);
            match names_map.get_mut(name.as_str()) {
                Some(entry) => entry.1 = id,
                None => {
                    names_map.insert(std::sync::Arc::from(name.as_str()), (None, id));
                }
            }
            set_blend.insert(id, blend);
        }

        // Pre-sort all names once so wildcard layer patterns resolve via O(log N)
        // binary search instead of O(L * N) full scans over `names_map`.
        let mut sorted_all_names: Vec<&str> = Vec::with_capacity(names_map.len());
        if self.layers.iter().any(|l| l.sets.iter().any(|p| p.ends_with('*'))) {
            sorted_all_names.extend(names_map.keys().map(std::sync::Arc::as_ref));
            sorted_all_names.sort_unstable();
        }
        let empty_delta_sheet_len: HashMap<String, u32> = HashMap::new();

        // Layers and their value tables.
        let mut layers = Vec::new();
        let mut values: HashMap<String, FastMap<std::sync::Arc<str>, u32>> = HashMap::new();
        for layer in &self.layers {
            let mut names: Vec<std::sync::Arc<str>> = Vec::new();
            for pattern in &layer.sets {
                if pattern.ends_with('*') {
                    for n in matching_sorted_pair(pattern, &sorted_all_names, sheet_len, &empty_delta_sheet_len) {
                        if let Some((k, _)) = names_map.get_key_value(n) {
                            names.push(k.clone());
                        }
                    }
                } else if let Some((k, _)) = names_map.get_key_value(pattern.as_str()) {
                    names.push(k.clone());
                } else {
                    return Err(DescError::Unknown { kind: "set", name: pattern.clone() });
                }
            }
            // Value 0 is always "nothing", so an all-zero layer is empty.
            let mut lut = vec![SpriteSetId::EMPTY];
            let layer_map = values.entry(layer.name.clone()).or_default();
            layer_map.reserve(names.len());
            for (i, n) in names.iter().enumerate() {
                let id = names_map[n.as_ref()].1;
                layer_map.insert(n.clone(), i as u32 + 1);
                lut.push(id);
            }
            let mut spec = LayerSpec::new(layer.name.clone(), lut);
            spec.offset = (layer.offset[0], layer.offset[1]);
            spec.ticks_per_frame = match layer.viewer_ms_per_frame {
                0 => layer.ticks_per_frame,
                ms => tile_render_shared::HOST_CLOCK | ms.min(!tile_render_shared::HOST_CLOCK),
            };
            spec.per_cell_phase = layer.per_cell_phase;
            spec.per_cell_offset = layer.per_cell_offset;
            spec.descending = layer.descending;
            spec.hidden = layer.hidden;
            spec.pass = layer.pass;
            spec.cull_offset = (layer.cull_offset[0], layer.cull_offset[1]);
            spec.blend = blend_of(layer.blend)
                .ok_or_else(|| DescError::Unknown { kind: "blend (scale denominator 1..=32) of layer", name: layer.name.clone() })?;
            // (Enough bits for every row, and row 0.)
            spec.category = layer.category;
            spec.palette_bits = if layer.palettes { (u32::BITS - (palette_rows.len() as u32).leading_zeros()).max(1) } else { 0 };
            if layers.last().is_some_and(|l: &LayerSpec| l.pass > spec.pass) {
                return Err(DescError::Unknown { kind: "pass order for layer", name: layer.name.clone() });
            }
            if layers.last().is_some_and(|l: &LayerSpec| l.pass == spec.pass && l.descending != spec.descending) {
                return Err(DescError::Unknown { kind: "column order (all layers of a pass must agree) for layer", name: layer.name.clone() });
            }
            layers.push(spec);
        }

        let compiled = Compiled {
            layout: match self.grid.layout {
                LayoutDesc::Orthogonal => Layout::Orthogonal,
                LayoutDesc::Staggered => Layout::Staggered,
            },
            step: (self.grid.step[0], self.grid.step[1]),
            color: match self.grid.color_bits {
                None => ColorModel::Direct,
                Some(bits @ 4..=7) => ColorModel::Quantized { bits },
                Some(bits) => return Err(DescError::Unknown { kind: "grid colour depth (4..=7 bits)", name: bits.to_string() }),
            },
            sprite_names: {
                let mut names = vec![String::new(); sprites.len()];
                for (n, id) in &sprites {
                    names[id.0 as usize] = n.clone();
                }
                SpriteNames::from_vec(names)
            },
            atlas,
            sets,
            layers,
            values: std::sync::Arc::new(values.into_iter().map(|(k, v)| (k, LayeredMap::from_map(v))).collect()),
            names: LayeredMap::from_map(names_map),
            set_blend: LayeredMap::from_map(set_blend),
            fonts,
            palette_rows: std::sync::Arc::new(palette_rows),
            unavailable: std::sync::Arc::new(unavailable),
        };
        Ok(compiled)
    }

    /// The font faces that load (logged if not), along with their `(source, index)`
    /// origins (`None` for the embedded fallback face), skipping `known` names.
    fn load_fonts_with_sources(
        &self,
        loader: &dyn ImageLoader,
        known: impl Fn(&str) -> bool,
    ) -> (
        Vec<(String, std::sync::Arc<tile_render::gpu_text::Face>)>,
        Vec<(String, Option<(String, u32)>)>,
    ) {
        let mut fonts = Vec::new();
        let mut sources = Vec::new();
        for (name, font) in self.fonts.iter().filter(|(n, _)| !known(n)) {
            let face = loader.font(&font.source).and_then(|data| tile_render::gpu_text::Face::parse(&data, font.index).map_err(|e| e.to_string()));
            match face {
                Ok(face) => {
                    fonts.push((name.clone(), std::sync::Arc::new(face)));
                    sources.push((name.clone(), Some((font.source.clone(), font.index))));
                }
                Err(e) => {
                    log::warn!("font {name:?} ({}): {e}", font.source);
                    render_errors::report(render_errors::Kind::MissingFont, &format!("font {name}"), format_args!("{}: {e}", font.source));
                }
            }
        }
        if !known(FALLBACK_FONT) {
            fonts.push((FALLBACK_FONT.into(), std::sync::Arc::new(fallback_font::face())));
            sources.push((FALLBACK_FONT.into(), None));
        }
        (fonts, sources)
    }

    /// Slices the sheets and places their sprites with `placer`, naming
    /// them in `sprites` (the cells drawn instead in views showing the
    /// world smaller after all of them, unnamed). `known`: the art this
    /// compile is appended to (its sprites are kept: a sheet whose sprites
    /// it has adds nothing, a sheet may cut parts of its sprites); `seen`:
    /// the keys of the sheets compiled before (skipped), this compile's
    /// added; `cache`: see [`SheetCache`].
    #[allow(clippy::too_many_arguments)]
    fn add_sheets(
        &self,
        loader: &dyn ImageLoader,
        placer: &mut Placer<'_>,
        known: Option<&Compiled>,
        sprites: &mut FastMap<String, SpriteId>,
        sheet_len: &mut HashMap<String, u32>,
        base_sheet_len: Option<&HashMap<String, u32>>,
        mut cache: Option<&mut SheetCache>,
        base_seen: Option<&FastSet<u64>>,
        mut seen: Option<&mut FastSet<u64>>,
        mut loaded: HashMap<(String, bool), Frames>,
        mut measured: HashMap<String, std::sync::Arc<Vec<(u32, u32)>>>,
        max_threads: usize,
        overlay_base: Option<OverlayBaseRef<'_>>,
        mut record_base: Option<(&mut FastMap<u64, BaseSheetEntry>, &mut FastMap<u64, Vec<(i32, SpriteId)>>)>,
    ) -> Result<(), DescError> {
        use std::sync::Arc;
        let pixels = placer.pixels;
        self.preload_generated_parallel(pixels, &mut loaded, max_threads);
        // Images are loaded when a sheet needs them, once per compile.
        let mut frames = |name: &str, blank: bool| -> Result<Frames, DescError> {
            if let Some(f) = loaded.get(&(name.to_owned(), blank)) {
                return Ok(f.clone());
            }
            let img = self.images.get(name).ok_or(DescError::Unknown { kind: "image", name: name.to_owned() })?;
            let f = if blank {
                let normal = loaded.get(&(name.to_owned(), false)).cloned();
                self.load_blank_reusing(loader, name, img, normal.as_ref())?
            } else {
                self.load_any(loader, name, img, false)?
            };
            loaded.insert((name.to_owned(), blank), f.clone());
            Ok(f)
        };
        let mut sizes = |name: &str| -> Result<Arc<Vec<(u32, u32)>>, DescError> {
            if let Some(s) = measured.get(name) {
                return Ok(s.clone());
            }
            let img = self.images.get(name).ok_or(DescError::Unknown { kind: "image", name: name.to_owned() })?;
            let s = Arc::new(self.frame_sizes(loader, name, img)?);
            measured.insert(name.to_owned(), s.clone());
            Ok(s)
        };
        // Cache resolved own palette rows for `SheetDesc::palette_image`.
        let mut pal_img_rows: HashMap<(String, usize), Option<Arc<Vec<u32>>>> = HashMap::new();
        // What each image stands for now: with its options (the sheet's
        // key), and its source alone (its indices).
        let mut identities: FastMap<(String, bool), Arc<str>> = FastMap::default();
        let mut identity = |name: &str, with_options: bool| -> Arc<str> {
            identities
                .entry((name.to_owned(), with_options))
                .or_insert_with(|| match self.images.get(name) {
                    Some(img) if !GENERATED.iter().any(|p| img.source.starts_with(p)) => {
                        let options = if with_options { self.image_options(img, false) } else { toml::Table::new() };
                        Arc::from(loader.identity(&img.source, &options))
                    }
                    Some(img) => Arc::from(img.source.as_str()),
                    None => Arc::from(""),
                })
                .clone()
        };
        let globals_hash = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            hash_toml_table(&self.loader, &mut h);
            hash_toml_table(&self.blank_loader, &mut h);
            h.finish()
        };
        let globals_str = cache.is_some().then(|| format!("{:?}|{:?}", self.loader, self.blank_loader));
        let mut kept: HashMap<String, std::sync::Arc<Sliced>> = HashMap::new();
        // The indices of the sheets kept from earlier compiles, for new sheets
        // of the same pixels to share.
        let mut shared: SharedTexels = FastMap::default();
        for sliced in cache.as_ref().and_then(|c| c.sheets.as_ref()).into_iter().flat_map(|s| s.values()) {
            for s in &sliced.sprites {
                for cut in [s.image.as_ref(), s.scaled.as_ref().and_then(|c| c.0.as_ref())].into_iter().flatten() {
                    if let Cut::Indexed { image, key, .. } = cut {
                        shared.entry(key.clone()).or_insert_with(|| image.clone());
                    }
                }
            }
        }
        // Reverse lookup of immutable base texels (`base_sprite_id -> Vec<TexelKey>`)
        // so reused base sprites register their texel keys for later aliases.
        let base_texels_by_id: FastMap<u32, Vec<TexelKey>> = match overlay_base {
            Some(ov) => {
                let mut m: FastMap<u32, Vec<TexelKey>> = FastMap::default();
                for (k, &sid) in &ov.base_growing.texels {
                    m.entry(sid.0).or_default().push(k.clone());
                }
                m
            }
            None => FastMap::default(),
        };
        // Lookup of base sprite `(blank, cuts)` by exact placement + palette row
        // so unchanged alias sheets pointing into immutable base pages keep
        // exact trim bounds without scanning base pixels.
        let base_trim_by_rect: FastMap<([u32; 9], Vec<u32>), (u32, u32)> = match overlay_base {
            Some(ov) => {
                let size = tile_render_shared::PALETTE_SIZE as usize;
                let mut m: FastMap<([u32; 9], Vec<u32>), (u32, u32)> = FastMap::default();
                for &s in &ov.base_compiled.atlas.sprites {
                    let on_base = if s.palette == 0 { s.page < ov.base_pages } else { s.page < ov.base_index_pages };
                    if !on_base {
                        continue;
                    }
                    let pal_vec = if s.palette != 0 {
                        let start = s.palette as usize * size;
                        ov.base_compiled.atlas.palettes.get(start..start + size).map(|sl| sl.to_vec()).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let key = ([s.page, s.atlas_x, s.atlas_y, s.width, s.height, s.remap, s.sampling, s.sampling_origin_x, s.sampling_origin_y], pal_vec);
                    m.entry(key).or_insert((s.blank, s.cuts));
                }
                m
            }
            None => FastMap::default(),
        };
        let mut base_palette_cache: FastMap<u32, Arc<Vec<u32>>> = FastMap::default();
        // Sprites with a twin for views showing the world smaller
        // (`scaled_origin`): either sliced fresh or reused from `overlay_base`.
        enum PendingTwin {
            Sliced { id: SpriteId, sliced: Arc<Sliced>, k: usize, scaling: u32, remap: u32, record_key: Option<(u64, usize)> },
            Reused { id: SpriteId, desc: tile_render_shared::SpriteDesc, unavailable: bool, record_key: Option<(u64, usize)> },
        }
        let mut twins: Vec<PendingTwin> = Vec::new();
        let existing = |name: &str| known.and_then(|k| k.sprite(name));
        // Sheets of images first, then those of parts of sprites (which may
        // be those of the first).
        let ordered = self.sheets.iter().filter(|(_, s)| s.sprite.is_none()).chain(self.sheets.iter().filter(|(_, s)| s.sprite.is_some()));
        for (sheet_name, sheet) in ordered {
            sheet.validate_alpha_mask().map_err(|message| DescError::Sheet { sheet: sheet_name.clone(), message })?;
            if sheet.sampling == Sampling::UiBackground && (sheet.resize.is_some() || sheet.outline.is_some()) {
                return Err(DescError::Sheet { sheet: sheet_name.clone(), message: "UI background sampling requires unresized source art without an outline".into() });
            }
            if sheet.palette_image.is_some() && sheet.sprite.is_none() {
                return Err(DescError::Sheet { sheet: sheet_name.clone(), message: "palette_image requires sprite (an alias sheet)".into() });
            }
            let sprite_name = |index: u32| match &sheet.group {
                Some(g) => format!("{g}/{}", sheet.first_index + index * sheet.index_stride),
                None => format!("{sheet_name}/{index}"),
            };
            let group = sheet.group.clone().unwrap_or_else(|| sheet_name.clone());
            let ident = identity(&sheet.image, true);
            let pal_ident = sheet.palette_image.as_deref().map(|p| identity(p, true)).unwrap_or_default();
            let content_hash = self.sheet_content_hash(sheet, globals_hash, &ident, &pal_ident);
            let seen_key = self.sheet_seen_hash(sheet_name, sheet, globals_hash, &ident, &pal_ident);
            if base_seen.is_some_and(|s| s.contains(&seen_key)) || seen.as_deref().is_some_and(|s| s.contains(&seen_key)) {
                continue;
            }
            if let Some(s) = seen.as_deref_mut() {
                s.insert(seen_key);
            }
            let key = globals_str.as_deref().map(|g| self.sheet_key(sheet, g, &ident, &pal_ident));
            let scaling = match sheet.scaling {
                SheetScaling::Scale => tile_render_shared::SHRINK,
                SheetScaling::ScaleKeepAnchor => tile_render_shared::SHRINK_KEEP_ANCHOR,
                SheetScaling::Keep => tile_render_shared::KEEP_SIZE,
            };
            // Parts of a sprite compiled before.
            if let Some(of) = &sheet.sprite {
                let err = |message: String| DescError::Sheet { sheet: sheet_name.clone(), message };
                let base_id = sprites.get(of).copied().or_else(|| existing(of)).ok_or_else(|| DescError::Unknown { kind: "sprite", name: of.clone() })?;
                let base = placer.sprite(base_id, known).ok_or_else(|| DescError::Unknown { kind: "sprite", name: of.clone() })?;
                if sheet.scaled_origin.is_some() || sheet.outline.is_some() || sheet.sample_from == SampleFrom::Box || !sheet.image.is_empty() || sheet.all_frames {
                    return Err(err("a sheet of a sprite's parts has no image, frames, scaled origin, outline or box sampling".into()));
                }
                let [cw, ch] = sheet.cell;
                let [ox, oy] = sheet.origin;
                let [sx, sy] = sheet.spacing;
                let fit = |total: u32, o: u32, c: u32, s: u32| if total < o + c { 0 } else { (total - o + s) / (c + s) };
                let [cols, rows] = sheet.grid.unwrap_or_else(|| [fit(base.width, ox, cw, sx), fit(base.height, oy, ch, sy)]);
                let base_unavailable = placer.unavailable(base_id, known);
                if cw == 0 || ch == 0 || cols == 0 || rows == 0 || ox + cols * (cw + sx) - sx > base.width || oy + rows * (ch + sy) - sy > base.height {
                    if base_unavailable {
                        let fallback = fallback_sliced(sheet);
                        for s in &fallback.sprites {
                            let name = sprite_name(s.index);
                            if existing(&name).is_some() {
                                continue;
                            }
                            let blank = pixels.then(|| Cut::Rgba(RgbaImage::new(s.size.0, s.size.1)));
                            let id = placer.add(&name, blank.as_ref(), s.size, s.anchor, scaling, s.sample_box, 0, known)?;
                            placer.unavailable.insert(id.0);
                            if sprites.insert(name.clone(), id).is_some() {
                                return Err(err(format!("sprite {name} defined twice")));
                            }
                        }
                        let prev = base_sheet_len.and_then(|b| b.get(&group)).copied().unwrap_or(0);
                        let len = sheet_len.entry(group).or_insert(prev);
                        *len = (*len).max(sheet.first_index + fallback.cells * sheet.index_stride);
                        continue;
                    }
                    return Err(err(format!("{cols}×{rows} cells of {cw}×{ch} from ({ox}, {oy}) do not fit sprite {of} ({}×{})", base.width, base.height)));
                }
                // Optional alternative palette image for indexed alias sheets.
                let mut alias_palette: Option<(u32, u32, Option<Arc<Vec<u32>>>)> = None;
                let mut fallback_rgba_source: Option<(String, Option<Frames>, bool)> = None;
                if let Some(pal_name) = &sheet.palette_image {
                    let pal_img = self.images.get(pal_name).ok_or_else(|| DescError::Unknown { kind: "image", name: pal_name.clone() })?;
                    if pixels {
                        if base.palette != 0 {
                            let pal_row_opt = if let Some(cached) = pal_img_rows.get(&(pal_name.clone(), sheet.frame)) {
                                Ok(cached.clone())
                            } else {
                                let generated = GENERATED.iter().any(|p| pal_img.source.starts_with(p));
                                let wanted = pal_img.options.get("indexed").and_then(toml::Value::as_bool).unwrap_or(true);
                                let resolved = if !generated && wanted {
                                    let options = self.image_options(pal_img, false);
                                    let image_error = |message: String| DescError::Image { name: pal_name.clone(), message };
                                    match loader.indexed_palettes(&pal_img.source, &options).map_err(image_error) {
                                        Ok(Some(pals)) => {
                                            if let Some(pal) = pals.get(sheet.frame) {
                                                let mut row: Vec<u32> = pal.iter().map(|&c| tile_render::atlas::palette_entry(c)).collect();
                                                row.resize(tile_render_shared::PALETTE_SIZE as usize, 0);
                                                Ok(Some(Arc::new(row)))
                                            } else {
                                                Err(err(format!("palette_image {pal_name:?} has no frame {}", sheet.frame)))
                                            }
                                        }
                                        Ok(None) => match frames(pal_name, false) {
                                            Ok(Frames::Indexed { rows, .. }) => rows
                                                .get(sheet.frame)
                                                .cloned()
                                                .map(Some)
                                                .ok_or_else(|| err(format!("palette_image {pal_name:?} has no frame {}", sheet.frame))),
                                            Ok(Frames::Rgba(_)) => Ok(None),
                                            Err(e) => Err(e),
                                        },
                                        Err(e) => Err(e),
                                    }
                                } else {
                                    Ok(None)
                                };
                                if let Ok(ref v) = resolved {
                                    pal_img_rows.insert((pal_name.clone(), sheet.frame), v.clone());
                                }
                                resolved
                            };
                            match pal_row_opt {
                                Ok(Some(row_arc)) => {
                                    let own = placer.intern_palette_row(&row_arc);
                                    alias_palette = Some((own, self.remap(pal_name), Some(row_arc)));
                                }
                                Ok(None) => {
                                    // Palette image is RGBA (e.g. masked or `indexed = false`); slice directly.
                                    match frames(pal_name, false) {
                                        Ok(f) => fallback_rgba_source = Some((pal_name.clone(), Some(f), false)),
                                        Err(e) if matches!(e, DescError::Image { .. }) && !e.to_string().contains(CANCELLED) => {
                                            log::error!("sheet {sheet_name}: {e}: its sprites are left clear");
                                            render_errors::report(e.render_error().0, &format!("sheet {}, left clear", render_errors::class_of(sheet_name)), format_args!("sheet {sheet_name}: {e}"));
                                            fallback_rgba_source = Some((pal_name.clone(), None, true));
                                        }
                                        Err(e) => return Err(e),
                                    }
                                }
                                Err(e) if matches!(e, DescError::Image { .. }) && !e.to_string().contains(CANCELLED) => {
                                    log::error!("sheet {sheet_name}: {e}: its sprites are left clear");
                                    render_errors::report(e.render_error().0, &format!("sheet {}, left clear", render_errors::class_of(sheet_name)), format_args!("sheet {sheet_name}: {e}"));
                                    fallback_rgba_source = Some((pal_name.clone(), None, true));
                                }
                                Err(e) => return Err(e),
                            }
                        } else {
                            // Base sprite is RGBA (loader did not produce indexed frames): slice from `palette_image` directly for exact pixels.
                            match frames(pal_name, false) {
                                Ok(f) => fallback_rgba_source = Some((pal_name.clone(), Some(f), false)),
                                Err(e) if matches!(e, DescError::Image { .. }) && !e.to_string().contains(CANCELLED) => {
                                    log::error!("sheet {sheet_name}: {e}: its sprites are left clear");
                                    render_errors::report(e.render_error().0, &format!("sheet {}, left clear", render_errors::class_of(sheet_name)), format_args!("sheet {sheet_name}: {e}"));
                                    fallback_rgba_source = Some((pal_name.clone(), None, true));
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                }
                let dual_mask = sheet.sampling == Sampling::SubpixelDualMask;
                let dual_origin_y = if dual_mask {
                    if base.height % 2 == 0 && oy + rows * (ch + sy) - sy <= base.height / 2 {
                        base.height / 2
                    } else {
                        0
                    }
                } else {
                    0
                };
                for i in (0..cols * rows).filter(|i| sheet.only.as_ref().is_none_or(|o| o.contains(i))) {
                    let name = sprite_name(i);
                    if existing(&name).is_some() {
                        continue;
                    }
                    let (c, r) = (i % cols, i / cols);
                    let (x, y) = (ox + c * (cw + sx), oy + r * (ch + sy));
                    let id = if let Some((ref pal_name, ref maybe_frames, is_clear)) = fallback_rgba_source {
                        let sx_src = base.sampling_origin_x + x;
                        let sy_src = base.sampling_origin_y + y;
                        let cut = if is_clear {
                            Some(Cut::Rgba(RgbaImage::new(cw, ch)))
                        } else {
                            match maybe_frames.as_ref() {
                                Some(Frames::Rgba(fs)) if sheet.frame < fs.len() => Some(Cut::RgbaSlice {
                                    image: fs[sheet.frame].clone(),
                                    x: sx_src,
                                    y: sy_src,
                                    w: cw,
                                    h: ch,
                                }),
                                Some(f @ Frames::Indexed { .. }) if sheet.frame < f.len() => {
                                    Some(Cut::Rgba(RgbaImage::from_fn(cw, ch, |ix, iy| f.pixel(sheet.frame, sx_src + ix, sy_src + iy))))
                                }
                                _ => return Err(err(format!("palette_image {pal_name:?} has no frame {}", sheet.frame))),
                            }
                        };
                        let id = placer.add(&name, cut.as_ref(), (cw, ch), (sheet.anchor[0], sheet.anchor[1]), scaling, [0, 0, cw, ch], 0, known)?;
                        if is_clear || placer.unavailable(base_id, known) {
                            placer.unavailable.insert(id.0);
                        }
                        let desc = placer.sprite_mut(id);
                        desc.sampling = sheet.sampling.flag();
                        if dual_mask {
                            desc.sampling_origin_x = 0;
                            desc.sampling_origin_y = dual_origin_y;
                        } else {
                            desc.sampling_origin_x = sx_src;
                            desc.sampling_origin_y = sy_src;
                        }
                        id
                    } else {
                        let mut desc = tile_render::atlas::sprite_at((base.page, base.atlas_x + x, base.atlas_y + y), (cw, ch), (sheet.anchor[0], sheet.anchor[1]));
                        let (pal_row, pal_remap, pal_vec_opt) = match &alias_palette {
                            Some((own, rm, vec_arc)) => (*own, *rm, vec_arc.as_ref().map(|v| v.as_slice())),
                            None => (base.palette, base.remap, None),
                        };
                        (desc.scaling, desc.palette, desc.remap) = (scaling, pal_row, pal_remap);
                        desc.sampling = sheet.sampling.flag();
                        if dual_mask {
                            desc.sampling_origin_x = 0;
                            desc.sampling_origin_y = dual_origin_y;
                        } else {
                            desc.sampling_origin_x = base.sampling_origin_x + x;
                            desc.sampling_origin_y = base.sampling_origin_y + y;
                        }
                        if let Some(ov) = overlay_base {
                            let on_base = if desc.palette == 0 { desc.page < ov.base_pages } else { desc.page < ov.base_index_pages };
                            if on_base {
                                let pal_vec = if let Some(sl) = pal_vec_opt {
                                    sl.to_vec()
                                } else if desc.palette != 0 {
                                    let sz = tile_render_shared::PALETTE_SIZE as usize;
                                    let start = desc.palette as usize * sz;
                                    placer.own.get(start..start + sz).map(|sl| sl.to_vec()).unwrap_or_default()
                                } else {
                                    Vec::new()
                                };
                                let tkey = ([desc.page, desc.atlas_x, desc.atlas_y, desc.width, desc.height, desc.remap, desc.sampling, desc.sampling_origin_x, desc.sampling_origin_y], pal_vec);
                                if let Some(&(blank, cuts)) = base_trim_by_rect.get(&tkey) {
                                    desc.blank = blank;
                                    desc.cuts = cuts;
                                }
                            }
                        }
                        let id = placer.alias(desc);
                        if placer.unavailable(base_id, known) { placer.unavailable.insert(id.0); }
                        id
                    };
                    if sprites.insert(name.clone(), id).is_some() {
                        return Err(err(format!("sprite {name} defined twice")));
                    }
                }
                let prev = base_sheet_len.and_then(|b| b.get(&group)).copied().unwrap_or(0);
                let len = sheet_len.entry(group).or_insert(prev);
                *len = (*len).max(sheet.first_index + cols * rows * sheet.index_stride);
                continue;
            }
            // Fast differential overlay reuse: if an unchanged image sheet already
            // resides on immutable base pages `0..base_pages` / `0..base_index_pages`,
            // reuse its sprite descriptors directly with zero decode and zero upload.
            if let Some(ov) = overlay_base {
                if let Some(base_entry) = ov.base_growing.base_sheets.get(&content_hash) {
                    let all_on_base = base_entry.sprites.iter().all(|&(_, sid, twin)| {
                        let ok_one = |id: SpriteId| {
                            ov.base_compiled.atlas.sprites.get(id.0 as usize).is_some_and(|s| {
                                if s.palette == 0 { s.page < ov.base_pages } else { s.page < ov.base_index_pages }
                            })
                        };
                        ok_one(sid) && twin.is_none_or(ok_one)
                    });
                    if all_on_base {
                        let pal_sz = tile_render_shared::PALETTE_SIZE as usize;
                        let mut recorded: Vec<(u32, SpriteId, Option<SpriteId>)> = Vec::with_capacity(base_entry.sprites.len());
                        for &(idx, old_sid, old_twin) in &base_entry.sprites {
                            let name = sprite_name(idx);
                            if existing(&name).is_some() {
                                continue;
                            }
                            let mut desc = ov.base_compiled.atlas.sprites[old_sid.0 as usize];
                            if desc.palette != 0 {
                                let old_row = desc.palette;
                                let row_arc = base_palette_cache
                                    .entry(old_row)
                                    .or_insert_with(|| {
                                        let start = old_row as usize * pal_sz;
                                        let mut v = ov.base_compiled.atlas.palettes.get(start..start + pal_sz).unwrap_or(&[]).to_vec();
                                        v.resize(pal_sz, 0);
                                        Arc::new(v)
                                    })
                                    .clone();
                                desc.palette = placer.intern_palette_row(&row_arc);
                            }
                            let id = placer.alias(desc);
                            if ov.base_compiled.unavailable.contains(&old_sid.0) {
                                placer.unavailable.insert(id.0);
                            }
                            if let Some(keys) = base_texels_by_id.get(&old_sid.0) {
                                for k in keys {
                                    placer.texels.entry(k.clone()).or_insert(id);
                                }
                            }
                            if sprites.insert(name.clone(), id).is_some() {
                                return Err(DescError::Sheet { sheet: sheet_name.clone(), message: format!("sprite {name} defined twice") });
                            }
                            let rec_idx = recorded.len();
                            recorded.push((idx, id, None));
                            if let Some(old_twin_id) = old_twin {
                                let mut tdesc = ov.base_compiled.atlas.sprites[old_twin_id.0 as usize];
                                if tdesc.palette != 0 {
                                    let old_row = tdesc.palette;
                                    let row_arc = base_palette_cache
                                        .entry(old_row)
                                        .or_insert_with(|| {
                                            let start = old_row as usize * pal_sz;
                                            let mut v = ov.base_compiled.atlas.palettes.get(start..start + pal_sz).unwrap_or(&[]).to_vec();
                                            v.resize(pal_sz, 0);
                                            Arc::new(v)
                                        })
                                        .clone();
                                    tdesc.palette = placer.intern_palette_row(&row_arc);
                                }
                                twins.push(PendingTwin::Reused {
                                    id,
                                    desc: tdesc,
                                    unavailable: ov.base_compiled.unavailable.contains(&old_twin_id.0),
                                    record_key: record_base.as_ref().map(|_| (content_hash, rec_idx)),
                                });
                            }
                        }
                        if let Some((ref mut bs, _)) = record_base {
                            bs.entry(content_hash).or_insert(BaseSheetEntry { cells: base_entry.cells, sprites: recorded });
                        }
                        let prev = base_sheet_len.and_then(|b| b.get(&group)).copied().unwrap_or(0);
                        let len = sheet_len.entry(group).or_insert(prev);
                        *len = (*len).max(sheet.first_index + base_entry.cells * sheet.index_stride);
                        continue;
                    }
                }
            }
            // A sheet whose image cannot be loaded or measured (corrupt or
            // unsupported PCX, say) keeps deterministic clear unavailable
            // placeholder sprites on BOTH `pixels = true` and `pixels = false`,
            // so bridge and native assign identical `SpriteId` tables and never
            // abort a `Whole` or `Addition` on one bad image. `CANCELLED` still
            // propagates as `Err`.
            let source_id = identity(&sheet.image, false);
            let mut slice = |pixels: bool| self.slice(sheet_name, sheet, pixels, &mut frames, &mut sizes, &mut shared, &source_id);
            let mut clear = false;
            let mut made = |cached: Option<&std::sync::Arc<Sliced>>| -> Result<std::sync::Arc<Sliced>, DescError> {
                if let Some(s) = cached { return Ok(s.clone()); }
                match slice(pixels) {
                    Ok(s) => Ok(std::sync::Arc::new(s)),
                    // (A compile given up stops here, see `StopWhen`.)
                    Err(e) if !e.to_string().contains(CANCELLED) => {
                        if pixels {
                            match slice(false) {
                                Ok(tables) => {
                                    log::error!("sheet {sheet_name}: {e}: its {} sprites are left clear", tables.sprites.len());
                                    render_errors::report(e.render_error().0, &format!("sheet {}, left clear", render_errors::class_of(sheet_name)), format_args!("sheet {sheet_name}: {e}"));
                                    clear = true;
                                    Ok(std::sync::Arc::new(tables))
                                }
                                Err(e2) if matches!(e2, DescError::Image { .. }) && !e2.to_string().contains(CANCELLED) => {
                                    let tables = fallback_sliced(sheet);
                                    log::error!("sheet {sheet_name}: {e}: sizes failed ({e2}); {} placeholder sprites left clear", tables.sprites.len());
                                    render_errors::report(e.render_error().0, &format!("sheet {}, left clear", render_errors::class_of(sheet_name)), format_args!("sheet {sheet_name}: {e}"));
                                    clear = true;
                                    Ok(std::sync::Arc::new(tables))
                                }
                                Err(e2) => Err(e2),
                            }
                        } else if matches!(e, DescError::Image { .. }) {
                            let tables = fallback_sliced(sheet);
                            log::error!("sheet {sheet_name}: {e}: {} placeholder sprites left clear", tables.sprites.len());
                            render_errors::report(e.render_error().0, &format!("sheet {}, left clear", render_errors::class_of(sheet_name)), format_args!("sheet {sheet_name}: {e}"));
                            clear = true;
                            Ok(std::sync::Arc::new(tables))
                        } else {
                            Err(e)
                        }
                    }
                    Err(e) => Err(e),
                }
            };
            let sliced = match (cache.as_deref_mut(), key) {
                (Some(cache), Some(key)) => {
                    let sliced = made(cache.sheets.as_ref().and_then(|c| c.get(&key)))?;
                    if !clear { kept.insert(key, sliced.clone()); }
                    sliced
                }
                _ => made(None)?,
            };
            let remap = self.remap(&sheet.image);
            let dual_mask = sheet.sampling == Sampling::SubpixelDualMask;
            let mut recorded: Vec<(u32, SpriteId, Option<SpriteId>)> = Vec::new();
            for (k, s) in sliced.sprites.iter().enumerate() {
                let name = sprite_name(s.index);
                // (Appended art: what is there already stays as it is.)
                if existing(&name).is_some() {
                    continue;
                }
                let packed_h = if dual_mask { s.size.1.saturating_mul(2) } else { s.size.1 };
                let blank = (clear && pixels).then(|| Cut::Rgba(RgbaImage::new(s.size.0, packed_h)));
                let id = placer.add(&name, blank.as_ref().or(s.image.as_ref()), (s.size.0, packed_h), s.anchor, scaling, s.sample_box, remap, known)?;
                if clear { placer.unavailable.insert(id.0); }
                let keep_dual_h = !placer.unavailable.contains(&id.0) || clear;
                let desc = placer.sprite_mut(id);
                desc.sampling = sheet.sampling.flag();
                if dual_mask {
                    if keep_dual_h {
                        desc.height = s.size.1;
                        desc.box_h = s.sample_box[3].min(s.size.1);
                    }
                    desc.sampling_origin_x = 0;
                    desc.sampling_origin_y = 0;
                } else {
                    desc.sampling_origin_x = s.sample_origin[0];
                    desc.sampling_origin_y = s.sample_origin[1];
                }
                let rec_idx = recorded.len();
                if !clear && record_base.is_some() {
                    recorded.push((s.index, id, None));
                }
                if s.scaled.is_some() {
                    twins.push(PendingTwin::Sliced {
                        id,
                        sliced: sliced.clone(),
                        k,
                        scaling,
                        remap,
                        record_key: (!clear && record_base.is_some()).then_some((content_hash, rec_idx)),
                    });
                }
                if sprites.insert(name.clone(), id).is_some() {
                    return Err(DescError::Sheet { sheet: sheet_name.clone(), message: format!("sprite {name} defined twice") });
                }
            }
            if !clear {
                if let Some((ref mut bs, _)) = record_base {
                    bs.entry(content_hash).or_insert(BaseSheetEntry { cells: sliced.cells, sprites: recorded });
                }
            }
            let prev = base_sheet_len.and_then(|b| b.get(&group)).copied().unwrap_or(0);
            let len = sheet_len.entry(group).or_insert(prev);
            *len = (*len).max(sheet.first_index + sliced.cells * sheet.index_stride);
        }
        // Native compact font sheets: one image lookup, one seen hash, and
        // zero per-glyph SheetDesc/RgbaImage allocations.
        for (fs_name, fs) in &self.font_sheets {
            let group = fs.group.as_deref().unwrap_or(fs_name.as_str());
            let ident = identity(&fs.image, true);
            let fs_content_hash = self.font_sheet_content_hash(fs, globals_hash, &ident);
            let seen_key = {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                fs_content_hash.hash(&mut h);
                group.hash(&mut h);
                h.finish()
            };
            if base_seen.is_some_and(|s| s.contains(&seen_key)) || seen.as_deref().is_some_and(|s| s.contains(&seen_key)) {
                continue;
            }
            if let Some(s) = seen.as_deref_mut() {
                s.insert(seen_key);
            }
            // Differential overlay reuse for unchanged font_sheets.
            if let Some(ov) = overlay_base {
                if let Some(base_glyphs) = ov.base_growing.base_font_sheets.get(&fs_content_hash) {
                    let all_on_base = base_glyphs.iter().all(|&(_, sid)| {
                        ov.base_compiled.atlas.sprites.get(sid.0 as usize).is_some_and(|s| {
                            if s.palette == 0 { s.page < ov.base_pages } else { s.page < ov.base_index_pages }
                        })
                    });
                    if all_on_base {
                        let pal_sz = tile_render_shared::PALETTE_SIZE as usize;
                        let mut recorded: Vec<(i32, SpriteId)> = Vec::with_capacity(base_glyphs.len());
                        let mut max_idx = 0u32;
                        for &(idx, old_sid) in base_glyphs {
                            let idx_u = idx as u32;
                            let name = format!("{group}/{idx_u}");
                            max_idx = max_idx.max(idx_u + 1);
                            if existing(&name).is_some() {
                                continue;
                            }
                            let mut desc = ov.base_compiled.atlas.sprites[old_sid.0 as usize];
                            if desc.palette != 0 {
                                let old_row = desc.palette;
                                let row_arc = base_palette_cache
                                    .entry(old_row)
                                    .or_insert_with(|| {
                                        let start = old_row as usize * pal_sz;
                                        let mut v = ov.base_compiled.atlas.palettes.get(start..start + pal_sz).unwrap_or(&[]).to_vec();
                                        v.resize(pal_sz, 0);
                                        Arc::new(v)
                                    })
                                    .clone();
                                desc.palette = placer.intern_palette_row(&row_arc);
                            }
                            let id = placer.alias(desc);
                            if ov.base_compiled.unavailable.contains(&old_sid.0) {
                                placer.unavailable.insert(id.0);
                            }
                            if let Some(keys) = base_texels_by_id.get(&old_sid.0) {
                                for k in keys {
                                    placer.texels.entry(k.clone()).or_insert(id);
                                }
                            }
                            if sprites.insert(name.clone(), id).is_some() {
                                return Err(DescError::Sheet { sheet: fs_name.clone(), message: format!("sprite {name} defined twice") });
                            }
                            recorded.push((idx, id));
                        }
                        if let Some((_, ref mut bfs)) = record_base {
                            bfs.entry(fs_content_hash).or_insert(recorded);
                        }
                        if max_idx > 0 {
                            let prev = base_sheet_len.and_then(|b| b.get(group)).copied().unwrap_or(0);
                            let len = sheet_len.entry(group.to_owned()).or_insert(prev);
                            *len = (*len).max(max_idx);
                        }
                        continue;
                    }
                }
            }
            let scaling = match fs.scaling {
                SheetScaling::Scale => tile_render_shared::SHRINK,
                SheetScaling::ScaleKeepAnchor => tile_render_shared::SHRINK_KEEP_ANCHOR,
                SheetScaling::Keep => tile_render_shared::KEEP_SIZE,
            };
            let sampling = fs.sampling.flag();
            let dual_mask = fs.sampling == Sampling::SubpixelDualMask;
            let remap = self.remap(&fs.image);
            let mut clear = false;
            let loaded_frames = if pixels {
                match frames(&fs.image, false) {
                    Ok(f) => Some(f),
                    Err(e) if !e.to_string().contains(CANCELLED) => {
                        match sizes(&fs.image) {
                            Ok(_) => {
                                log::error!("font_sheet {fs_name}: {e}: its {} sprites are left clear", fs.glyphs.len());
                                render_errors::report(e.render_error().0, &format!("sheet {}, left clear", render_errors::class_of(fs_name)), format_args!("font_sheet {fs_name}: {e}"));
                                clear = true;
                                None
                            }
                            Err(e2) if matches!(e2, DescError::Image { .. }) && !e2.to_string().contains(CANCELLED) => {
                                log::error!("font_sheet {fs_name}: {e}: sizes failed ({e2}); its {} sprites are left clear", fs.glyphs.len());
                                render_errors::report(e.render_error().0, &format!("sheet {}, left clear", render_errors::class_of(fs_name)), format_args!("font_sheet {fs_name}: {e}"));
                                clear = true;
                                None
                            }
                            Err(e2) => return Err(e2),
                        }
                    }
                    Err(e) => return Err(e),
                }
            } else {
                None
            };
            let dims: Option<(u32, u32)> = match &loaded_frames {
                Some(f) => {
                    if f.len() == 0 {
                        return Err(DescError::Sheet { sheet: fs_name.clone(), message: "image has no frame 0".into() });
                    }
                    Some(f.size(0))
                }
                None => match sizes(&fs.image) {
                    Ok(s) => Some(*s.first().ok_or_else(|| DescError::Sheet { sheet: fs_name.clone(), message: "image has no frame 0".into() })?),
                    Err(e) if matches!(e, DescError::Image { .. }) && !e.to_string().contains(CANCELLED) => {
                        if !clear {
                            log::error!("font_sheet {fs_name}: {e}: its {} sprites are left clear", fs.glyphs.len());
                            render_errors::report(e.render_error().0, &format!("sheet {}, left clear", render_errors::class_of(fs_name)), format_args!("font_sheet {fs_name}: {e}"));
                        }
                        clear = true;
                        None
                    }
                    Err(e) => return Err(e),
                },
            };
            let dual_sheet_stacked = dual_mask
                && dims.is_some_and(|(_, ih)| {
                    ih % 2 == 0 && fs.glyphs.iter().all(|&[_, _, gy, _, gh, _, _]| (gy as u32) + (gh as u32) <= ih / 2)
                });
            let source_id = identity(&fs.image, false);
            let mut max_idx = 0u32;
            let mut recorded_glyphs: Vec<(i32, SpriteId)> = Vec::new();
            for &[idx, gx, gy, gw, gh, ax, ay] in &fs.glyphs {
                let (idx_u, x, y, w, h) = (idx as u32, gx as u32, gy as u32, gw as u32, gh as u32);
                let light_dy = if dual_mask {
                    if let Some((iw, ih)) = dims {
                        let dy = if dual_sheet_stacked { ih / 2 } else { h };
                        if x + w > iw || y + dy + h > ih {
                            return Err(DescError::Sheet {
                                sheet: fs_name.clone(),
                                message: format!("dual-mask 1×1 cells of {w}×{h} exceed the {iw}×{ih} image"),
                            });
                        }
                        dy
                    } else {
                        h
                    }
                } else {
                    if let Some((iw, ih)) = dims {
                        if x + w > iw || y + h > ih {
                            return Err(DescError::Sheet {
                                sheet: fs_name.clone(),
                                message: format!("1×1 cells of {w}×{h} exceed the {iw}×{ih} image"),
                            });
                        }
                    }
                    0
                };
                let name = format!("{group}/{idx_u}");
                max_idx = max_idx.max(idx_u + 1);
                if existing(&name).is_some() {
                    continue;
                }
                let packed_h = if dual_mask { h.saturating_mul(2) } else { h };
                let cut = if clear {
                    pixels.then(|| Cut::Rgba(RgbaImage::new(w, packed_h)))
                } else if dual_mask {
                    match &loaded_frames {
                        Some(Frames::Rgba(f)) => {
                            let mut stacked = RgbaImage::new(w, packed_h);
                            stacked.blit(&f[0], x, y, w, h, 0, 0);
                            stacked.blit(&f[0], x, y + light_dy, w, h, 0, h);
                            Some(Cut::Rgba(stacked))
                        }
                        Some(f @ Frames::Indexed { .. }) => {
                            let mut stacked = RgbaImage::new(w, packed_h);
                            for iy in 0..h {
                                for ix in 0..w {
                                    stacked.put(ix, iy, f.pixel(0, x + ix, y + iy));
                                    stacked.put(ix, iy + h, f.pixel(0, x + ix, y + light_dy + iy));
                                }
                            }
                            Some(Cut::Rgba(stacked))
                        }
                        None => None,
                    }
                } else {
                    match &loaded_frames {
                        Some(Frames::Rgba(f)) => Some(Cut::RgbaSlice { image: f[0].clone(), x, y, w, h }),
                        Some(Frames::Indexed { frames: idx_frames, rows }) => {
                            let key = (source_id.clone(), 0, [x, y, w, h], None);
                            let src_img = &idx_frames[0];
                            let image = if x == 0 && y == 0 && w == src_img.width && h == src_img.height {
                                shared.entry(key.clone()).or_insert_with(|| src_img.clone()).clone()
                            } else {
                                shared.entry(key.clone()).or_insert_with(|| std::sync::Arc::new(src_img.crop(x, y, w, h))).clone()
                            };
                            Some(Cut::Indexed { image, row: rows[0].clone(), key })
                        }
                        None => None,
                    }
                };
                let id = placer.add(&name, cut.as_ref(), (w, packed_h), (ax, ay), scaling, [0, 0, w, h], remap, known)?;
                if clear {
                    placer.unavailable.insert(id.0);
                }
                let keep_dual_h = !placer.unavailable.contains(&id.0) || clear;
                let desc = placer.sprite_mut(id);
                desc.sampling = sampling;
                if dual_mask {
                    if keep_dual_h {
                        desc.height = h;
                        desc.box_h = h;
                    }
                    desc.sampling_origin_x = 0;
                    desc.sampling_origin_y = 0;
                } else {
                    desc.sampling_origin_x = x;
                    desc.sampling_origin_y = y;
                }
                if !clear && record_base.is_some() {
                    recorded_glyphs.push((idx, id));
                }
                if sprites.insert(name.clone(), id).is_some() {
                    return Err(DescError::Sheet { sheet: fs_name.clone(), message: format!("sprite {name} defined twice") });
                }
            }
            if !clear {
                if let Some((_, ref mut bfs)) = record_base {
                    bfs.entry(fs_content_hash).or_insert(recorded_glyphs);
                }
            }
            if max_idx > 0 {
                let prev = base_sheet_len.and_then(|b| b.get(group)).copied().unwrap_or(0);
                let len = sheet_len.entry(group.to_owned()).or_insert(prev);
                *len = (*len).max(max_idx);
            }
        }
        // The cells drawn instead in views showing the world smaller, after
        // all named sprites (so that a compile without the pixels numbers
        // those the same).
        for twin in twins {
            match twin {
                PendingTwin::Sliced { id, sliced, k, scaling, remap, record_key } => {
                    let s = &sliced.sprites[k];
                    let Some((image, sample_box)) = &s.scaled else { continue };
                    // (A clear sheet's twins clear too, see above.)
                    let blank = (image.is_none() && placer.pixels).then(|| Cut::Rgba(RgbaImage::new(s.size.0, s.size.1)));
                    let twin_id = placer.add("(a zoomed-out twin)", blank.as_ref().or(image.as_ref()), s.size, s.anchor, scaling, *sample_box, remap, known)?;
                    if blank.is_some() { placer.unavailable.insert(twin_id.0); }
                    placer.sprite_mut(id).downscaled = twin_id.0 + 1;
                    if let (Some((chash, rec_idx)), Some((bs, _))) = (record_key, &mut record_base) {
                        if let Some(entry) = bs.get_mut(&chash) {
                            if let Some(slot) = entry.sprites.get_mut(rec_idx) {
                                slot.2 = Some(twin_id);
                            }
                        }
                    }
                }
                PendingTwin::Reused { id, desc, unavailable, record_key } => {
                    let twin_id = placer.alias(desc);
                    if unavailable { placer.unavailable.insert(twin_id.0); }
                    placer.sprite_mut(id).downscaled = twin_id.0 + 1;
                    if let (Some((chash, rec_idx)), Some((bs, _))) = (record_key, &mut record_base) {
                        if let Some(entry) = bs.get_mut(&chash) {
                            if let Some(slot) = entry.sprites.get_mut(rec_idx) {
                                slot.2 = Some(twin_id);
                            }
                        }
                    }
                }
            }
        }
        if let Some(cache) = cache {
            cache.sheets = Some(kept);
        }
        Ok(())
    }

    /// The palette table (row 0 clear, then the palettes in name order, see
    /// `tile_render::Atlas::palettes`) and each palette's row.
    fn palette_rows(&self, loader: &dyn ImageLoader) -> Result<(Vec<u32>, HashMap<String, u32>), DescError> {
        let size = tile_render_shared::PALETTE_SIZE as usize;
        let mut made: HashMap<String, Vec<[u8; 4]>> = HashMap::new();
        let mut table = tile_render::atlas::no_palettes();
        let mut rows = HashMap::new();
        for (i, name) in self.palettes.keys().enumerate() {
            let colors = self.palette_colors(loader, name, &mut made, 0, None)?;
            table.extend(colors.iter().take(size).map(|&c| tile_render::atlas::palette_entry(c)));
            rows.insert(name.clone(), i as u32 + 1);
        }
        Ok((table, rows))
    }

    /// The colours of palette `name` (one of this description's, or of
    /// `known`'s, the art an addition is appended to).
    fn palette_colors(&self, loader: &dyn ImageLoader, name: &str, made: &mut HashMap<String, Vec<[u8; 4]>>, depth: u32, known: Option<&Compiled>) -> Result<Vec<[u8; 4]>, DescError> {
        if let Some(p) = made.get(name) {
            return Ok(p.clone());
        }
        let err = |message: String| DescError::Image { name: format!("palette {name}"), message };
        let Some(p) = self.palettes.get(name) else {
            // A palette of the art appended to: its row's colours.
            let size = tile_render_shared::PALETTE_SIZE as usize;
            return match known.and_then(|k| k.palette(name).map(|r| (k, r))) {
                Some((k, r)) => {
                    let at = (k.atlas.named_palettes + r - 1) as usize * size;
                    Ok(k.atlas.palettes.get(at..at + size).ok_or_else(|| err("not in the table".into()))?.iter().map(|c| c.to_le_bytes()).collect())
                }
                None => Err(DescError::Unknown { kind: "palette", name: name.to_owned() }),
            };
        };
        if depth > 8 {
            return Err(err("palettes based on each other".into()));
        }
        let mut colors = match (&p.source, &p.base) {
            (Some(source), None) => {
                let mut options = self.loader.clone();
                options.extend(p.options.clone());
                loader.palette(source, &options).map_err(err)?
            }
            (None, Some(base)) => self.palette_colors(loader, base, made, depth + 1, known)?,
            _ => return Err(err("needs a source or a base (one of them)".into())),
        };
        colors.resize(tile_render_shared::PALETTE_SIZE as usize, [0; 4]);
        for (other, from, to, count) in &p.copy {
            let other = self.palette_colors(loader, other, made, depth + 1, known)?;
            for k in 0..*count as usize {
                if let (Some(&c), Some(slot)) = (other.get(*from as usize + k), colors.get_mut(*to as usize + k)) {
                    *slot = c;
                }
            }
        }
        made.insert(name.to_owned(), colors.clone());
        Ok(colors)
    }
}

/// Synthesizes deterministic placeholder sprite entries for a sheet whose image
/// could neither be loaded nor measured (`loader.sizes()` failed), so `pixels = true`
/// and `pixels = false` produce identical `SpriteId` tables without aborting the
/// whole compile or addition.
fn fallback_sliced(sheet: &SheetDesc) -> Sliced {
    let grow = sheet.outline.as_ref().map_or(0, |o| o.width);
    let (cw, ch) = match sheet.resize {
        Some([w, h]) if w > 0 && h > 0 => (w, h),
        _ => {
            let w = sheet.cell[0].saturating_add(2 * grow);
            let h = sheet.cell[1].saturating_add(2 * grow);
            if w > 0 && h > 0 { (w, h) } else { (1, 1) }
        }
    };
    let anchor = (sheet.anchor[0] - grow as i32, sheet.anchor[1] - grow as i32);
    let sample_box = [0, 0, cw, ch];
    let (indices, cells): (Vec<u32>, u32) = if let Some([cols, rows]) = sheet.grid {
        let total = cols.saturating_mul(rows);
        if total > 0 {
            let idxs: Vec<u32> = (0..total)
                .filter(|i| sheet.only.as_ref().is_none_or(|o| o.contains(i)))
                .collect();
            (idxs, total)
        } else {
            (vec![0], 1)
        }
    } else if let Some(only) = sheet.only.as_ref().filter(|o| !o.is_empty()) {
        let mut uniq: Vec<u32> = only.clone();
        uniq.sort_unstable();
        uniq.dedup();
        let cells = uniq.last().copied().unwrap_or(0).saturating_add(1);
        (uniq, cells)
    } else {
        (vec![0], 1)
    };
    let sprites = indices
        .into_iter()
        .map(|index| SlicedSprite {
            index,
            image: None,
            size: (cw, ch),
            anchor,
            sample_box,
            sample_origin: sheet.origin,
            scaled: sheet.scaled_origin.map(|_| (None, sample_box)),
        })
        .collect();
    Sliced { sprites, cells }
}

/// Recorded sprite IDs of an image sheet from a base compile, used by
/// [`Description::compile_overlay_from_base`] to reuse unchanged sheets on
/// immutable base pages with zero re-decode and zero re-upload.
#[derive(Clone, Debug)]
pub(crate) struct BaseSheetEntry {
    pub(crate) cells: u32,
    /// `(sheet_cell_index, sprite_id, optional_downscaled_twin_id)`.
    pub(crate) sprites: Vec<(u32, SpriteId, Option<SpriteId>)>,
}

#[derive(Clone, Copy)]
struct OverlayBaseRef<'a> {
    base_compiled: &'a Compiled,
    base_growing: &'a Growing,
    base_pages: u32,
    base_index_pages: u32,
}

/// Result of a differential overlay compile ([`Description::compile_overlay_from_base`]):
/// metadata-only [`Compiled`], continuation [`Growing`] state, [`tile_render::AtlasOverlay`]
/// containing only changed/new pages `base..total`, and the base generation it targets.
pub struct CompiledOverlay {
    pub compiled: Compiled,
    pub growing: Growing,
    pub overlay: AtlasOverlay,
    pub base_generation: u64,
}

impl CompiledOverlay {
    /// Materializes a standalone full [`Compiled`] (with full `Atlas` pages)
    /// by combining `base`'s immutable pages `0..base_pages` / `0..base_index_pages`
    /// with `self.overlay`. Returns `None` if `base` does not hold pixel pages
    /// matching `self.overlay`.
    pub fn materialize_whole(&self, base: &Compiled) -> Option<Compiled> {
        if base.atlas.page_size != self.compiled.atlas.page_size {
            return None;
        }
        let has_rgba = base.atlas.pages.iter().filter(|p| p.width == base.atlas.page_size).count() as u32;
        if self.overlay.base_pages > has_rgba || self.overlay.base_index_pages > base.atlas.index_pages.len() as u32 {
            return None;
        }
        let mut atlas = tile_render::Atlas {
            page_size: self.compiled.atlas.page_size,
            pages: base.atlas.pages[..self.overlay.base_pages as usize].to_vec(),
            index_pages: base.atlas.index_pages[..self.overlay.base_index_pages as usize].to_vec(),
            sprites: Vec::new(),
            palettes: Vec::new(),
            named_palettes: self.overlay.named_palettes,
        };
        if atlas.pages.is_empty() && atlas.index_pages.is_empty() {
            atlas.pages.push(RgbaImage::new(1, 1));
        }
        atlas.apply_overlay(&self.overlay);
        let mut out = self.compiled.without_pixels();
        out.atlas = atlas;
        Some(out)
    }

    /// Materializes a standalone full [`Compiled`] when `self.overlay` depends
    /// on zero base pages (`base_pages == 0 && base_index_pages == 0`).
    pub fn materialize_standalone(&self) -> Option<Compiled> {
        if self.overlay.base_pages != 0 || self.overlay.base_index_pages != 0 {
            return None;
        }
        let mut atlas = tile_render::Atlas {
            page_size: self.compiled.atlas.page_size,
            pages: vec![RgbaImage::new(1, 1)],
            index_pages: Vec::new(),
            sprites: Vec::new(),
            palettes: Vec::new(),
            named_palettes: self.overlay.named_palettes,
        };
        atlas.apply_overlay(&self.overlay);
        let mut out = self.compiled.without_pixels();
        out.atlas = atlas;
        Some(out)
    }
}

/// A compiled description that more art is appended to as it is needed:
/// what was compiled keeps its sprite ids, set ids, layer values, palette
/// rows and atlas places, the new art takes the next ones (see [`Growth`]).
/// Made by [`Description::compile_growing`]; [`Growing::grow`] compiles an
/// *addition*, a description of more images, sheets, sets, fonts and named
/// palettes (no grid, loader options or layers: those of the description
/// it is appended to; its palettes may be based on that one's). An addition's images and sheets are its
/// own (their names may be those of an earlier one's); sprites, sets and
/// fonts are shared: a sprite, set or font whose name is there already is
/// the one there (names are expected to say what art they are), a sheet
/// made the same way as an earlier one adds nothing, indexed sprites of the
/// same pixels as earlier ones share them, and new sets join the layers
/// whose patterns match them, at the end of their tables.
pub struct Growing {
    pixels: bool,
    page_size: u32,
    /// Where the next colour and indexed sprites go (with pixels).
    shelves: (Shelves, Shelves),
    /// The first sprite of each indexed sprite's pixels, and each
    /// colouring's own palette row.
    texels: FastMap<TexelKey, SpriteId>,
    rows: FastMap<std::sync::Arc<Vec<u32>>, u32>,
    grid: GridDesc,
    loader: toml::Table,
    blank_loader: toml::Table,
    /// Each layer's set patterns (those ending in `*`).
    patterns: Vec<Vec<String>>,
    /// The keys of the sheets compiled so far.
    seen: FastSet<u64>,
    /// The sheets and groups (`"sheet/*"` patterns).
    sheet_len: HashMap<String, u32>,
    /// Loaded font face origins `(name, Some((source, index)) | None for fallback)`
    /// used to reload vector outlines from cache cleanly.
    font_sources: Vec<(String, Option<(String, u32)>)>,
    /// Compiled non-alias image sheets recorded on base compiles so
    /// [`Description::compile_overlay_from_base`] reuses unchanged sheets.
    base_sheets: FastMap<u64, BaseSheetEntry>,
    /// Compiled `font_sheets` recorded on base compiles for overlay reuse.
    base_font_sheets: FastMap<u64, Vec<(i32, SpriteId)>>,
    /// Running deterministic hash of this growing state, used to key
    /// incremental growth caches cleanly.
    state_hash: u64,
}

/// Boundary inside a merged [`Growth`] preserving exact per-growth
/// sprite/set/layer insertion order when multiple growths are coalesced into
/// one GPU transfer.
#[derive(Clone, Debug, Default)]
pub(crate) struct GrowthSegment {
    pub(crate) sprite_end: usize,
    pub(crate) set_end: usize,
    pub(crate) layer_value_end: usize,
}

/// What appending an addition adds to a compiled description (see
/// [`Growing`]): sprites (and their pixels, compiled with them), palette
/// rows, sets, layer values, fonts. [`Compiled::apply`] adds it to the
/// description it was made for, or to a copy of it (e.g. one without the
/// pixels).
#[derive(Clone, Default)]
pub struct Growth {
    pub atlas: AtlasGrowth,
    /// The new sprites' names, in id order (`""`: a cell drawn instead in
    /// views showing the world smaller).
    pub sprite_names: Vec<String>,
    /// Explicit sets: name, frames, blend.
    sets: Vec<(String, Vec<SpriteId>, Blend)>,
    /// Per layer (index), the sets appended to its value table.
    layer_values: Vec<(usize, Vec<String>)>,
    fonts: Vec<(String, std::sync::Arc<tile_render::gpu_text::Face>)>,
    /// New named palettes and their rows.
    named: Vec<(String, u32)>,
    /// Global sprite ids whose art was replaced by transparent placeholders.
    unavailable: BTreeSet<u32>,
    /// Original growth boundaries when multiple growths were merged via
    /// [`Growth::try_merge`]. Empty for unmerged growths.
    segments: Vec<GrowthSegment>,
}

impl Growth {
    pub fn is_empty(&self) -> bool {
        self.atlas.sprites.is_empty() && self.sets.is_empty() && self.fonts.is_empty() && self.named.is_empty() && self.unavailable.is_empty()
    }

    /// A lightweight metadata-only copy dropping `atlas.blits` while keeping
    /// all sprite descriptors, palettes, names, sets, layer values, fonts,
    /// named palettes, unavailable flags, and merge segments.
    pub fn without_pixels(&self) -> Growth {
        Growth {
            atlas: AtlasGrowth {
                first: self.atlas.first,
                pages: self.atlas.pages,
                index_pages: self.atlas.index_pages,
                sprites: self.atlas.sprites.clone(),
                blits: Vec::new(),
                palettes: self.atlas.palettes.clone(),
            },
            sprite_names: self.sprite_names.clone(),
            sets: self.sets.clone(),
            layer_values: self.layer_values.clone(),
            fonts: self.fonts.clone(),
            named: self.named.clone(),
            unavailable: self.unavailable.clone(),
            segments: self.segments.clone(),
        }
    }

    /// Coalesces `next` (the immediately following growth on the same whole
    /// base) into `self` so multiple queued growths can upload in one GPU
    /// transfer step. Returns `false` if the two growths cannot be merged
    /// safely without changing sprite/palette semantics.
    pub fn try_merge(&mut self, next: &Growth) -> bool {
        let expected_first = self.atlas.first.saturating_add(self.atlas.sprites.len() as u32);
        if next.atlas.first != expected_first
            || !self.named.is_empty()
            || !next.named.is_empty()
            || self.sprite_names.len() > self.atlas.sprites.len()
            || next.sprite_names.len() > next.atlas.sprites.len()
        {
            return false;
        }
        let g1_sprite_end = self.atlas.sprites.len();
        self.sprite_names.resize(g1_sprite_end, String::new());
        if self.segments.is_empty() {
            self.segments.push(GrowthSegment {
                sprite_end: g1_sprite_end,
                set_end: self.sets.len(),
                layer_value_end: self.layer_values.len(),
            });
        } else if let Some(last) = self.segments.last_mut() {
            last.sprite_end = g1_sprite_end;
        }
        let base_sprites = self.sprite_names.len();
        let base_sets = self.sets.len();
        let base_lvs = self.layer_values.len();

        self.atlas.pages = self.atlas.pages.max(next.atlas.pages);
        self.atlas.index_pages = self.atlas.index_pages.max(next.atlas.index_pages);
        self.atlas.sprites.extend_from_slice(&next.atlas.sprites);
        self.atlas.blits.extend_from_slice(&next.atlas.blits);
        self.atlas.palettes.extend_from_slice(&next.atlas.palettes);
        self.sprite_names.extend_from_slice(&next.sprite_names);
        self.sets.extend_from_slice(&next.sets);
        self.layer_values.extend_from_slice(&next.layer_values);
        self.fonts.extend_from_slice(&next.fonts);
        self.unavailable.extend(next.unavailable.iter().copied());

        if next.segments.is_empty() {
            self.segments.push(GrowthSegment {
                sprite_end: self.sprite_names.len(),
                set_end: self.sets.len(),
                layer_value_end: self.layer_values.len(),
            });
        } else {
            for seg in &next.segments {
                self.segments.push(GrowthSegment {
                    sprite_end: base_sprites + seg.sprite_end,
                    set_end: base_sets + seg.set_end,
                    layer_value_end: base_lvs + seg.layer_value_end,
                });
            }
        }
        true
    }
}

impl Description {
    /// [`Description::compile`] (`pixels`: with the atlas pixels, else
    /// [`Description::compile_layout`]), to be appended to (see [`Growing`]):
    /// its pages as [`page_size`] makes them for the largest sprite
    /// ([`Description::largest_sprite`], the art it may grow by too), at most
    /// `max_page`; a sprite grown later that is larger is left out.
    pub fn compile_growing(&self, loader: &dyn ImageLoader, max_page: u32, pixels: bool) -> Result<(Compiled, Growing), DescError> {
        let page_size = page_size(self.largest_sprite(), max_page);
        let mut growing = Growing {
            pixels,
            page_size,
            shelves: (Shelves::new(page_size), Shelves::new(page_size)),
            texels: FastMap::default(),
            rows: FastMap::default(),
            grid: self.grid.clone(),
            loader: self.loader.clone(),
            blank_loader: self.blank_loader.clone(),
            patterns: self.layers.iter().map(|l| l.sets.iter().filter(|p| p.ends_with('*')).cloned().collect()).collect(),
            seen: FastSet::default(),
            sheet_len: HashMap::new(),
            font_sources: Vec::new(),
            base_sheets: FastMap::default(),
            base_font_sheets: FastMap::default(),
            state_hash: 0,
        };
        let mut compiled = self.compile_full(loader, page_size, pixels, None, Some(&mut growing), HashMap::new(), HashMap::new(), 1)?;
        // Values that pick a palette keep their meaning as the tables grow,
        // with room for palettes added later.
        for (layer, patterns) in compiled.layers.iter_mut().zip(&growing.patterns) {
            if layer.palette_bits > 0 && !patterns.is_empty() {
                layer.index_bits = GROWING_INDEX_BITS;
                layer.palette_bits = layer.palette_bits.max(GROWING_PALETTE_BITS);
            }
        }
        growing.state_hash = growing.compute_initial_state_hash(&compiled);
        Ok((compiled, growing))
    }
}

/// Bits a growing layer's values that pick a palette index its table with
/// (see `tile_render::LayerSpec::index_bits`): room for this many sets.
const GROWING_INDEX_BITS: u32 = 16;
/// Bits a growing layer's values pick a palette row with: room for palettes
/// (and own rows, which the named ones count past) added later.
const GROWING_PALETTE_BITS: u32 = 10;

/// The parts of a description an addition has (see [`Growing`]).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Addition {
    #[serde(default)]
    pub images: BTreeMap<String, ImageDesc>,
    #[serde(default)]
    pub sheets: BTreeMap<String, SheetDesc>,
    #[serde(default)]
    pub font_sheets: BTreeMap<String, FontSheetDesc>,
    #[serde(default)]
    pub sets: BTreeMap<String, SetDesc>,
    #[serde(default)]
    pub fonts: BTreeMap<String, FontDesc>,
    #[serde(default)]
    pub palettes: BTreeMap<String, PaletteDesc>,
}

impl Addition {
    /// Parses either a compact `#!rd-fast-v1` addition or a standard TOML addition.
    pub fn parse(text: &str) -> Result<Self, DescError> {
        if text.starts_with(fast_wire::FAST_ADDITION_MAGIC) {
            fast_wire::parse_fast(text)
        } else {
            Ok(toml::from_str(text)?)
        }
    }

    /// Encodes this addition in the compact `#!rd-fast-v1` UTF-8 format accepted
    /// by [`Addition::parse`] and [`Growing::grow_parallel`].
    pub fn encode_fast(&self) -> String {
        fast_wire::encode_fast(self)
    }
}

impl Growing {
    /// Whether the art comes with its pixels.
    pub fn pixels(&self) -> bool {
        self.pixels
    }

    /// Pages the atlas uses (with pixels): colour pages, index pages.
    pub fn pages(&self) -> (u32, u32) {
        (self.shelves.0.pages, self.shelves.1.pages)
    }

    /// Deterministic hash representing the current compiled+growing state
    /// (used to key incremental growth caches).
    pub fn state_hash(&self) -> u64 {
        self.state_hash
    }

    fn compute_initial_state_hash(&self, compiled: &Compiled) -> u64 {
        let mut buf = Vec::with_capacity(48);
        buf.extend_from_slice(&(compiled.atlas.sprites.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(compiled.atlas.palettes.len() as u64).to_le_bytes());
        buf.extend_from_slice(&compiled.atlas.named_palettes.to_le_bytes());
        buf.extend_from_slice(&self.page_size.to_le_bytes());
        buf.extend_from_slice(&self.shelves.0.pages.to_le_bytes());
        buf.extend_from_slice(&self.shelves.1.pages.to_le_bytes());
        buf.extend_from_slice(&(self.texels.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(self.seen.len() as u64).to_le_bytes());
        let h = cache::fast_hash64(&buf);
        cache::fast_hash64_chunk(h, bytemuck::cast_slice(&compiled.atlas.sprites))
    }

    fn advance_state_hash(&self, growth: &Growth) -> u64 {
        let mut buf = Vec::with_capacity(40);
        buf.extend_from_slice(&self.state_hash.to_le_bytes());
        buf.extend_from_slice(&growth.atlas.first.to_le_bytes());
        buf.extend_from_slice(&(growth.atlas.sprites.len() as u32).to_le_bytes());
        buf.extend_from_slice(&growth.atlas.pages.to_le_bytes());
        buf.extend_from_slice(&growth.atlas.index_pages.to_le_bytes());
        buf.extend_from_slice(&(growth.atlas.palettes.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(growth.sets.len() as u64).to_le_bytes());
        let h = cache::fast_hash64(&buf);
        cache::fast_hash64_chunk(h, bytemuck::cast_slice(&growth.atlas.sprites))
    }

    /// Applies a [`cache::GrowingDelta`] restored from disk cache to advance
    /// this `Growing` state without re-running asset compilation.
    pub fn apply_cached_delta(&mut self, delta: cache::GrowingDelta) {
        self.shelves = delta.shelves;
        self.texels.extend(delta.texels);
        self.rows.extend(delta.rows);
        self.seen.extend(delta.seen);
        for (k, v) in delta.sheet_len {
            let e = self.sheet_len.entry(k).or_insert(0);
            *e = (*e).max(v);
        }
        self.font_sources.extend(delta.font_sources);
        self.state_hash = delta.state_hash_after;
    }

    /// Compiles `addition` (TOML or `#!rd-fast-v1`) as appended to `compiled`.
    /// Nothing is added on error.
    pub fn grow(&mut self, compiled: &Compiled, addition: &str, loader: &dyn ImageLoader) -> Result<Growth, DescError> {
        let a = Addition::parse(addition)?;
        self.grow_parsed_impl(compiled, a, loader, None, None, false, 1)
            .map(|(g, _)| g)
    }

    /// Parallel counterpart of [`Growing::grow`] when `loader` is `Sync`.
    pub fn grow_parallel<L: ImageLoader + Sync>(&mut self, compiled: &Compiled, addition: &str, loader: &L) -> Result<Growth, DescError> {
        self.grow_with_threads(compiled, addition, loader, default_threads())
    }

    /// Like [`Growing::grow_parallel`], bounding worker threads to
    /// `max_threads` (`<= 1` runs strictly single-threaded with zero
    /// `std::thread::scope` spawns).
    pub fn grow_with_threads<L: ImageLoader + Sync>(
        &mut self,
        compiled: &Compiled,
        addition: &str,
        loader: &L,
        max_threads: usize,
    ) -> Result<Growth, DescError> {
        let a = Addition::parse(addition)?;
        self.grow_addition_with_threads(compiled, a, loader, max_threads)
    }

    /// Parallel counterpart of [`Growing::grow_parallel`] accepting a pre-built
    /// [`Addition`] directly without string roundtripping.
    pub fn grow_addition_parallel<L: ImageLoader + Sync>(&mut self, compiled: &Compiled, addition: Addition, loader: &L) -> Result<Growth, DescError> {
        self.grow_addition_with_threads(compiled, addition, loader, default_threads())
    }

    /// Like [`Growing::grow_addition_parallel`], bounding worker threads to
    /// `max_threads` (`<= 1` runs strictly single-threaded with zero spawns;
    /// when `!self.pixels && max_threads > 1`, parallelizes `loader.sizes()`).
    pub fn grow_addition_with_threads<L: ImageLoader + Sync>(
        &mut self,
        compiled: &Compiled,
        addition: Addition,
        loader: &L,
        max_threads: usize,
    ) -> Result<Growth, DescError> {
        let threads = effective_threads(max_threads);
        let pixels = self.pixels;
        let pre_img = |desc: &Description| desc.preload_images_parallel(loader, pixels, threads, None);
        let pre_sz = |desc: &Description| {
            if !pixels && threads > 1 {
                desc.preload_sizes_parallel(loader, threads)
            } else {
                Ok(HashMap::new())
            }
        };
        self.grow_parsed_impl(
            compiled,
            addition,
            loader,
            (threads > 1).then_some(&pre_img as &dyn Fn(&Description) -> Result<HashMap<(String, bool), Frames>, DescError>),
            (!pixels && threads > 1).then_some(&pre_sz as &dyn Fn(&Description) -> Result<HashMap<String, std::sync::Arc<Vec<(u32, u32)>>>, DescError>),
            false,
            threads,
        )
        .map(|(g, _)| g)
    }

    /// Like [`Growing::grow_parallel`], also returning the [`cache::GrowingDelta`]
    /// needed to persist this growth with [`cache::write_growth_cache`].
    pub fn grow_with_delta_parallel<L: ImageLoader + Sync>(
        &mut self,
        compiled: &Compiled,
        addition: &str,
        loader: &L,
    ) -> Result<(Growth, cache::GrowingDelta), DescError> {
        self.grow_with_delta_threads(compiled, addition, loader, default_threads())
    }

    /// Like [`Growing::grow_with_delta_parallel`], bounding worker threads to `max_threads`.
    pub fn grow_with_delta_threads<L: ImageLoader + Sync>(
        &mut self,
        compiled: &Compiled,
        addition: &str,
        loader: &L,
        max_threads: usize,
    ) -> Result<(Growth, cache::GrowingDelta), DescError> {
        let a = Addition::parse(addition)?;
        self.grow_addition_with_delta_threads(compiled, a, loader, max_threads)
    }

    /// Like [`Growing::grow_with_delta_parallel`] for a pre-parsed [`Addition`].
    pub fn grow_addition_with_delta_parallel<L: ImageLoader + Sync>(
        &mut self,
        compiled: &Compiled,
        addition: Addition,
        loader: &L,
    ) -> Result<(Growth, cache::GrowingDelta), DescError> {
        self.grow_addition_with_delta_threads(compiled, addition, loader, default_threads())
    }

    /// Like [`Growing::grow_addition_with_delta_parallel`], bounding worker threads to `max_threads`.
    pub fn grow_addition_with_delta_threads<L: ImageLoader + Sync>(
        &mut self,
        compiled: &Compiled,
        addition: Addition,
        loader: &L,
        max_threads: usize,
    ) -> Result<(Growth, cache::GrowingDelta), DescError> {
        let threads = effective_threads(max_threads);
        let pixels = self.pixels;
        let pre_img = |desc: &Description| desc.preload_images_parallel(loader, pixels, threads, None);
        let pre_sz = |desc: &Description| {
            if !pixels && threads > 1 {
                desc.preload_sizes_parallel(loader, threads)
            } else {
                Ok(HashMap::new())
            }
        };
        let (g, delta) = self.grow_parsed_impl(
            compiled,
            addition,
            loader,
            (threads > 1).then_some(&pre_img as &dyn Fn(&Description) -> Result<HashMap<(String, bool), Frames>, DescError>),
            (!pixels && threads > 1).then_some(&pre_sz as &dyn Fn(&Description) -> Result<HashMap<String, std::sync::Arc<Vec<(u32, u32)>>>, DescError>),
            true,
            threads,
        )?;
        Ok((g, delta.expect("delta requested")))
    }

    #[allow(clippy::too_many_arguments)]
    fn grow_parsed_impl(
        &mut self,
        compiled: &Compiled,
        a: Addition,
        loader: &dyn ImageLoader,
        preload: Option<&dyn Fn(&Description) -> Result<HashMap<(String, bool), Frames>, DescError>>,
        preload_sizes: Option<&dyn Fn(&Description) -> Result<HashMap<String, std::sync::Arc<Vec<(u32, u32)>>>, DescError>>,
        capture_delta: bool,
        max_threads: usize,
    ) -> Result<(Growth, Option<cache::GrowingDelta>), DescError> {
        // As a description of its own, with the grid and loader options of
        // the one it is appended to (variants expanded the same way).
        let mut desc = Description {
            grid: self.grid.clone(),
            loader: self.loader.clone(),
            blank_loader: self.blank_loader.clone(),
            images: a.images,
            sheets: a.sheets,
            font_sheets: a.font_sheets,
            sets: a.sets,
            layers: Vec::new(),
            fonts: a.fonts,
            palettes: a.palettes,
            largest: 0,
        };
        desc.expand_variants()?;
        let preloaded = match preload {
            Some(f) => f(&desc)?,
            None => HashMap::new(),
        };
        let preloaded_sizes = match preload_sizes {
            Some(f) => f(&desc)?,
            None => HashMap::new(),
        };
        let first = compiled.atlas.sprites.len() as u32;
        let rows = (compiled.atlas.palettes.len() / tile_render_shared::PALETTE_SIZE as usize).max(1) as u32;
        let mut placer = Placer::growing(self, first, rows);
        let sprite_cap: usize = desc.sheets.len().saturating_mul(16)
            + desc.font_sheets.values().map(|f| f.glyphs.len()).sum::<usize>();
        let mut sprites: FastMap<String, SpriteId> =
            FastMap::with_capacity_and_hasher(sprite_cap, FastBuildHasher);
        let mut delta_sheet_len: HashMap<String, u32> = HashMap::new();
        let mut delta_seen: FastSet<u64> = FastSet::default();
        desc.add_sheets(
            loader,
            &mut placer,
            Some(compiled),
            &mut sprites,
            &mut delta_sheet_len,
            Some(&self.sheet_len),
            None,
            Some(&self.seen),
            Some(&mut delta_seen),
            preloaded,
            preloaded_sizes,
            max_threads,
            None,
            None,
        )?;
        let mut sprite_names = vec![String::new(); placer.placed().len()];
        for (name, id) in &sprites {
            sprite_names[(id.0 - first) as usize] = name.clone();
        }
        let sprite = |name: &str| sprites.get(name).copied().or_else(|| compiled.sprite(name));
        let mut sets = Vec::with_capacity(desc.sets.len());
        for (name, set) in &desc.sets {
            let blend = blend_of(set.blend).ok_or_else(|| DescError::Unknown { kind: "blend of set", name: name.clone() })?;
            let frames = set.frames.iter().map(|f| sprite(f).ok_or(DescError::Unknown { kind: "sprite", name: f.clone() })).collect::<Result<Vec<_>, _>>()?;
            // A set there already stays as it is, unless it has other frames
            // now (more of an animation made): then it is replaced.
            if let Some(&(_, id)) = compiled.names.get(name.as_str()) {
                let had: Vec<SpriteId> = (0..).map_while(|i| compiled.sets.frame(id, i)).collect();
                if had == frames {
                    continue;
                }
            }
            sets.push((name.clone(), frames, blend));
        }
        // Only collect and sort candidate set names that match at least one
        // layer wildcard prefix, skipping tens of thousands of UI/font/unit-frame
        // names that no tile layer references.
        let mut unique_prefixes: Vec<&str> = Vec::new();
        let mut match_all = false;
        let mut first_byte_mask = [false; 256];
        for p in self.patterns.iter().flat_map(|v| v.iter()) {
            let pref = p.strip_suffix('*').unwrap_or(p.as_str());
            if pref.is_empty() {
                match_all = true;
                break;
            }
            first_byte_mask[pref.as_bytes()[0] as usize] = true;
            if !unique_prefixes.contains(&pref) {
                unique_prefixes.push(pref);
            }
        }
        let matches_any_layer = |n: &str| -> bool {
            if match_all {
                return true;
            }
            let Some(&b0) = n.as_bytes().first() else {
                return false;
            };
            first_byte_mask[b0 as usize] && unique_prefixes.iter().any(|p| n.starts_with(p))
        };
        let new_sets: Vec<&str> = if !match_all && unique_prefixes.is_empty() {
            Vec::new()
        } else {
            let mut v: Vec<&str> = sprites
                .keys()
                .map(String::as_str)
                .chain(sets.iter().map(|(n, _, _)| n.as_str()))
                .filter(|n| matches_any_layer(n) && !compiled.names.contains_key(*n))
                .collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        let mut layer_values = Vec::new();
        if !new_sets.is_empty() {
            for (i, patterns) in self.patterns.iter().enumerate() {
                let Some(layer) = compiled.layers.get(i) else { continue };
                let existing_vals = compiled.values.get(&layer.name);
                let mut names: Vec<String> = Vec::new();
                let mut seen_names: FastSet<&str> = FastSet::default();
                for p in patterns {
                    for n in matching_sorted_pair(p, &new_sets, &self.sheet_len, &delta_sheet_len) {
                        if !existing_vals.is_some_and(|m| m.contains_key(n)) && seen_names.insert(n) {
                            names.push(n.to_owned());
                        }
                    }
                }
                if !names.is_empty() {
                    layer_values.push((i, names));
                }
            }
        }
        let (fonts, new_font_sources) = desc.load_fonts_with_sources(loader, |n| compiled.font(n).is_some());
        let Placer { target, mut own, texels: delta_texels, rows: delta_rows, unavailable, .. } = placer;
        // New named palettes after the new own rows (a named palette's row
        // counts from the first, wherever it is in the table).
        let size = tile_render_shared::PALETTE_SIZE as usize;
        let mut named = Vec::new();
        let mut made = HashMap::new();
        for name in desc.palettes.keys().filter(|n| compiled.palette(n).is_none()) {
            let colors = desc.palette_colors(loader, name, &mut made, 0, Some(compiled))?;
            let row = rows + (own.len() / size) as u32;
            own.extend(colors.iter().take(size).map(|&c| tile_render::atlas::palette_entry(c)));
            named.push((name.clone(), row + 1 - compiled.atlas.named_palettes.max(1)));
        }
        let (shelves, sprites, blits) = match target {
            Target::Pixels { rgba, index, blits, sprites } => ((rgba, index), sprites, coalesce_pending_blits_parallel(blits, max_threads)),
            Target::Sizes(sprites) => (self.shelves.clone(), sprites, Vec::new()),
        };
        let mut atlas = AtlasGrowth { first, pages: shelves.0.pages, index_pages: shelves.1.pages, sprites, blits, palettes: own };
        // What of each new sprite draws nothing (where its pixels are new).
        trim::trim_growth_blank(&mut atlas, &compiled.atlas.palettes, compiled.atlas.named_palettes, max_threads);
        let growth = Growth {
            atlas,
            sprite_names,
            sets,
            layer_values,
            fonts,
            named,
            unavailable,
            segments: Vec::new(),
        };
        let state_hash_after = self.advance_state_hash(&growth);
        let delta = capture_delta.then(|| cache::GrowingDelta {
            shelves: shelves.clone(),
            texels: delta_texels.iter().map(|(k, &v)| (k.clone(), v)).collect(),
            rows: delta_rows.iter().map(|(k, &v)| (k.clone(), v)).collect(),
            seen: delta_seen.iter().copied().collect(),
            sheet_len: delta_sheet_len.iter().map(|(k, &v)| (k.clone(), v)).collect(),
            font_sources: new_font_sources.clone(),
            state_hash_after,
        });
        // (Only now: nothing is added on error — commit small deltas only.)
        self.shelves = shelves;
        self.texels.extend(delta_texels);
        self.rows.extend(delta_rows);
        self.seen.extend(delta_seen);
        for (k, v) in delta_sheet_len {
            let e = self.sheet_len.entry(k).or_insert(0);
            *e = (*e).max(v);
        }
        self.font_sources.extend(new_font_sources);
        self.state_hash = state_hash_after;
        Ok((growth, delta))
    }
}

impl Compiled {
    /// Applies growth and reports whether frames resolved before it retain
    /// their numeric sprite/set/font IDs and sprite/set name resolution.
    /// The frame owns its old layer lookup tables, so replacing a layer's
    /// named set does not itself invalidate those tables.
    ///
    /// This checks only names the growth writes. Sets and fonts append and
    /// old palettes remain a prefix by construction in `apply`. Appended
    /// palette rows can change old sprite transparency bounds, so only that
    /// case retains and compares the old sprite descriptors.
    pub fn apply_with_prefix_check(&mut self, growth: &Growth) -> bool {
        let old_empty_blend = self.set_blend.get(&SpriteSetId::EMPTY).copied().unwrap_or_default();
        let empty_blend_changed = growth.sets.iter().rev()
            .find(|(_, frames, _)| frames.is_empty())
            .is_some_and(|(_, _, blend)| *blend != old_empty_blend
                && self.names.iter().into_iter().any(|(_, &(_, id))| id == SpriteSetId::EMPTY));
        let final_sets: HashMap<&str, bool> = growth.sets.iter()
            .map(|(name, frames, _)| (name.as_str(), frames.is_empty())).collect();
        let set_name_preserved = |name: &String| {
            self.names.get(name.as_str()).is_none_or(|&(_, old)| {
                // A later empty set can restore an old empty-set alias that
                // an earlier entry in this growth temporarily replaced.
                old == SpriteSetId::EMPTY && final_sets.get(name.as_str()) == Some(&true)
            })
        };
        let mut cross_segment_collision = false;
        if growth.segments.len() > 1 {
            let mut prior_sprites: FastSet<&str> = FastSet::default();
            let mut prior_sets: FastMap<&str, bool> = FastMap::default();
            let mut prior_empty_blend: Option<Blend> = None;
            let (mut s0, mut e0) = (0usize, 0usize);
            for seg in &growth.segments {
                for name in growth.sprite_names[s0..seg.sprite_end].iter().filter(|n| !n.is_empty()) {
                    if prior_sprites.contains(name.as_str()) || prior_sets.contains_key(name.as_str()) {
                        cross_segment_collision = true;
                        break;
                    }
                }
                if cross_segment_collision { break; }
                for (name, frames, blend) in &growth.sets[e0..seg.set_end] {
                    if let Some(&was_empty) = prior_sets.get(name.as_str()) {
                        if !(was_empty && frames.is_empty()) {
                            cross_segment_collision = true;
                            break;
                        }
                    }
                    if frames.is_empty() {
                        if let Some(prev_b) = prior_empty_blend {
                            if *blend != prev_b {
                                cross_segment_collision = true;
                                break;
                            }
                        }
                    }
                }
                if cross_segment_collision { break; }
                for name in growth.sprite_names[s0..seg.sprite_end].iter().filter(|n| !n.is_empty()) {
                    prior_sprites.insert(name.as_str());
                    prior_sets.insert(name.as_str(), false);
                }
                for (name, frames, blend) in &growth.sets[e0..seg.set_end] {
                    prior_sets.insert(name.as_str(), frames.is_empty());
                    if frames.is_empty() {
                        prior_empty_blend = Some(*blend);
                    }
                }
                s0 = seg.sprite_end;
                e0 = seg.set_end;
            }
        }
        let names_preserved = !empty_blend_changed
            && !cross_segment_collision
            && self.sprite_names.len() <= self.atlas.sprites.len()
            && growth.sprite_names.iter().filter(|name| !name.is_empty())
                .all(|name| {
                    self.names.get(name.as_str()).is_none_or(|&(sp, old)| {
                        sp.is_none() && old == SpriteSetId::EMPTY && final_sets.get(name.as_str()) == Some(&true)
                    })
                })
            && growth.sets.iter().all(|(name, _, _)| set_name_preserved(name));
        let old_descriptors = (!growth.atlas.palettes.is_empty()).then(|| self.atlas.sprites.clone());
        self.apply(growth);
        names_preserved && old_descriptors.as_ref()
            .is_none_or(|old| self.atlas.sprites.starts_with(old))
    }

    /// Adds `growth` (made for this description as it is now, or for
    /// another copy of it, see [`Growing`]): the same sprite ids, set ids,
    /// palette rows and layer values on every copy. A copy with the atlas
    /// pixels gets the new pixels too.
    pub fn apply(&mut self, growth: &Growth) {
        let first = self.atlas.sprites.len();
        self.atlas.grow(&growth.atlas);
        self.sprite_names.resize(first, String::new());
        if !growth.sprite_names.is_empty() || !growth.sets.is_empty() {
            self.names.prepare_write(growth.sprite_names.len() + growth.sets.len());
        }
        if !growth.sets.is_empty() {
            self.set_blend.prepare_write(growth.sets.len());
        }
        let single_segment = [GrowthSegment {
            sprite_end: growth.sprite_names.len(),
            set_end: growth.sets.len(),
            layer_value_end: growth.layer_values.len(),
        }];
        let segments = if growth.segments.is_empty() {
            &single_segment[..]
        } else {
            &growth.segments[..]
        };
        let (mut s0, mut e0, mut l0) = (0usize, 0usize, 0usize);
        for seg in segments {
            let new_names = &growth.sprite_names[s0..seg.sprite_end];
            self.sprite_names.extend_from_slice(new_names);
            for (offset, name) in new_names.iter().enumerate() {
                let id = SpriteId((first + s0 + offset) as u32);
                if !name.is_empty() {
                    let set = self.sets.single(id);
                    let key: std::sync::Arc<str> = std::sync::Arc::from(name.as_str());
                    self.names.insert(key, (Some(id), set));
                }
            }
            for (name, frames, blend) in &growth.sets[e0..seg.set_end] {
                let id = self.sets.add(frames);
                // (A set replaced: the layer values that drew it draw the new one.)
                let old_set = match self.names.get(name.as_str()).copied() {
                    Some((sp, old)) => {
                        self.names.insert(std::sync::Arc::from(name.as_str()), (sp, id));
                        Some(old)
                    }
                    None => {
                        self.names.insert(std::sync::Arc::from(name.as_str()), (None, id));
                        None
                    }
                };
                if let Some(old) = old_set {
                    for layer in &mut self.layers {
                        if let Some(&v) = self.values.get(&layer.name).and_then(|m| m.get(name.as_str())) {
                            if layer.lut.get(v as usize) == Some(&old) {
                                layer.lut[v as usize] = id;
                            }
                        }
                    }
                }
                self.set_blend.insert(id, *blend);
            }
            let seg_layer_values = &growth.layer_values[l0..seg.layer_value_end];
            if !seg_layer_values.is_empty() {
                let values = std::sync::Arc::make_mut(&mut self.values);
                for (i, names) in seg_layer_values {
                    let Some(layer) = self.layers.get_mut(*i) else { continue };
                    if layer.palette_bits > 0 && layer.index_bits > 0 && layer.lut.len() + names.len() > 1 << layer.index_bits {
                        log::error!("layer {}: more than {} sets, values that pick a palette change", layer.name, 1u32 << layer.index_bits);
                        render_errors::report(render_errors::Kind::ArtDescription, &format!("layer {}: too many palette sets", layer.name), format_args!("more than {} sets", 1u32 << layer.index_bits));
                    }
                    let layer_map = values.entry(layer.name.clone()).or_default();
                    layer_map.prepare_write(names.len());
                    layer.lut.reserve(names.len());
                    for n in names {
                        let Some((key, &(_, set))) = self.names.get_key_value(n.as_str()) else { continue };
                        layer_map.insert(key.clone(), layer.lut.len() as u32);
                        layer.lut.push(set);
                    }
                }
            }
            s0 = seg.sprite_end;
            e0 = seg.set_end;
            l0 = seg.layer_value_end;
        }
        self.fonts.extend(growth.fonts.iter().cloned());
        if !growth.named.is_empty() {
            std::sync::Arc::make_mut(&mut self.palette_rows).extend(growth.named.iter().cloned());
        }
        if !growth.unavailable.is_empty() {
            std::sync::Arc::make_mut(&mut self.unavailable).extend(growth.unavailable.iter().copied());
        }
    }
}

/// Append-friendly sprite name table indexed by `SpriteId`.
///
/// Backed by immutable shared `Arc<Vec<String>>` chunks so
/// [`Compiled::without_pixels`] and subsequent [`Compiled::apply`] calls share
/// base chunks in O(1) without cloning tens of thousands of `String`s.
#[derive(Clone, Debug, Default)]
pub struct SpriteNames {
    chunks: Vec<(usize, std::sync::Arc<Vec<String>>)>,
    len: usize,
}

/// Iterator over `&String` entries in [`SpriteNames`].
#[derive(Clone, Debug)]
pub struct SpriteNamesIter<'a> {
    chunks: std::slice::Iter<'a, (usize, std::sync::Arc<Vec<String>>)>,
    current: std::slice::Iter<'a, String>,
    remaining: usize,
}

impl<'a> Iterator for SpriteNamesIter<'a> {
    type Item = &'a String;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(item) = self.current.next() {
                self.remaining -= 1;
                return Some(item);
            }
            let (_, next_chunk) = self.chunks.next()?;
            self.current = next_chunk.iter();
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for SpriteNamesIter<'_> {
    #[inline]
    fn len(&self) -> usize {
        self.remaining
    }
}

impl std::iter::FusedIterator for SpriteNamesIter<'_> {}

impl SpriteNames {
    pub fn from_vec(values: Vec<String>) -> Self {
        if values.is_empty() {
            Self::default()
        } else {
            let len = values.len();
            Self { chunks: vec![(0, std::sync::Arc::new(values))], len }
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn get(&self, index: usize) -> Option<&String> {
        if index >= self.len {
            return None;
        }
        if self.chunks.len() == 1 {
            return self.chunks[0].1.get(index);
        }
        let pos = self.chunks.partition_point(|(start, _)| *start <= index).checked_sub(1)?;
        let (start, chunk) = &self.chunks[pos];
        chunk.get(index - start)
    }

    #[inline]
    pub fn iter(&self) -> SpriteNamesIter<'_> {
        SpriteNamesIter { chunks: self.chunks.iter(), current: [].iter(), remaining: self.len }
    }

    pub fn contains(&self, name: &String) -> bool {
        self.iter().any(|s| s == name)
    }

    pub fn to_vec(&self) -> Vec<String> {
        self.iter().cloned().collect()
    }

    pub fn push(&mut self, value: String) {
        if let Some((_, last)) = self.chunks.last_mut() {
            if let Some(vec) = std::sync::Arc::get_mut(last) {
                vec.push(value);
                self.len += 1;
                return;
            }
        }
        self.chunks.push((self.len, std::sync::Arc::new(vec![value])));
        self.len += 1;
    }

    pub fn extend_from_slice(&mut self, slice: &[String]) {
        if slice.is_empty() {
            return;
        }
        if let Some((_, last)) = self.chunks.last_mut() {
            if let Some(vec) = std::sync::Arc::get_mut(last) {
                vec.extend_from_slice(slice);
                self.len += slice.len();
                return;
            }
        }
        self.chunks.push((self.len, std::sync::Arc::new(slice.to_vec())));
        self.len += slice.len();
    }

    pub fn resize(&mut self, new_len: usize, value: String) {
        if new_len == self.len {
            return;
        }
        if new_len > self.len {
            let add = new_len - self.len;
            if let Some((_, last)) = self.chunks.last_mut() {
                if let Some(vec) = std::sync::Arc::get_mut(last) {
                    vec.resize(vec.len() + add, value);
                    self.len = new_len;
                    return;
                }
            }
            self.chunks.push((self.len, std::sync::Arc::new(vec![value; add])));
            self.len = new_len;
            return;
        }
        while let Some((start, last)) = self.chunks.last_mut() {
            if *start >= new_len {
                self.chunks.pop();
            } else {
                let keep = new_len - *start;
                if keep < last.len() {
                    std::sync::Arc::make_mut(last).truncate(keep);
                }
                break;
            }
        }
        self.len = new_len;
    }

    pub fn starts_with(&self, prefix: &SpriteNames) -> bool {
        if prefix.len > self.len {
            return false;
        }
        let mut checked = 0usize;
        for ((a_start, a_chunk), (b_start, b_chunk)) in self.chunks.iter().zip(&prefix.chunks) {
            if a_start == b_start && std::sync::Arc::ptr_eq(a_chunk, b_chunk) {
                checked = a_start + a_chunk.len();
            } else {
                break;
            }
        }
        if checked >= prefix.len {
            return true;
        }
        self.iter().skip(checked).take(prefix.len - checked).eq(prefix.iter().skip(checked))
    }

    /// Whether `self` and `other` share their base chunk allocation.
    pub fn shares_backing_with(&self, other: &SpriteNames) -> bool {
        self.chunks.first().zip(other.chunks.first()).is_some_and(|(a, b)| a.0 == b.0 && std::sync::Arc::ptr_eq(&a.1, &b.1))
    }
}

impl From<Vec<String>> for SpriteNames {
    fn from(values: Vec<String>) -> Self {
        Self::from_vec(values)
    }
}

impl<'a> IntoIterator for &'a SpriteNames {
    type Item = &'a String;
    type IntoIter = SpriteNamesIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl std::ops::Index<usize> for SpriteNames {
    type Output = String;

    #[inline]
    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("sprite_names index out of bounds")
    }
}

impl PartialEq for SpriteNames {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.starts_with(other)
    }
}

impl Eq for SpriteNames {}

impl PartialEq<Vec<String>> for SpriteNames {
    fn eq(&self, other: &Vec<String>) -> bool {
        self.len == other.len() && self.iter().eq(other.iter())
    }
}

impl PartialEq<[String]> for SpriteNames {
    fn eq(&self, other: &[String]) -> bool {
        self.len == other.len() && self.iter().eq(other.iter())
    }
}

const MAX_DELTA_LAYERS: usize = 16;

/// Copy-on-write layered map backed by shared `Arc<FastMap<K, V>>` layers.
///
/// Cloning shares every layer in O(1); subsequent writes push a small delta
/// layer on top of shared base layers instead of deep-cloning the base map.
#[derive(Clone, Debug)]
pub(crate) struct LayeredMap<K, V> {
    layers: Vec<std::sync::Arc<FastMap<K, V>>>,
}

impl<K, V> Default for LayeredMap<K, V> {
    fn default() -> Self {
        Self { layers: Vec::new() }
    }
}

impl<K: Eq + Hash + Clone, V: Clone> LayeredMap<K, V> {
    pub(crate) fn from_map(map: FastMap<K, V>) -> Self {
        if map.is_empty() {
            Self::default()
        } else {
            Self { layers: vec![std::sync::Arc::new(map)] }
        }
    }

    #[inline]
    pub(crate) fn get<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
    {
        for layer in self.layers.iter().rev() {
            if let Some(value) = layer.get(key) {
                return Some(value);
            }
        }
        None
    }

    #[inline]
    pub(crate) fn get_key_value<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: std::borrow::Borrow<Q>,
    {
        for layer in self.layers.iter().rev() {
            if let Some(pair) = layer.get_key_value(key) {
                return Some(pair);
            }
        }
        None
    }

    #[inline]
    pub(crate) fn contains_key<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> bool
    where
        K: std::borrow::Borrow<Q>,
    {
        self.get(key).is_some()
    }

    fn writable_top(&mut self, extra: usize) -> &mut FastMap<K, V> {
        if self.layers.last().is_some_and(|l| std::sync::Arc::strong_count(l) == 1) {
            let map = std::sync::Arc::get_mut(self.layers.last_mut().unwrap()).unwrap();
            map.reserve(extra);
            return map;
        }
        // Keep layers[0] (the potentially huge base map) immutable and shared,
        // compacting only small delta layers when too many accumulate.
        if self.layers.len() > MAX_DELTA_LAYERS {
            let delta_cap: usize = self.layers[1..].iter().map(|l| l.len()).sum::<usize>() + extra;
            let mut merged = FastMap::with_capacity_and_hasher(delta_cap, FastBuildHasher);
            for layer in self.layers.drain(1..) {
                for (k, v) in layer.iter() {
                    merged.insert(k.clone(), v.clone());
                }
            }
            self.layers.push(std::sync::Arc::new(merged));
        } else {
            self.layers.push(std::sync::Arc::new(FastMap::with_capacity_and_hasher(extra, FastBuildHasher)));
        }
        std::sync::Arc::get_mut(self.layers.last_mut().unwrap()).unwrap()
    }

    pub(crate) fn prepare_write(&mut self, extra: usize) {
        let _ = self.writable_top(extra);
    }

    #[inline]
    pub(crate) fn insert(&mut self, key: K, value: V) {
        self.writable_top(1).insert(key, value);
    }

    pub(crate) fn iter(&self) -> Vec<(&K, &V)> {
        match self.layers.as_slice() {
            [] => Vec::new(),
            [only] => only.iter().collect(),
            [base, deltas @ ..] => {
                let mut overridden: FastSet<&K> = FastSet::default();
                let mut out = Vec::with_capacity(base.len() + deltas.iter().map(|d| d.len()).sum::<usize>());
                for layer in deltas.iter().rev() {
                    for (k, v) in layer.iter() {
                        if overridden.insert(k) {
                            out.push((k, v));
                        }
                    }
                }
                for (k, v) in base.iter() {
                    if !overridden.contains(k) {
                        out.push((k, v));
                    }
                }
                out
            }
        }
    }

    pub(crate) fn shares_base_with(&self, other: &Self) -> bool {
        self.layers.first().zip(other.layers.first()).is_some_and(|(a, b)| std::sync::Arc::ptr_eq(a, b))
    }
}

/// A description turned into renderer tables.
pub struct Compiled {
    pub layout: Layout,
    pub step: (u32, u32),
    pub color: ColorModel,
    pub atlas: tile_render::Atlas,
    pub sets: SpriteSets,
    pub layers: Vec<LayerSpec>,
    /// Name of every sprite, by `SpriteId`.
    pub sprite_names: SpriteNames,
    values: std::sync::Arc<HashMap<String, LayeredMap<std::sync::Arc<str>, u32>>>,
    /// Combined sprite-id + set-id lookup table keyed by shared `Arc<str>`.
    names: LayeredMap<std::sync::Arc<str>, (Option<SpriteId>, SpriteSetId)>,
    set_blend: LayeredMap<SpriteSetId, Blend>,
    /// The font faces that loaded, by name, in the order of
    /// `TileWorld::fonts` (see [`Compiled::font`]).
    pub fonts: Vec<(String, std::sync::Arc<tile_render::gpu_text::Face>)>,
    /// The row of every palette (see [`Description::palettes`]).
    palette_rows: std::sync::Arc<HashMap<String, u32>>,
    /// Source sprites that could not fit in the atlas. Their transparent
    /// descriptors preserve ids but must not satisfy visible-art readiness.
    unavailable: std::sync::Arc<BTreeSet<u32>>,
}

impl Compiled {
    /// An empty placeholder description (`1×1` orthogonal grid, no sprites or
    /// pages), useful for starting a viewer while the real atlas compiles.
    pub fn empty() -> Compiled {
        struct NoImages;
        impl ImageLoader for NoImages {
            fn load(&self, _: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                Err("empty description has no images".into())
            }
        }
        Description::parse("grid = { layout = \"orthogonal\", step = [1, 1] }")
            .expect("minimal grid")
            .compile(&NoImages, 16)
            .expect("minimal compiled")
    }

    /// A copy without the atlas pixels (sprite placements, names, sets and
    /// layers kept): what everything but the atlas upload needs, at a
    /// fraction of the memory. Shares immutable name and lookup `Arc` tables
    /// so neither this call nor subsequent [`Compiled::apply`] calls deep-clone
    /// base string tables.
    pub fn without_pixels(&self) -> Compiled {
        Compiled {
            layout: self.layout,
            step: self.step,
            color: self.color,
            atlas: tile_render::Atlas {
                page_size: self.atlas.page_size,
                pages: Vec::new(),
                index_pages: Vec::new(),
                sprites: self.atlas.sprites.clone(),
                palettes: self.atlas.palettes.clone(),
                named_palettes: self.atlas.named_palettes,
            },
            sets: self.sets.clone(),
            layers: self.layers.clone(),
            sprite_names: self.sprite_names.clone(),
            values: self.values.clone(),
            names: self.names.clone(),
            set_blend: self.set_blend.clone(),
            fonts: self.fonts.clone(),
            palette_rows: self.palette_rows.clone(),
            unavailable: self.unavailable.clone(),
        }
    }

    /// Whether `self` and `other` share their underlying base metadata `Arc`
    /// allocations (sprite names, name lookup table, and layer value maps).
    pub fn shares_tables_with(&self, other: &Compiled) -> bool {
        let names_ok = (self.sprite_names.is_empty() && other.sprite_names.is_empty())
            || self.sprite_names.shares_backing_with(&other.sprite_names);
        let lookup_ok = (self.names.layers.is_empty() && other.names.layers.is_empty())
            || self.names.shares_base_with(&other.names);
        let values_ok = std::sync::Arc::ptr_eq(&self.values, &other.values)
            || self.values.iter().all(|(k, v)| other.values.get(k).is_some_and(|ov| v.layers.is_empty() || v.shares_base_with(ov)));
        names_ok && lookup_ok && values_ok
    }

    /// The row of palette `name` (for a free sprite, `FreeSprite::palette`).
    pub fn palette(&self, name: &str) -> Option<u32> {
        self.palette_rows.get(name).copied()
    }

    /// Sprite `name`.
    pub fn sprite(&self, name: &str) -> Option<SpriteId> {
        self.names.get(name).and_then(|&(sp, _)| sp)
    }

    /// Whether this id has compiled art, including any zoomed-out twin.
    /// Transparent source art is available; a transparent placeholder made
    /// because a sprite did not fit the atlas is unavailable.
    pub fn sprite_available(&self, id: SpriteId) -> bool {
        let Some(sprite) = self.atlas.sprites.get(id.0 as usize) else { return false };
        !self.unavailable.contains(&id.0) && (sprite.downscaled == 0 || !self.unavailable.contains(&(sprite.downscaled - 1)))
    }

    /// Whether a named set has at least one frame and every frame's art
    /// was compiled. This does not mistake omitted art for a valid clear
    /// sprite just because its numeric placeholder exists.
    pub fn set_available(&self, name: &str) -> bool {
        let Some((set, _)) = self.set(name) else { return false };
        let mut frames = (0..).map_while(|i| self.sets.frame(set, i)).peekable();
        frames.peek().is_some() && frames.all(|id| self.sprite_available(id))
    }

    /// The cell value that draws set `set` on layer `layer` with palette row
    /// `palette` (0: none; else the layer must have `palettes = true`).
    pub fn value_in(&self, layer: &str, set: &str, palette: u32) -> Option<u32> {
        let index = self.value(layer, set)?;
        self.layers.iter().find(|l| l.name == layer)?.value_in(index, palette)
    }

    /// The cell value that draws set `set` on layer `layer` (0 = nothing).
    pub fn value(&self, layer: &str, set: &str) -> Option<u32> {
        self.values.get(layer)?.get(set).copied()
    }

    /// The set (sprite, or named animation) for a free sprite, and how it
    /// blends.
    /// The sets whose names start with `prefix`, by name.
    pub fn sets_with_prefix<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = (&'a str, SpriteSetId)> + 'a {
        let mut matched: Vec<(&'a str, SpriteSetId)> = self
            .names
            .iter()
            .into_iter()
            .filter_map(|(n, &(_, id))| n.starts_with(prefix).then_some((n.as_ref(), id)))
            .collect();
        matched.sort_unstable_by(|a, b| a.0.cmp(b.0));
        matched.into_iter()
    }

    pub fn set(&self, name: &str) -> Option<(SpriteSetId, Blend)> {
        let id = self.names.get(name)?.1;
        Some((id, self.set_blend.get(&id).copied().unwrap_or_default()))
    }

    /// Font face `name`: its index (`OutlineGlyph::font`) and the face.
    pub fn font(&self, name: &str) -> Option<(u32, &tile_render::gpu_text::Face)> {
        self.fonts.iter().position(|(n, _)| n == name).map(|i| (i as u32, &*self.fonts[i].1))
    }

    pub fn layer_index(&self, layer: &str) -> Option<usize> {
        self.layers.iter().position(|l| l.name == layer)
    }

    /// An empty world of `cols × rows` cells with all layers.
    pub fn world(&self, cols: u32, rows: u32, wrap_x: bool, wrap_y: bool) -> tile_render::TileWorld {
        let grid = Grid { cols, rows, layout: self.layout, wrap_x, wrap_y, step: self.step };
        let mut world = tile_render::TileWorld::new(grid, self.sets.clone());
        world.color = self.color;
        world.fonts = self.fonts.iter().map(|(_, f)| f.clone()).collect();
        for l in &self.layers {
            world.add_layer(l.clone());
        }
        world
    }
}


/// The anchor marked for the `size` cell at `at` of `frame` (an image of
/// `image` size; see `SheetDesc::anchor_marks`): minus the offsets of the
/// `mark` pixels in the row above and the column left of it, if both are
/// there.
fn anchor_marked(f: &Frames, frame: usize, image: (u32, u32), (x, y): (u32, u32), (w, h): (u32, u32), mark: [u8; 3]) -> Option<[i32; 2]> {
    let is_mark = |px: [u8; 4]| px[3] != 0 && (0..3).all(|c| px[c].abs_diff(mark[c]) <= 8);
    let (x0, y0) = (x.checked_sub(1)?, y.checked_sub(1)?);
    let hx = (0..w).find(|&i| x + i < image.0 && is_mark(f.pixel(frame, x + i, y0)))?;
    let hy = (0..h).find(|&j| y + j < image.1 && is_mark(f.pixel(frame, x0, y + j)))?;
    Some([-(hx as i32), -(hy as i32)])
}

/// The atlas page size of most descriptions: small enough for 32-bit
/// processes and software renderers (the atlas texture holds as many pages
/// as are in use, all of this size).
pub const DEFAULT_PAGE: u32 = 2048;

/// The largest page every device takes (wgpu's default limits): for
/// compiles not tied to one, or when its limit is unknown.
pub const ANY_DEVICE_PAGE: u32 = 8192;

/// The side of the (square) atlas pages for a description whose largest
/// sprite has side `largest`, on a renderer taking pages of at most
/// `max_page` (its device's `max_texture_dimension_2d`): [`DEFAULT_PAGE`],
/// larger only as far as that sprite needs (in steps of 256), never past
/// `max_page`. Every side compiling a description (one that draws, one that
/// keeps only the tables) gets the same size from the same two numbers.
pub fn page_size(largest: u32, max_page: u32) -> u32 {
    largest.next_multiple_of(256).max(DEFAULT_PAGE).min(max_page.max(1))
}

/// The smallest box `[x, y, width, height]` holding every pixel of `img`
/// that is not blank (alpha 0); `None` if all are.
fn opaque_box(img: &RgbaImage) -> Option<[u32; 4]> {
    let w = img.width as usize;
    let h = img.height;
    let (mut top, mut bottom, mut left, mut right) = (h, 0u32, img.width, 0u32);
    for y in 0..h {
        let row = &img.pixels[y as usize * w..(y as usize + 1) * w];
        let Some(first) = row.iter().position(|px| px[3] != 0) else { continue };
        let last = first + row[first..].iter().rposition(|px| px[3] != 0).unwrap();
        if top == h { top = y; }
        bottom = y;
        left = left.min(first as u32);
        right = right.max(last as u32);
    }
    (top < h).then(|| [left, top, right - left + 1, bottom - top + 1])
}

/// Allocation-free opaque bounding box directly over an indexed image sub-rect
/// using a 256-entry alpha lookup table.
fn opaque_box_indexed(img: &IndexImage, row_pal: &[u32], x0: u32, y0: u32, cw: u32, ch: u32) -> Option<[u32; 4]> {
    let mut opaque = [false; 256];
    for (i, &c) in row_pal.iter().take(256).enumerate() {
        opaque[i] = (c >> 24) != 0;
    }
    let stride = img.width as usize;
    let x0u = x0 as usize;
    let cwu = cw as usize;
    let (mut top, mut bottom, mut left, mut right) = (ch, 0u32, cw, 0u32);
    for y in 0..ch {
        let start = (y0 + y) as usize * stride + x0u;
        let row = &img.pixels[start..start + cwu];
        let Some(first) = row.iter().position(|&idx| opaque[idx as usize]) else { continue };
        let last = first + row[first..].iter().rposition(|&idx| opaque[idx as usize]).unwrap();
        if top == ch { top = y; }
        bottom = y;
        left = left.min(first as u32);
        right = right.max(last as u32);
    }
    (top < ch).then(|| [left, top, right - left + 1, bottom - top + 1])
}

fn hash_toml_value(v: &toml::Value, h: &mut impl Hasher) {
    match v {
        toml::Value::String(s) => { 0u8.hash(h); s.hash(h); }
        toml::Value::Integer(i) => { 1u8.hash(h); i.hash(h); }
        toml::Value::Float(f) => { 2u8.hash(h); f.to_bits().hash(h); }
        toml::Value::Boolean(b) => { 3u8.hash(h); b.hash(h); }
        toml::Value::Datetime(d) => { 4u8.hash(h); d.to_string().hash(h); }
        toml::Value::Array(a) => {
            5u8.hash(h);
            a.len().hash(h);
            for item in a {
                hash_toml_value(item, h);
            }
        }
        toml::Value::Table(t) => {
            6u8.hash(h);
            hash_toml_table(t, h);
        }
    }
}

fn hash_toml_table(t: &toml::Table, h: &mut impl Hasher) {
    t.len().hash(h);
    for (k, v) in t {
        k.hash(h);
        hash_toml_value(v, h);
    }
}

fn matching_sorted_pair<'n>(
    pattern: &str,
    sorted_names: &[&'n str],
    base_sheet_len: &HashMap<String, u32>,
    delta_sheet_len: &HashMap<String, u32>,
) -> Vec<&'n str> {
    let prefix = pattern.strip_suffix('*').unwrap_or(pattern);
    let start = sorted_names.partition_point(|n| *n < prefix);
    let mut matched: Vec<&'n str> = Vec::new();
    for &n in &sorted_names[start..] {
        if !n.starts_with(prefix) {
            break;
        }
        matched.push(n);
    }
    if let Some(sheet) = prefix
        .strip_suffix('/')
        .filter(|s| base_sheet_len.contains_key(*s) || delta_sheet_len.contains_key(*s))
    {
        matched.sort_by_key(|n| n[sheet.len() + 1..].parse::<u32>().unwrap_or(u32::MAX));
    }
    matched
}

/// Allocates final RGBA and index atlas pages and blits deferred `PendingBlit`s
/// directly into each page in parallel across pages (with zero intermediate
/// `RgbaSlice` crops and zero thread spawns when `max_threads <= 1`).
fn build_pages_parallel(
    page_size: u32,
    rgba_count: u32,
    index_count: u32,
    blits: Vec<PendingBlit>,
    max_threads: usize,
) -> (Vec<RgbaImage>, Vec<IndexImage>) {
    let mut rgba_bins: Vec<Vec<PendingBlit>> = (0..rgba_count).map(|_| Vec::new()).collect();
    let mut index_bins: Vec<Vec<PendingBlit>> = (0..index_count).map(|_| Vec::new()).collect();
    for b in blits {
        match &b.pixels {
            PendingPixels::RgbaOwned(_) | PendingPixels::RgbaSlice { .. } => {
                if let Some(bin) = rgba_bins.get_mut(b.page as usize) {
                    bin.push(b);
                }
            }
            PendingPixels::IndexArc(_) => {
                if let Some(bin) = index_bins.get_mut(b.page as usize) {
                    bin.push(b);
                }
            }
        }
    }
    let build_rgba = |bin: &[PendingBlit]| -> RgbaImage {
        let mut page = RgbaImage::new(page_size, page_size);
        for b in bin {
            match &b.pixels {
                PendingPixels::RgbaOwned(img) => page.blit(img, 0, 0, img.width, img.height, b.x, b.y),
                PendingPixels::RgbaSlice { image, sx, sy, w, h } => page.blit(image, *sx, *sy, *w, *h, b.x, b.y),
                PendingPixels::IndexArc(_) => {}
            }
        }
        page
    };
    let build_index = |bin: &[PendingBlit]| -> IndexImage {
        let mut page = IndexImage::new(page_size, page_size);
        for b in bin {
            if let PendingPixels::IndexArc(img) = &b.pixels {
                page.blit(img, 0, 0, img.width, img.height, b.x, b.y);
            }
        }
        page
    };
    let total_pages = rgba_bins.len() + index_bins.len();
    let threads = effective_threads(max_threads).min(total_pages);
    let (mut pages, index_pages): (Vec<RgbaImage>, Vec<IndexImage>) = if threads <= 1 || total_pages < 2 {
        let pages = rgba_bins.iter().map(|b| build_rgba(b)).collect();
        let index_pages = index_bins.iter().map(|b| build_index(b)).collect();
        (pages, index_pages)
    } else {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let r_len = rgba_bins.len();
        let rgba_ref = &rgba_bins;
        let index_ref = &index_bins;
        let partials: Vec<(Vec<(usize, RgbaImage)>, Vec<(usize, IndexImage)>)> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(threads);
            for _ in 0..threads {
                let next = &next;
                handles.push(scope.spawn(move || {
                    let mut r_local = Vec::new();
                    let mut i_local = Vec::new();
                    loop {
                        let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if k >= total_pages {
                            break;
                        }
                        if k < r_len {
                            r_local.push((k, build_rgba(&rgba_ref[k])));
                        } else {
                            let j = k - r_len;
                            i_local.push((j, build_index(&index_ref[j])));
                        }
                    }
                    (r_local, i_local)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut r_out: Vec<Option<RgbaImage>> = (0..r_len).map(|_| None).collect();
        let mut i_out: Vec<Option<IndexImage>> = (0..index_bins.len()).map(|_| None).collect();
        for (rl, il) in partials {
            for (k, img) in rl {
                r_out[k] = Some(img);
            }
            for (j, img) in il {
                i_out[j] = Some(img);
            }
        }
        (
            r_out.into_iter().map(Option::unwrap).collect(),
            i_out.into_iter().map(Option::unwrap).collect(),
        )
    };
    if pages.is_empty() {
        pages.push(RgbaImage::new(1, 1));
    }
    (pages, index_pages)
}

/// Coalesces consecutive side-by-side pending blits on the same `(is_rgba, page, y)`
/// shelf row (`next.x == cur.x + cur.w`) into wider horizontal strip blits,
/// copying pixels directly from shared source frames/sheets in parallel across
/// worker threads with zero intermediate per-sprite clones.
fn coalesce_pending_blits_parallel(blits: Vec<PendingBlit>, max_threads: usize) -> Vec<Blit> {
    if blits.is_empty() {
        return Vec::new();
    }
    struct StripSpec {
        start: usize,
        end: usize,
        rgba: bool,
        page: u32,
        x: u32,
        y: u32,
        total_w: u32,
        max_h: u32,
    }
    let mut specs: Vec<StripSpec> = Vec::new();
    let mut i = 0;
    while i < blits.len() {
        let (rgba0, w0, h0) = blits[i].pixels.dims();
        let page0 = blits[i].page;
        let x0 = blits[i].x;
        let y0 = blits[i].y;
        let mut end = i + 1;
        let mut total_w = w0;
        let mut max_h = h0;
        let mut area_sum = u64::from(w0) * u64::from(h0);
        if blits.len() >= 8 {
            while end < blits.len() {
                let b = &blits[end];
                let (rgba, w, h) = b.pixels.dims();
                if rgba != rgba0 || b.page != page0 || b.y != y0 || b.x != x0 + total_w {
                    break;
                }
                let next_w = total_w + w;
                let next_h = max_h.max(h);
                let next_area = area_sum + u64::from(w) * u64::from(h);
                if u64::from(next_w) * u64::from(next_h) > next_area.saturating_mul(2) + 256 {
                    break;
                }
                total_w = next_w;
                max_h = next_h;
                area_sum = next_area;
                end += 1;
            }
        }
        specs.push(StripSpec { start: i, end, rgba: rgba0, page: page0, x: x0, y: y0, total_w, max_h });
        i = end;
    }

    let build_one = |spec: &StripSpec| -> Blit {
        if spec.end == spec.start + 1 {
            let b = &blits[spec.start];
            let pixels = match &b.pixels {
                PendingPixels::RgbaOwned(img) => BlitPixels::Rgba(img.clone()),
                PendingPixels::RgbaSlice { image, sx, sy, w, h } => BlitPixels::Rgba(image.crop(*sx, *sy, *w, *h)),
                PendingPixels::IndexArc(img) => BlitPixels::Index((**img).clone()),
            };
            return Blit { page: spec.page, x: spec.x, y: spec.y, pixels };
        }
        if spec.rgba {
            let mut strip = RgbaImage::new(spec.total_w, spec.max_h);
            let mut dx = 0u32;
            for b in &blits[spec.start..spec.end] {
                match &b.pixels {
                    PendingPixels::RgbaOwned(img) => {
                        strip.blit(img, 0, 0, img.width, img.height, dx, 0);
                        dx += img.width;
                    }
                    PendingPixels::RgbaSlice { image, sx, sy, w, h } => {
                        strip.blit(image, *sx, *sy, *w, *h, dx, 0);
                        dx += *w;
                    }
                    PendingPixels::IndexArc(_) => unreachable!("mixed strip"),
                }
            }
            Blit { page: spec.page, x: spec.x, y: spec.y, pixels: BlitPixels::Rgba(strip) }
        } else {
            let mut strip = IndexImage::new(spec.total_w, spec.max_h);
            let mut dx = 0u32;
            for b in &blits[spec.start..spec.end] {
                match &b.pixels {
                    PendingPixels::IndexArc(img) => {
                        strip.blit(img, 0, 0, img.width, img.height, dx, 0);
                        dx += img.width;
                    }
                    _ => unreachable!("mixed strip"),
                }
            }
            Blit { page: spec.page, x: spec.x, y: spec.y, pixels: BlitPixels::Index(strip) }
        }
    };

    let threads = effective_threads(max_threads).min(specs.len());
    if specs.len() < 4 || threads <= 1 {
        return specs.iter().map(build_one).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let specs_ref = &specs;
    let partials: Vec<Vec<(usize, Blit)>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let next = &next;
            let build_one = &build_one;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= specs_ref.len() {
                        break;
                    }
                    local.push((idx, build_one(&specs_ref[idx])));
                }
                local
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut out: Vec<Option<Blit>> = (0..specs.len()).map(|_| None).collect();
    for local in partials {
        for (idx, blit) in local {
            out[idx] = Some(blit);
        }
    }
    out.into_iter().map(Option::unwrap).collect()
}

/// Sampling policy for a declared sprite sheet. Only pure background
/// textures opt in to UI background sampling; dual-mask subpixel font sheets
/// opt in to [`Sampling::SubpixelDualMask`]; ordinary art keeps nearest pixels.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Sampling {
    #[default]
    Nearest,
    UiBackground,
    #[serde(rename = "subpixel_dual_mask", alias = "subpixel-dual-mask")]
    SubpixelDualMask,
}

impl Sampling {
    fn flag(self) -> u32 {
        match self {
            Self::Nearest => 0,
            Self::UiBackground => tile_render_shared::SAMPLING_UI_BACKGROUND,
            Self::SubpixelDualMask => tile_render_shared::SAMPLING_SUBPIXEL_DUAL_MASK,
        }
    }
}

/// Where a view showing the world `n` times smaller samples a sheet's
/// sprites (`sample_from = "..."`): every `n`-th pixel of every `n`-th row
/// from there (`tile_render_shared::placed`).
#[derive(Copy, Clone, Debug, Default, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SampleFrom {
    /// From the cell's top-left, all of it.
    #[default]
    Cell,
    /// From the top-left of the sprite's *box*, the smallest rectangle
    /// holding its non-blank pixels (see [`Description::blank_loader`]), as
    /// a game does that keeps sprites cropped to it: the sampling phase is
    /// then the box origin modulo the factor, so it varies from sprite to
    /// sprite, and only `box size / n` pixels (rounded down) are drawn, from
    /// the box's origin divided by `n` (rounded down) on. The boxes are found
    /// once, at compile time.
    Box,
}

/// How a view showing the world smaller draws a sheet's sprites
/// (`scaling = "..."`).
#[derive(Copy, Clone, Debug, Default, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SheetScaling {
    /// Shrunk, anchor divided (rounded toward zero).
    #[default]
    Scale,
    /// Shrunk, anchor kept.
    ScaleKeepAnchor,
    /// As it is (e.g. screen-space art).
    Keep,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The busy badge's hourglass: upright pixel art in every frame, the
    /// same box, its sand moving from the upper bulb to the lower one, and
    /// a last frame flipping over.
    #[test]
    fn hourglass_frames_drain_upright_and_flip() {
        let strip = hourglass("11x17:12").unwrap();
        assert_eq!((strip.width, strip.height), (132, 17));
        let gold = [232, 182, 58, 255];
        let outline = [28, 20, 10, 255];
        let sand = |k: u32, upper: bool| (0..11).flat_map(|x| (0..17).map(move |y| (x, y)))
            .filter(|&(_, y)| if upper { y < 8 } else { y > 8 })
            .filter(|&(x, y)| strip.get(k * 11 + x, y) == gold).count();
        assert!(sand(0, true) > 3 * sand(0, false).max(1), "full above at first");
        assert!(sand(10, false) > 3 * sand(10, true).max(1), "drained below at last");
        for k in 1..11 {
            assert!(sand(k, true) <= sand(k - 1, true) && sand(k, false) >= sand(k - 1, false), "frame {k} drains");
        }
        let rows = |k: u32| (0..17).filter(|&y| (0..11).any(|x| strip.get(k * 11 + x, y)[3] != 0)).count();
        for k in 0..11 {
            assert_eq!(rows(k), 17, "upright and the full box: frame {k}");
            // Every pixel is opaque or clear (crisp), and the shape's edge
            // is the outline.
            for y in 0..17 { for x in 0..11 { let p = strip.get(k * 11 + x, y); assert!(p[3] == 0 || p[3] == 255); } }
            assert_eq!(strip.get(k * 11 + 5, 0), outline);
            assert_eq!(strip.get(k * 11 + 5, 16), outline);
        }
        assert!(rows(11) < 9, "flipping over: seen edge on");
        assert!(hourglass("3x3:2").is_err());
    }

    #[test]
    fn outlines_go_around_the_outside() {
        // A 2-pixel ring (a hollow square) gets a 1-pixel band outside it,
        // none inside.
        let ring = RgbaImage::from_fn(8, 8, |x, y| if x < 2 || y < 2 || x > 5 || y > 5 { [9, 9, 9, 255] } else { [0; 4] });
        let o = outline(&ring, 1, [1, 2, 3, 255], false);
        assert_eq!((o.width, o.height), (10, 10));
        assert_eq!(o.get(0, 5), [1, 2, 3, 255]);
        assert_eq!(o.get(1, 5), [0; 4]);
        assert_eq!(o.get(5, 5), [0; 4]);
        // (Width 1 still rounds the corners: the diagonal neighbour is in.)
        assert_eq!(o.get(0, 0), [1, 2, 3, 255]);
    }

    #[test]
    fn smooth_ring_outline_keeps_the_centre_clear_and_has_fractional_coverage() {
        let ring = RgbaImage::from_fn(8, 8, |x, y| if x == 0 || y == 0 || x == 7 || y == 7 { [255; 4] } else { [0; 4] });
        let image = outline(&ring, 2, [255;4], true);
        assert_eq!(image.get(6,6)[3], 0);
        assert!(image.pixels.iter().any(|c| c[3] > 0 && c[3] < 255));
        assert!(image.pixels.iter().all(|c| c.iter().all(|channel| *channel == c[3])), "tint blending reads RGB coverage");
        assert_eq!(image.get(6,0)[3], 255);
    }

    #[test]
    fn painted_arrow_phases_preserve_art_and_move_between_whole_pixels() {
        let native = gilded_arrow("232,183,87,255:33x48").unwrap();
        let base = gilded_arrow("232,183,87,255:33x56@0").unwrap();
        let shifted = gilded_arrow("232,183,87,255:33x56@4").unwrap();
        let quarter = gilded_arrow("232,183,87,255:33x56@1").unwrap();
        for y in 0..48 { for x in 0..33 {
            assert_eq!(native.get(x,y), base.get(x,y+4));
            assert_eq!(native.get(x,y), shifted.get(x,y+5));
        }}
        assert_ne!(base.pixels, quarter.pixels);
        assert!(quarter.pixels.iter().any(|c| c[3] > 0 && c[3] < 255));
        assert!(native.pixels.iter().filter(|c| c[3] == 255).map(|c| c[0]).max().unwrap()
            - native.pixels.iter().filter(|c| c[3] == 255).map(|c| c[0]).min().unwrap() > 150);
    }

    #[test]
    fn arrows_point_down_and_are_outlined() {
        let a = arrow("255,255,0,255:21x30").unwrap();
        let row = |y: u32| (0..21).map(|x| a.get(x, y)).collect::<Vec<_>>();
        // Shaft at the top, middle third; the tip at the bottom middle.
        assert_eq!(row(1)[10], [255, 255, 0, 255]);
        assert_eq!(row(1)[2], [0; 4]);
        assert_eq!(row(28)[10], [255, 255, 0, 255]);
        assert_eq!(row(28)[9], [0, 0, 0, 255]);
        assert_eq!(row(29)[10], [0, 0, 0, 255]);
        assert_eq!(row(29)[9], [0; 4]);
        // The head is wider than the shaft.
        let wide = |y: u32| row(y).iter().filter(|p| **p == [255, 255, 0, 255]).count();
        assert!(wide(15) > 2 * wide(5));
        assert!(crosshair("1,2,3,255:15x15").unwrap().get(7, 7) == [0; 4]);
        assert!(arrow("1,2,3,4:2x9").is_err());
    }

    #[test]
    fn panes_divide_the_frame_and_free_ones_have_arrows_and_a_gap() {
        let c = [10, 20, 30, 255];
        let plain = panes("10,20,30,255:100x60:vertical21").unwrap();
        assert_eq!((plain.width, plain.height), (100, 60));
        // The frame, the divider at 1 + 98·2/3 = 66, clear panes.
        assert_eq!([plain.get(0, 0), plain.get(99, 59), plain.get(66, 30), plain.get(66, 1)], [c; 4]);
        assert_eq!(plain.get(33, 30), [0; 4]);
        assert_eq!(panes_centres(PanesSplit::Vertical2To1, (100, 60)), [(33, 30), (83, 30)]);
        assert_eq!(panes_centres(PanesSplit::Vertical1To1, (100, 60)), [(25, 30), (75, 30)]);
        assert_eq!(panes_centres(PanesSplit::Horizontal1To1, (100, 60)), [(50, 15), (50, 45)]);
        assert_eq!(panes_centres(PanesSplit::Standard, (100, 60)), [(50, 30)]);
        let free = panes("10,20,30,255:100x60:horizontal11:free").unwrap();
        // The divider (row 30) without its middle third (x 33..66).
        assert_eq!([free.get(10, 30), free.get(80, 30)], [c; 2]);
        assert_eq!(free.get(50, 30), [0; 4]);
        // Arrows around the top pane's middle (50, 15), their bases 8 and
        // their tips 11 pixels out.
        assert_eq!([free.get(42, 15), free.get(39, 15), free.get(58, 15), free.get(61, 15), free.get(50, 7), free.get(50, 4), free.get(50, 26)], [c; 7]);
        assert_eq!([free.get(38, 15), free.get(62, 15), free.get(50, 3), free.get(50, 27), free.get(50, 15)], [[0; 4]; 5]);
        // The head narrows: 7 pixels across at its base, 1 at its tip.
        assert_eq!((12..=18).filter(|&y| free.get(42, y) == c).count(), 7);
        assert_eq!((12..=18).filter(|&y| free.get(39, y) == c).count(), 1);
        let standard = panes("1,1,1,255:40x40:standard:free").unwrap();
        assert_eq!([standard.get(20, 12), standard.get(20, 28)], [[1, 1, 1, 255]; 2]);
        assert!(panes("1,1,1,255:40x40:diagonal").is_err());
        assert!(panes("1,1,1,255:40x40:standard:loose").is_err());
        assert!(panes("1,1,1,255:4x4:standard").is_err());
    }

    #[test]
    fn pointers_have_their_tip_at_one_one_and_a_translucent_outline() {
        let p = pointer("255,255,255,128:14x22").unwrap();
        let white = [255, 255, 255, 128];
        let edge = [0, 0, 0, 128];
        // The tip, outlined above and to the left, nothing beyond.
        assert_eq!(p.get(1, 1), white);
        assert_eq!((p.get(0, 1), p.get(1, 0)), (edge, edge));
        assert_eq!((p.get(0, 0), p.get(3, 1)), ([0; 4], [0; 4]));
        // The head widens downwards, the tail reaches the bottom right of it.
        let wide = |y: u32| (0..14).filter(|&x| p.get(x, y) == white).count();
        assert!(wide(12) > wide(4) && wide(4) > wide(1));
        let last = (0..14).filter(|&x| p.get(x, 20) == white).collect::<Vec<_>>();
        assert!(!last.is_empty() && last[0] > 4, "{last:?}");
        assert!(pointer("1,2,3,4:3x9").is_err());
    }

    #[test]
    fn glyphs_are_cells_of_text_on_their_background() {
        let (fg, bg) = ([255, 255, 255, 255], [0, 0, 0, 160]);
        let img = glyphs("255,255,255,255:0,0,0,160:2").unwrap();
        assert_eq!(glyph_cell(2), (12, 18));
        assert_eq!((img.width, img.height), (12 * GLYPHS.chars().count() as u32, 18));
        // The space is all background; "1" has its stem in the middle column
        // (glyph column 2, pixels 4..6), a row clear above it.
        let one = 12 * GLYPHS.find('1').unwrap() as u32;
        assert!((0..12).all(|x| (0..18).all(|y| img.get(x, y) == bg)));
        assert_eq!((img.get(one + 4, 2), img.get(one + 5, 15), img.get(one + 4, 1)), (fg, fg, bg));
        // The column right of the glyph stays clear.
        assert!((0..18).all(|y| img.get(one + 10, y) == bg && img.get(one + 11, y) == bg));
        assert!(glyphs("1,2,3,4:5,6,7,8:0").is_err());
        assert!(glyphs("1,2,3,4:5,6,7,8").is_err());
        assert_eq!(GLYPHS.chars().count(), GLYPH_ROWS.len());
        assert_eq!(&GLYPHS[..24], " 0123456789.%fpsmkingart", "existing glyph indices must stay stable");
    }

    #[test]
    fn rects_fill_in_order_and_repeat() {
        let img = rects("4x6; 0,0,0,255:1,0,2,6; 0,255,0,255:1,4,2,1*3,0,-2; 9,9,9,255:3,5,5,5").unwrap();
        assert_eq!((img.width, img.height), (4, 6));
        let col: Vec<[u8; 4]> = (0..6).map(|y| img.get(1, y)).collect();
        let (k, g) = ([0, 0, 0, 255], [0, 255, 0, 255]);
        assert_eq!(col, vec![g, k, g, k, g, k]);
        assert_eq!((img.get(0, 3), img.get(3, 5), img.get(3, 4)), ([0; 4], [9, 9, 9, 255], [0; 4]));
        assert!(rects("4x6; 1,2,3:0,0,1,1").is_err());
        assert!(rects("").is_err());
    }

    #[test]
    fn layers_may_carry_offsets_follow_phases_and_sweep_right_to_left() {
        let d = Description::parse(
            r#"
            grid = { layout = "staggered", step = [64, 32] }
            [images.a]
            source = "a.pcx"
            [sheets.s]
            image = "a"
            cell = [10, 10]
            [[layers]]
            name = "units"
            sets = ["s/*"]
            pass = 2
            per_cell_offset = true
            per_cell_phase = true
            ticks_per_frame = 0
            descending = true
            "#,
        )
        .unwrap();
        let c = d.compile(&Checker, 256).unwrap();
        let l = &c.layers[0];
        assert_eq!((l.per_cell_offset, l.per_cell_phase, l.ticks_per_frame, l.descending), (true, true, 0, true));
        let mut w = c.world(3, 3, true, false);
        w.set_offset(tile_render::LayerId(0), 1, 2, (-3, 4));
        assert!(w.passes()[0].descending);
        let mixed = Description::parse(
            r#"
            grid = { layout = "staggered", step = [64, 32] }
            [[layers]]
            name = "a"
            sets = []
            [[layers]]
            name = "b"
            sets = []
            descending = true
            "#,
        )
        .unwrap();
        assert!(mixed.compile(&Checker, 256).is_err(), "the layers of a pass sweep it one way");
    }

    struct Checker;
    impl ImageLoader for Checker {
        fn load(&self, source: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
            let seed = source.len() as u8;
            Ok(vec![RgbaImage::from_fn(40, 20, |x, y| [x as u8, y as u8, seed, 255])])
        }
    }

    /// Indexed images: frame `f` of "a.flc" is 8×4 indices `x + 10·f` (to
    /// 63), its colours grey ramps, index 0 clear, `shadow = true` making
    /// all but 9 clear; "pal" palettes are red ramps.
    struct Indexed;
    impl ImageLoader for Indexed {
        fn load(&self, source: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
            Ok(vec![RgbaImage::from_fn(8, 4, |x, y| [x as u8, y as u8, source.len() as u8, 255])])
        }
        fn indexed(&self, source: &str, options: &toml::Table) -> Result<Option<Vec<IndexedFrame>>, String> {
            if source != "a.flc" {
                return Ok(None);
            }
            let shadow = options.get("shadow").and_then(toml::Value::as_bool).unwrap_or(false);
            let palette: Vec<[u8; 4]> = (0..256u32).map(|i| if i == 0 || (shadow && i != 9) { [0; 4] } else { [i as u8, i as u8, i as u8, 255] }).collect();
            Ok(Some((0..3u32).map(|f| IndexedFrame { pixels: IndexImage::from_fn(8, 4, |x, _| (x + 10 * f) as u8), palette: palette.clone() }).collect()))
        }
        fn palette(&self, source: &str, _: &toml::Table) -> Result<Vec<[u8; 4]>, String> {
            let k = source.len() as u32;
            Ok((0..256u32).map(|i| [(i * k) as u8, 0, 0, 255]).collect())
        }
    }

    /// A resized or outlined sheet of an indexed image (the F7 screen's
    /// scaled pictures, `menu::screen` `screen_resized_region_*`) is cut in
    /// colours, in a whole compile and a growth alike, as the layout-only
    /// compile of the bridge accepts it; the image's plain sheet stays
    /// indexed. (A growth refused here left the viewer waiting for that art
    /// forever: its scenes, the game's close of F7 and a popup with them,
    /// were never shown.)
    #[test]
    fn resized_and_outlined_sheets_of_indexed_art_are_cut_in_colours() {
        let base = "grid = { layout = 'orthogonal', step = [8, 4] }\n[images.body]\nsource = 'a.flc'\n[sheets.body]\nimage = 'body'\ncell = [8, 4]\n";
        let addition = "[images.again]\nsource = 'a.flc'\n[sheets.small]\nimage = 'again'\ncell = [8, 4]\nresize = [4, 2]\nresize_step = [131072, 131072]\n[sheets.ring]\nimage = 'again'\ncell = [8, 4]\noutline = { width = 1, color = [1, 2, 3, 255] }\n";
        let check = |c: &Compiled, pixels: bool| {
            let sprite = |n: &str| c.atlas.sprites[c.sprite(n).unwrap().0 as usize];
            assert_eq!((sprite("small/0").width, sprite("small/0").height), (4, 2));
            assert_eq!((sprite("ring/0").width, sprite("ring/0").height), (10, 6));
            if pixels {
                assert_ne!(sprite("body/0").palette, 0, "the plain sheet stays indexed");
                assert_eq!((sprite("small/0").palette, sprite("ring/0").palette), (0, 0));
                // Every other index of every other row: indices 0 (clear), 2, 4, 6 in grey.
                let row = [[0; 4], [2, 2, 2, 255], [4, 4, 4, 255], [6, 6, 6, 255]];
                assert_eq!(sprite_pixels(c, "small/0"), [row, row].concat());
            }
        };
        let whole = Description::parse(&format!("{base}{addition}")).unwrap();
        check(&whole.compile(&Indexed, 64).unwrap(), true);
        check(&whole.compile_layout(&Indexed, 64).unwrap(), false);
        for pixels in [true, false] {
            let (mut compiled, mut growing) = Description::parse(base).unwrap().compile_growing(&Indexed, 64, pixels).unwrap();
            let growth = growing.grow(&compiled, addition, &Indexed).unwrap();
            compiled.apply(&growth);
            check(&compiled, pixels);
        }
    }

    /// A sheet whose pixels cannot be made, though its sizes can (the side
    /// without pixels took it): the pixel compile and growth keep its
    /// sprites, same names, ids and sizes, clear and unavailable, and the
    /// other sheets' art; the error is logged, nothing refused.
    #[test]
    fn a_sheet_whose_pixels_fail_keeps_the_tables_of_a_compile_without_them() {
        struct Unreadable;
        impl ImageLoader for Unreadable {
            fn load(&self, source: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                if source == "broken.pcx" { return Err("broken.pcx: truncated".into()); }
                Ok(vec![RgbaImage::from_fn(16, 8, |x, y| [x as u8, y as u8, 7, 255])])
            }
            fn sizes(&self, _: &str, _: &toml::Table) -> Result<Vec<(u32, u32)>, String> {
                Ok(vec![(16, 8)])
            }
        }
        let base = "grid = { layout = 'orthogonal', step = [8, 8] }\n[images.good]\nsource = 'good.pcx'\n[sheets.good]\nimage = 'good'\ncell = [8, 8]\n";
        let addition = "[images.bad]\nsource = 'broken.pcx'\n[sheets.bad]\nimage = 'bad'\ncell = [8, 8]\nscaled_origin = [0, 0]\n[images.more]\nsource = 'more.pcx'\n[sheets.more]\nimage = 'more'\ncell = [16, 8]\n";
        let tables = |c: &Compiled| (c.sprite_names.clone(), c.atlas.sprites.iter().map(|s| (s.width, s.height, s.anchor_x, s.anchor_y, s.downscaled)).collect::<Vec<_>>());
        let check = |c: &Compiled| {
            for n in ["bad/0", "bad/1"] { assert!(!c.sprite_available(c.sprite(n).unwrap()), "{n}"); }
            for n in ["good/0", "more/0"] { assert!(c.sprite_available(c.sprite(n).unwrap()), "{n}"); }
            assert_eq!(sprite_pixels(c, "bad/1"), vec![[0; 4]; 64]);
            assert_eq!(sprite_pixels(c, "more/0")[17], [1, 1, 7, 255]);
        };
        let whole = Description::parse(&format!("{base}{addition}")).unwrap();
        let drawn = whole.compile(&Unreadable, 64).unwrap();
        check(&drawn);
        assert_eq!(tables(&drawn), tables(&whole.compile_layout(&Unreadable, 64).unwrap()));
        let grown = [true, false].map(|pixels| {
            let (mut compiled, mut growing) = Description::parse(base).unwrap().compile_growing(&Unreadable, 64, pixels).unwrap();
            let growth = growing.grow(&compiled, addition, &Unreadable).unwrap();
            compiled.apply(&growth);
            compiled
        });
        check(&grown[0]);
        assert_eq!(tables(&grown[0]), tables(&grown[1]));
    }

    #[test]
    fn indexed_images_share_their_pixels_and_pick_named_palettes() {
        let text = r#"
            grid = { layout = "orthogonal", step = [8, 4] }
            [palettes.player]
            source = "pal{v}"
            variants = [1, 22]
            [palettes.army]
            base = "player@1"
            copy = [["player@22", 2, 5, 2]]
            [images.body]
            source = "a.flc"
            remap = [2, 6]
            [images.shadow]
            source = "a.flc"
            shadow = true
            [images.plain]
            source = "b.pcx"
            [images.colours]
            source = "a.flc"
            indexed = false
            [sheets.body]
            image = "body"
            all_frames = true
            cell = [8, 4]
            [sheets.shadow]
            image = "shadow"
            all_frames = true
            cell = [8, 4]
            [sheets.plain]
            image = "plain"
            cell = [8, 4]
            [sheets.colours]
            image = "colours"
            cell = [8, 4]
            [[layers]]
            name = "units"
            sets = ["body/*"]
            palettes = true
        "#;
        let c = Description::parse(text).unwrap().compile(&Indexed, 64).unwrap();
        let sprite = |n: &str| c.atlas.sprites[c.sprite(n).unwrap().0 as usize];
        // Every frame, indexed; the shadow on the body's pixels, its own row.
        let (body, shadow) = (sprite("body/2"), sprite("shadow/2"));
        assert_eq!((body.page, body.atlas_x, body.atlas_y), (shadow.page, shadow.atlas_x, shadow.atlas_y));
        assert!(body.palette != 0 && shadow.palette != 0 && body.palette != shadow.palette);
        assert_eq!((body.remap, shadow.remap), (tile_render_shared::remap_range(2, 6), 0));
        // Frames of one palette share its row; the colour images are not indexed.
        assert_eq!(sprite("body/0").palette, body.palette);
        assert_eq!((sprite("plain/0").palette, sprite("colours/0").palette), (0, 0));
        assert_eq!((c.atlas.index_pages.len(), c.atlas.pages.len()), (1, 1));
        // Named rows after the own ones (row 0 clear, body, shadow).
        assert_eq!(c.atlas.named_palettes, 3);
        let row = |name: &str| c.palette(name).unwrap();
        assert_eq!((row("army"), row("player@1"), row("player@22")), (1, 2, 3));
        let entry = |r: u32, i: u32| c.atlas.palettes[((c.atlas.named_palettes + r - 1) * tile_render_shared::PALETTE_SIZE + i) as usize].to_le_bytes();
        // (player@1: 4 · i, from "pal1"; player@22: 5 · i, from "pal22"; the army
        // row player@1's with entries 2, 3 of player@22 at 5, 6.)
        assert_eq!((entry(2, 3), entry(3, 3), entry(1, 5), entry(1, 7)), ([12, 0, 0, 255], [15, 0, 0, 255], [10, 0, 0, 255], [28, 0, 0, 255]));
        // Drawn: the body's frame 2 (indices 20..27) through player@22 where remapped (none are: 2..6).
        let tile = tile_render_shared::indexed_color(22, body.palette, body.remap, row("player@22"), c.atlas.named_palettes, &c.atlas.palettes);
        assert_eq!(tile, [22, 22, 22, 255]);
        let remapped = tile_render_shared::indexed_color(3, body.palette, body.remap, row("player@22"), c.atlas.named_palettes, &c.atlas.palettes);
        assert_eq!(remapped, [15, 0, 0, 255]);
        // A layer value picks a named palette in its upper bits.
        let v = c.value_in("units", "body/1", row("player@22")).unwrap();
        assert_eq!(v & 3, c.value("units", "body/1").unwrap());
        assert_eq!(c.layers[0].value_in(c.value("units", "body/1").unwrap(), 3), Some(v));
    }

    /// A real TrueType font as "test-font.ttf", where the environment names
    /// one (`TEST_FONT`).
    struct Fonts(std::path::PathBuf);
    impl ImageLoader for Fonts {
        fn load(&self, source: &str, options: &toml::Table) -> Result<Vec<RgbaImage>, String> {
            Checker.load(source, options)
        }
        fn font(&self, source: &str) -> Result<Vec<u8>, String> {
            if source != "test-font.ttf" { return Err(format!("{source}: no such font")) }
            std::fs::read(&self.0).map_err(|e| e.to_string())
        }
    }

    #[test]
    fn fonts_that_load_are_kept_by_name() {
        let d = Description::parse(
            r#"
            grid = { layout = "orthogonal", step = [64, 32] }
            [fonts."Test Sans"]
            source = "test-font.ttf"
            [fonts.missing]
            source = "none.ttf"
            "#,
        )
        .unwrap();
        // A loader without fonts: none, and the rest compiles.
        let c = d.compile(&Checker, 256).unwrap();
        assert_eq!(c.fonts.len(), 1);
        assert!(c.font(FALLBACK_FONT).is_some() && c.font("Test Sans").is_none());
        let Some(font) = std::env::var_os("TEST_FONT").map(std::path::PathBuf::from).filter(|f| f.is_file()) else {
            return eprintln!("no TEST_FONT, skipped");
        };
        for c in [d.compile(&Fonts(font.clone()), 256).unwrap(), d.compile_layout(&Fonts(font), 256).unwrap().without_pixels()] {
            let (index, face) = c.font("Test Sans").expect("loaded");
            assert_eq!(index, 0);
            assert!(face.glyph('R').is_some());
            assert!(c.font("missing").is_none());
            assert_eq!(c.world(2, 2, false, false).fonts.len(), 2);
        }
    }

    #[test]
    fn explicit_background_sampling_preserves_source_origins_across_compile_modes_and_growth() {
        let source = r#"
            grid = { layout = "orthogonal", step = [1, 1] }
            [images.a]
            source = "a.pcx"
            [sheets.texture]
            image = "a"
            origin = [4, 2]
            cell = [24, 16]
            grid = [1, 1]
            sampling = "ui-background"
            [sheets.texture_crop]
            sprite = "texture/0"
            origin = [3, 5]
            cell = [8, 8]
            grid = [1, 1]
            sampling = "ui-background"
            [sheets.control_crop]
            sprite = "texture/0"
            cell = [8, 8]
            grid = [1, 1]
        "#;
        let desc = Description::parse(source).unwrap();
        let expected = [("texture/0", 1, (4, 2)), ("texture_crop/0", 1, (7, 7)), ("control_crop/0", 0, (4, 2))];
        let check = |compiled: &Compiled| {
            for (name, sampling, origin) in expected {
                let id = compiled.sprite(name).unwrap();
                let sprite = compiled.atlas.sprites[id.0 as usize];
                assert_eq!(sprite.sampling, sampling, "{name}");
                assert_eq!((sprite.sampling_origin_x, sprite.sampling_origin_y), origin, "{name}");
            }
        };
        check(&desc.compile(&Checker, 128).unwrap());
        check(&desc.compile_layout(&Checker, 128).unwrap());
        let mut cache = SheetCache::new();
        check(&desc.compile_cached(&Checker, 128, &mut cache).unwrap());
        check(&desc.compile_cached(&Checker, 128, &mut cache).unwrap());
        let (mut compiled, mut growing) = Description::parse("grid = { layout = 'orthogonal', step = [1, 1] }").unwrap().compile_growing(&Checker, 128, true).unwrap();
        let addition = source.lines().skip(2).collect::<Vec<_>>().join("\n");
        let growth = growing.grow(&compiled, &addition, &Checker).unwrap();
        compiled.apply(&growth);
        check(&compiled);
    }

    #[test]
    fn background_sampling_does_not_accept_art_with_a_baked_resize_or_outline() {
        for operation in ["resize = [8, 8]", "outline = { width = 1, color = [1,2,3,255] }"] {
            let source = format!("grid = {{ layout = 'orthogonal', step = [1, 1] }}\n[images.a]\nsource = 'a.pcx'\n[sheets.background]\nimage = 'a'\ncell = [16, 16]\ngrid = [1, 1]\nsampling = 'ui-background'\n{operation}\n");
            let desc = Description::parse(&source).unwrap();
            assert!(desc.compile(&Checker, 128).err().unwrap().to_string().contains("requires unresized source art"));
        }
    }

    /// Indexed source for alpha-mask tests. Every used index keeps an
    /// identifiable colour, with optional keyed or partial transparency.
    struct MaskedIndexed;
    impl ImageLoader for MaskedIndexed {
        fn load(&self, _: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
            Err("indexed fixture should not load RGBA".into())
        }
        fn sizes(&self, source: &str, _: &toml::Table) -> Result<Vec<(u32, u32)>, String> {
            Ok(vec![if source == "full" { (257, 1) } else { (8, 2) }])
        }
        fn indexed(&self, source: &str, options: &toml::Table) -> Result<Option<Vec<IndexedFrame>>, String> {
            let clear = options.get("clear").and_then(toml::Value::as_integer);
            let palette = (0..256).map(|i| [i as u8, 255 - i as u8, 17, if clear == Some(i) { 0 } else if i == 3 { 99 } else { 255 }]).collect();
            let pixels = if source == "full" { IndexImage::from_fn(257, 1, |x, _| x as u8) } else { IndexImage::from_fn(8, 2, |x, y| ((x + 2 * y) % 8) as u8) };
            Ok(Some(vec![IndexedFrame { pixels, palette }]))
        }
        fn palette(&self, _: &str, _: &toml::Table) -> Result<Vec<[u8; 4]>, String> {
            Ok((0..256).map(|i| [37, i as u8, 99, 255]).collect())
        }
    }

    fn indexed_sprite_pixels(compiled: &Compiled, name: &str, named: u32) -> Vec<[u32; 4]> {
        let s = compiled.atlas.sprites[compiled.sprite(name).unwrap().0 as usize];
        (0..s.height).flat_map(|y| (0..s.width).map(move |x| {
            let index = compiled.atlas.index_pages[s.page as usize].get(s.atlas_x + x, s.atlas_y + y) as u32;
            tile_render_shared::indexed_color(index, s.palette, s.remap, named, compiled.atlas.named_palettes, &compiled.atlas.palettes)
        })).collect()
    }

    const MASKED_RGBA_SHEETS: &str = r#"
        [images.art]
        source = "a.pcx"
        [sheets.original]
        image = "art"
        origin = [3, 2]
        cell = [8, 6]
        grid = [1, 1]
        anchor = [-2, 4]
        scaling = "keep"
        [sheets.keep]
        image = "art"
        origin = [3, 2]
        cell = [8, 6]
        grid = [1, 1]
        anchor = [-2, 4]
        scaling = "keep"
        sampling = "ui-background"
        alpha_keep = [[1, 1, 4, 3], [4, 2, 3, 3]]
        [sheets.clear]
        image = "art"
        origin = [3, 2]
        cell = [8, 6]
        grid = [1, 1]
        anchor = [-2, 4]
        scaling = "keep"
        alpha_clear = [[1, 1, 4, 3], [4, 2, 3, 3]]
    "#;

    struct PartialAlpha;
    impl ImageLoader for PartialAlpha {
        fn load(&self, _: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
            Ok(vec![RgbaImage::from_fn(12, 10, |x, y| [x as u8, y as u8, 73, [0, 1, 64, 128, 255][((x + y) % 5) as usize]])])
        }
        fn sizes(&self, _: &str, _: &toml::Table) -> Result<Vec<(u32, u32)>, String> {
            Ok(vec![(12, 10)])
        }
    }

    #[test]
    fn source_alpha_masks_complement_keyed_and_partial_rgba_without_geometry_changes() {
        let desc = Description::parse(&format!("grid = {{ layout = 'orthogonal', step = [1, 1] }}\n{MASKED_RGBA_SHEETS}")).unwrap();
        let compiled = desc.compile(&PartialAlpha, 64).unwrap();
        let original = sprite_pixels(&compiled, "original/0");
        let kept = sprite_pixels(&compiled, "keep/0");
        let cleared = sprite_pixels(&compiled, "clear/0");
        let mask = desc.sheets["keep"].alpha_mask().unwrap();
        for y in 0..6 {
            for x in 0..8 {
                let at = (y * 8 + x) as usize;
                let (retained, dropped) = if mask.retains(x, y) { (kept[at], cleared[at]) } else { (cleared[at], kept[at]) };
                assert_eq!(retained, original[at]);
                assert_eq!(dropped, [original[at][0], original[at][1], original[at][2], 0]);
                assert_eq!(u16::from(kept[at][3]) + u16::from(cleared[at][3]), u16::from(original[at][3]));
                // Applying one uniform draw opacity still gives precisely
                // one source contribution, including partial source alpha.
                for opacity in [0u32, 1, 63, 128, 255] {
                    let effective = |a: u8| u32::from(a) * opacity / 255;
                    assert_eq!(effective(kept[at][3]) + effective(cleared[at][3]), effective(original[at][3]));
                }
            }
        }
        for name in ["original/0", "keep/0", "clear/0"] {
            let s = compiled.atlas.sprites[compiled.sprite(name).unwrap().0 as usize];
            assert_eq!((s.width, s.height, s.anchor_x, s.anchor_y, s.scaling), (8, 6, -2, 4, tile_render_shared::KEEP_SIZE));
            assert_eq!((s.box_x, s.box_y, s.box_w, s.box_h), (0, 0, 8, 6));
            assert_eq!((s.sampling_origin_x, s.sampling_origin_y), (3, 2));
        }
    }

    #[test]
    fn source_alpha_masks_precede_outline_and_resize() {
        let source = "grid = { layout = 'orthogonal', step = [1, 1] }\n[images.art]\nsource = 'solid:7,8,9,91:4x4'\n[sheets.masked]\nimage = 'art'\ncell = [4, 4]\ngrid = [1, 1]\nalpha_keep = [[1, 1, 2, 2]]\n";
        let resized = Description::parse(&format!("{source}resize = [2, 2]\n")).unwrap().compile(&Checker, 64).unwrap();
        assert_eq!(sprite_pixels(&resized, "masked/0"), vec![[7, 8, 9, 91], [7, 8, 9, 0], [7, 8, 9, 0], [7, 8, 9, 0]]);
        let outlined = Description::parse(&format!("{source}outline = {{ width = 1, color = [1,2,3,255] }}\n")).unwrap().compile(&Checker, 64).unwrap();
        let image = RgbaImage::from_fn(4, 4, |x, y| [7, 8, 9, if (1..3).contains(&x) && (1..3).contains(&y) { 91 } else { 0 }]);
        assert_eq!(sprite_pixels(&outlined, "masked/0"), outline(&image, 1, [1, 2, 3, 255], false).pixels);
    }

    #[test]
    fn source_alpha_masks_reject_invalid_rectangles_box_sampling_and_sprite_aliases() {
        let base = "grid = { layout = 'orthogonal', step = [1, 1] }\n[images.art]\nsource = 'a.pcx'\n[sheets.masked]\nimage = 'art'\ncell = [8, 6]\ngrid = [1, 1]\n";
        for extra in [
            "alpha_keep = [[1, 1, 0, 2]]",
            "alpha_clear = [[1, 1, 2, 0]]",
            "alpha_keep = [[7, 0, 2, 1]]",
            "alpha_clear = [[0, 5, 1, 2]]",
            "alpha_keep = [[4294967295, 0, 2, 1]]",
            "alpha_keep = []\nalpha_clear = []",
            "alpha_keep = [[1,1,2,2]]\nsample_from = 'box'",
            "alpha_keep = [[1,1,2,2]]\nsprite = 'anything/0'",
        ] {
            let desc = Description::parse(&format!("{base}{extra}\n")).unwrap();
            assert!(matches!(desc.compile(&Checker, 64), Err(DescError::Sheet { .. })), "{extra}");
            assert!(matches!(desc.compile_layout(&Checker, 64), Err(DescError::Sheet { .. })), "{extra}");
        }
    }

    #[test]
    fn indexed_alpha_masks_preserve_retained_indices_and_named_palette_remapping() {
        let source = r#"
            grid = { layout = "orthogonal", step = [1, 1] }
            [images.art]
            source = "partial"
            remap = [0, 4]
            [palettes.alternate]
            source = "alternate"
            [sheets.original]
            image = "art"
            cell = [8, 2]
            grid = [1, 1]
            [sheets.keep]
            image = "art"
            cell = [8, 2]
            grid = [1, 1]
            alpha_keep = [[0, 0, 4, 2]]
            [sheets.clear]
            image = "art"
            cell = [8, 2]
            grid = [1, 1]
            alpha_clear = [[0, 0, 4, 2]]
        "#;
        let compiled = Description::parse(source).unwrap().compile(&MaskedIndexed, 64).unwrap();
        assert!(compiled.atlas.sprites.iter().all(|s| s.palette != 0), "source masks retain one-byte indexed storage");
        let original = compiled.atlas.sprites[compiled.sprite("original/0").unwrap().0 as usize];
        for (name, keep) in [("keep/0", true), ("clear/0", false)] {
            let s = compiled.atlas.sprites[compiled.sprite(name).unwrap().0 as usize];
            assert_eq!(s.remap, original.remap);
            assert_ne!((s.atlas_x, s.atlas_y), (original.atlas_x, original.atlas_y));
            for y in 0..2 {
                for x in 0..8 {
                    let i = compiled.atlas.index_pages[s.page as usize].get(s.atlas_x + x, s.atlas_y + y);
                    if (x < 4) == keep {
                        assert_eq!(i, ((x + 2 * y) % 8) as u8, "retained indices are never rewritten");
                    } else {
                        assert!(!(0..4).contains(&i), "replacement is outside the named remap range");
                        assert_eq!(compiled.atlas.palettes[(s.palette * 256 + u32::from(i)) as usize] >> 24, 0);
                    }
                }
            }
        }
        for named in [0, compiled.palette("alternate").unwrap()] {
            let original = indexed_sprite_pixels(&compiled, "original/0", named);
            let kept = indexed_sprite_pixels(&compiled, "keep/0", named);
            let cleared = indexed_sprite_pixels(&compiled, "clear/0", named);
            for at in 0..16 {
                let (retained, dropped) = if at % 8 < 4 { (kept[at], cleared[at]) } else { (cleared[at], kept[at]) };
                assert_eq!(retained, original[at]);
                assert_eq!(dropped[3], 0);
            }
        }
    }

    #[test]
    fn indexed_alpha_masks_reuse_keyed_indices_without_mutating_the_original_palette() {
        let source = r#"
            grid = { layout = "orthogonal", step = [1, 1] }
            [images.art]
            source = "partial"
            clear = 3
            [sheets.original]
            image = "art"
            cell = [8, 2]
            grid = [1, 1]
            [sheets.keep]
            image = "art"
            cell = [8, 2]
            grid = [1, 1]
            alpha_keep = [[0, 0, 4, 2]]
        "#;
        let compiled = Description::parse(source).unwrap().compile(&MaskedIndexed, 64).unwrap();
        let sprite = |name: &str| compiled.atlas.sprites[compiled.sprite(name).unwrap().0 as usize];
        let original = sprite("original/0");
        let keep = sprite("keep/0");
        assert_eq!(original.palette, keep.palette, "existing transparent entry does not need a new palette row");
        for y in 0..2 {
            for x in 0..8 {
                assert_eq!(compiled.atlas.index_pages[keep.page as usize].get(keep.atlas_x + x, keep.atlas_y + y), if x < 4 { ((x + 2 * y) % 8) as u8 } else { 3 });
            }
        }
        assert_eq!(indexed_sprite_pixels(&compiled, "original/0", 0)[7], [7, 248, 17, 255]);
        assert_eq!(indexed_sprite_pixels(&compiled, "original/0", 0)[3][3], 0);
    }

    #[test]
    fn indexed_alpha_masks_fall_back_to_rgba_when_all_indices_remain_used() {
        let source = "grid = { layout = 'orthogonal', step = [1, 1] }\n[images.art]\nsource = 'full'\n[sheets.keep]\nimage = 'art'\ncell = [257, 1]\ngrid = [1, 1]\nalpha_keep = [[0, 0, 256, 1]]\n";
        let compiled = Description::parse(source).unwrap().compile(&MaskedIndexed, 512).unwrap();
        assert_eq!(compiled.atlas.index_pages.len(), 0);
        let pixels = sprite_pixels(&compiled, "keep/0");
        for i in 0..256 {
            assert_eq!(pixels[i], [i as u8, 255 - i as u8, 17, if i == 3 { 99 } else { 255 }]);
        }
        assert_eq!(pixels[256], [0, 255, 17, 0]);
        let remapped = source.replace("source = 'full'", "source = 'full'\nremap = [0, 256]");
        // (No safe transparent index: the sheet's art is left out, clear,
        // its tables as without pixels.)
        let left_out = Description::parse(&remapped).unwrap().compile(&MaskedIndexed, 512).unwrap();
        assert!(!left_out.sprite_available(left_out.sprite("keep/0").unwrap()));
    }

    #[test]
    fn indexed_alpha_masks_with_different_palette_options_keep_distinct_replacement_indices() {
        let source = r#"
            grid = { layout = "orthogonal", step = [1, 1] }
            [images.first]
            source = "partial"
            clear = 3
            [images.second]
            source = "partial"
            clear = 5
            [sheets.first]
            image = "first"
            cell = [8, 2]
            grid = [1, 1]
            alpha_keep = [[0, 0, 4, 2]]
            [sheets.second]
            image = "second"
            cell = [8, 2]
            grid = [1, 1]
            alpha_keep = [[0, 0, 4, 2]]
        "#;
        let desc = Description::parse(source).unwrap();
        let mut cache = SheetCache::new();
        for compiled in [desc.compile_cached(&MaskedIndexed, 64, &mut cache).unwrap(), desc.compile_cached(&MaskedIndexed, 64, &mut cache).unwrap()] {
            let sprite = |name: &str| compiled.atlas.sprites[compiled.sprite(name).unwrap().0 as usize];
            let first = sprite("first/0");
            let second = sprite("second/0");
            assert_ne!((first.atlas_x, first.atlas_y), (second.atlas_x, second.atlas_y));
            for (s, transparent) in [(first, 3), (second, 5)] {
                assert_eq!(compiled.atlas.index_pages[s.page as usize].get(s.atlas_x + 7, s.atlas_y), transparent);
            }
            let first_pixels = indexed_sprite_pixels(&compiled, "first/0", 0);
            let second_pixels = indexed_sprite_pixels(&compiled, "second/0", 0);
            assert_eq!((first_pixels[3][3], second_pixels[3][3]), (0, 99));
            assert_eq!((first_pixels[7][3], second_pixels[7][3]), (0, 0));
        }
    }

    #[test]
    fn identity_alpha_masks_keep_full_indexed_palettes_and_dynamic_remapping() {
        let source = "grid = { layout = 'orthogonal', step = [1, 1] }\n[images.art]\nsource = 'full'\nremap = [0, 256]\n[sheets.keep]\nimage = 'art'\ncell = [257, 1]\ngrid = [1, 1]\nalpha_keep = [[0, 0, 257, 1]]\n";
        let compiled = Description::parse(source).unwrap().compile(&MaskedIndexed, 512).unwrap();
        let s = compiled.atlas.sprites[compiled.sprite("keep/0").unwrap().0 as usize];
        assert_ne!(s.palette, 0);
        assert_eq!(s.remap, tile_render_shared::remap_range(0, 256));
        for x in 0..257 { assert_eq!(compiled.atlas.index_pages[s.page as usize].get(s.atlas_x + x, s.atlas_y), x as u8); }
    }

    #[test]
    fn source_alpha_masks_keep_source_origins_across_cache_layout_and_growth() {
        let source = format!("grid = {{ layout = 'orthogonal', step = [1, 1] }}\n{MASKED_RGBA_SHEETS}");
        let desc = Description::parse(&source).unwrap();
        let reference = desc.compile(&PartialAlpha, 64).unwrap();
        let mut cache = SheetCache::new();
        for compiled in [desc.compile_cached(&PartialAlpha, 64, &mut cache).unwrap(), desc.compile_cached(&PartialAlpha, 64, &mut cache).unwrap(), desc.compile_layout(&PartialAlpha, 64).unwrap()] {
            assert_eq!(compiled.sprite_names, reference.sprite_names);
            for name in ["original/0", "keep/0", "clear/0"] {
                let s = compiled.atlas.sprites[compiled.sprite(name).unwrap().0 as usize];
                let expected = reference.atlas.sprites[reference.sprite(name).unwrap().0 as usize];
                assert_eq!((s.width, s.height, s.anchor_x, s.anchor_y, s.sampling, s.sampling_origin_x, s.sampling_origin_y), (expected.width, expected.height, expected.anchor_x, expected.anchor_y, expected.sampling, expected.sampling_origin_x, expected.sampling_origin_y));
                if !compiled.atlas.pages.is_empty() { assert_eq!(sprite_pixels(&compiled, name), sprite_pixels(&reference, name)); }
            }
        }
        let base = Description::parse("grid = { layout = 'orthogonal', step = [1, 1] }").unwrap();
        for pixels in [true, false] {
            let (mut compiled, mut growing) = base.compile_growing(&PartialAlpha, 64, pixels).unwrap();
            let growth = growing.grow(&compiled, MASKED_RGBA_SHEETS, &PartialAlpha).unwrap();
            compiled.apply(&growth);
            for name in ["original/0", "keep/0", "clear/0"] {
                let s = compiled.atlas.sprites[compiled.sprite(name).unwrap().0 as usize];
                assert_eq!((s.sampling_origin_x, s.sampling_origin_y), (3, 2));
                if pixels { assert_eq!(sprite_pixels(&compiled, name), sprite_pixels(&reference, name)); }
            }
        }
    }

    #[test]
    fn indexed_alpha_mask_cache_and_growth_do_not_share_different_pixels() {
        let base = "grid = { layout = 'orthogonal', step = [1, 1] }\n";
        let original = "[images.art]\nsource = 'partial'\n[sheets.original]\nimage = 'art'\ncell = [8, 2]\ngrid = [1, 1]\n";
        let masked = "[sheets.keep]\nimage = 'art'\ncell = [8, 2]\ngrid = [1, 1]\nalpha_keep = [[0, 0, 4, 2]]\n[sheets.clear]\nimage = 'art'\ncell = [8, 2]\ngrid = [1, 1]\nalpha_clear = [[0, 0, 4, 2]]\n";
        let source = format!("{base}{original}{masked}");
        let desc = Description::parse(&source).unwrap();
        let plain = desc.compile(&MaskedIndexed, 64).unwrap();
        let mut cache = SheetCache::new();
        Description::parse(&format!("{base}{original}")).unwrap().compile_cached(&MaskedIndexed, 64, &mut cache).unwrap();
        for compiled in [desc.compile_cached(&MaskedIndexed, 64, &mut cache).unwrap(), desc.compile_cached(&MaskedIndexed, 64, &mut cache).unwrap()] {
            for name in ["original/0", "keep/0", "clear/0"] { assert_eq!(indexed_sprite_pixels(&compiled, name, 0), indexed_sprite_pixels(&plain, name, 0)); }
        }
        let changed = Description::parse(&source.replace("alpha_keep = [[0, 0, 4, 2]]", "alpha_keep = [[2, 0, 4, 2]]")).unwrap().compile_cached(&MaskedIndexed, 64, &mut cache).unwrap();
        assert_eq!(indexed_sprite_pixels(&changed, "keep/0", 0)[0][3], 0, "mask changes invalidate cached texels");
        assert_eq!(indexed_sprite_pixels(&changed, "keep/0", 0)[4][3], 255);
        let (mut grown, mut growing) = Description::parse(&format!("{base}{original}")).unwrap().compile_growing(&MaskedIndexed, 64, true).unwrap();
        let addition = format!("[images.art]\nsource = 'partial'\n{masked}");
        let growth = growing.grow(&grown, &addition, &MaskedIndexed).unwrap();
        assert_eq!(growth.atlas.blits.len(), 2, "keep and clear cannot reuse unmasked or each other's texels");
        grown.apply(&growth);
        for name in ["original/0", "keep/0", "clear/0"] { assert_eq!(indexed_sprite_pixels(&grown, name, 0), indexed_sprite_pixels(&plain, name, 0)); }
        let alias = "[images.art]\nsource = 'partial'\n[sheets.keep_again]\nimage = 'art'\ncell = [8, 2]\ngrid = [1, 1]\nalpha_keep = [[0, 0, 4, 2]]\n";
        let growth = growing.grow(&grown, alias, &MaskedIndexed).unwrap();
        assert!(growth.atlas.blits.is_empty(), "identical masked indices can share previous pixels");
        grown.apply(&growth);
        assert_eq!(indexed_sprite_pixels(&grown, "keep_again/0", 0), indexed_sprite_pixels(&grown, "keep/0", 0));
    }

    #[test]
    fn compiles_sheets_sets_and_layers() {
        let d = Description::parse(
            r#"
            grid = { layout = "staggered", step = [64, 32] }
            [images.a]
            source = "a.pcx"
            transparent = [255]
            [sheets.s]
            image = "a"
            cell = [10, 10]
            grid = [4, 2]
            anchor = [0, -4]
            [sets.anim]
            frames = ["s/1", "s/2", "s/3"]
            [[layers]]
            name = "base"
            sets = ["s/*"]
            [[layers]]
            name = "top"
            sets = ["anim"]
            ticks_per_frame = 5
            [[layers]]
            name = "viewer_clock"
            sets = ["anim"]
            per_cell_phase = true
            viewer_ms_per_frame = 83
            "#,
        )
        .unwrap();
        let c = d.compile(&Checker, 256).unwrap();
        assert_eq!(c.atlas.sprites.len(), 8);
        assert_eq!(c.value("base", "s/0"), Some(1));
        assert_eq!(c.value("base", "s/7"), Some(8));
        assert_eq!(c.value("top", "anim"), Some(1));
        assert_eq!(c.layers[1].ticks_per_frame, 5);
        assert_eq!(c.layers[2].ticks_per_frame, tile_render_shared::HOST_CLOCK | 83, "the renderer's own clock, in ms");
        // Sprite s/5 is column 1, row 1 of the image.
        let s5 = c.atlas.sprites[5];
        let page = &c.atlas.pages[s5.page as usize];
        assert_eq!(page.get(s5.atlas_x, s5.atlas_y), [10, 10, 5, 255]);
        assert_eq!((s5.anchor_x, s5.anchor_y), (0, -4));
        let mut w = c.world(3, 3, true, false);
        w.set(tile_render::LayerId(0), 1, 1, c.value("base", "s/3").unwrap());
    }

    /// A description with most kinds of sheet: grids fitted and given,
    /// groups, `only`, outlines, shrunk from the box, generated images.
    const MIXED: &str = r#"
        grid = { layout = "orthogonal", step = [8, 4] }
        [images.a]
        source = "a"
        [images.b]
        source = "b"
        [images.bar]
        source = "solid:1,2,3,255:5x2"
        [sheets.s]
        image = "a"
        cell = [10, 10]
        grid = [4, 2]
        anchor = [0, -4]
        only = [0, 2, 5]
        [sheets.ring]
        image = "b"
        cell = [8, 8]
        group = "Ring"
        first_index = 3
        outline = { width = 2, color = [9, 9, 9, 255] }
        [sheets.small]
        image = "b"
        cell = [8, 6]
        grid = [2, 1]
        scaled_origin = [0, 8]
        sample_from = "box"
        anchor = [-3, 1]
        [sheets.bar]
        image = "bar"
        cell = [5, 2]
        [sets.anim]
        frames = ["s/0", "Ring/3", "small/1"]
        [[layers]]
        name = "l"
        sets = ["s/*", "anim", "bar/0"]
        "#;

    /// Counts its loads.
    struct Counting(std::cell::Cell<usize>);
    impl ImageLoader for Counting {
        fn load(&self, source: &str, options: &toml::Table) -> Result<Vec<RgbaImage>, String> {
            self.0.set(self.0.get() + 1);
            Checker.load(source, options)
        }
        fn sizes(&self, _: &str, _: &toml::Table) -> Result<Vec<(u32, u32)>, String> {
            Ok(vec![(40, 20)])
        }
    }

    fn tables(c: &Compiled) -> (SpriteNames, Vec<(u32, u32, i32, i32)>, Vec<Option<u32>>) {
        let sprites = c.atlas.sprites.iter().map(|s| (s.width, s.height, s.anchor_x, s.anchor_y)).collect();
        let values = ["s/0", "s/5", "anim", "bar/0", "Ring/3"].iter().map(|n| c.value("l", n)).collect();
        (c.sprite_names.clone(), sprites, values)
    }

    #[test]
    fn pages_are_as_large_as_the_largest_sprite_needs() {
        // 2048² unless a sprite is larger; then in steps of 256 up to the
        // device's limit, never beyond it.
        assert_eq!(page_size(128, 16384), 2048);
        assert_eq!(page_size(3840, 16384), 3840);
        assert_eq!(page_size(3841, 16384), 4096);
        assert_eq!(page_size(3840, 4000), 3840);
        assert_eq!(page_size(5000, 4096), 4096);
        assert_eq!(page_size(10, 256), 256);
    }

    #[test]
    fn the_layout_alone_is_the_compiled_layout_without_loading_pixels() {
        let d = Description::parse(MIXED).unwrap();
        let full = d.compile(&Checker, 256).unwrap();
        let counting = Counting(std::cell::Cell::new(0));
        let layout = d.compile_layout(&counting, 256).unwrap();
        assert_eq!(tables(&layout), tables(&full));
        assert_eq!(layout.set("anim").map(|s| s.0), full.set("anim").map(|s| s.0));
        assert!(layout.atlas.pages.is_empty());
        assert_eq!(counting.0.get(), 0, "sizes only");
        // Sprites too big for any page are left out (a clear pixel), the same
        // with or without the pixels: they do not cost the others.
        let (small, small_full) = (d.compile_layout(&Checker, 8).unwrap(), d.compile(&Checker, 8).unwrap());
        assert_eq!(tables(&small), tables(&small_full));
        assert!(small.atlas.sprites.iter().any(|s| (s.width, s.height) == (1, 1)));
        assert!(small_full.atlas.sprites.iter().all(|s| s.width <= 8 && s.height <= 8));
    }

    const UNAVAILABLE_ART: &str = r#"
        [images.clear]
        source = "solid:0,0,0,0:1x1"
        [sheets.clear]
        image = "clear"
        cell = [1, 1]
        grid = [1, 1]
        [images.large]
        source = "solid:255,10,20,255:8x2"
        [sheets.large]
        image = "large"
        cell = [8, 2]
        grid = [1, 1]
        [sheets.part]
        sprite = "large/0"
        cell = [1, 1]
        grid = [1, 1]
        [sets.mixed]
        frames = ["clear/0", "large/0"]
        "#;

    #[test]
    fn oversized_art_is_unavailable_without_confusing_legitimate_transparency() {
        let description = Description::parse(&format!("grid = {{ layout = \"orthogonal\", step = [1, 1] }}\n{UNAVAILABLE_ART}")).unwrap();
        let mut cache = SheetCache::default();
        let small = description.compile_cached(&Checker, 4, &mut cache).unwrap();
        let layout = description.compile_layout(&Checker, 4).unwrap();
        let tables = small.without_pixels();
        for compiled in [&small, &layout, &tables] {
            assert!(compiled.set_available("clear/0"), "legitimate transparent art is complete");
            assert!(compiled.sprite("large/0").is_some() && compiled.set("large/0").is_some(), "omission preserves numeric lookup");
            assert_eq!(compiled.atlas.sprites[compiled.sprite("large/0").unwrap().0 as usize].width, 1);
            assert!(!compiled.sprite_available(compiled.sprite("large/0").unwrap()));
            assert!(!compiled.set_available("large/0"), "an opaque source replaced with a clear pixel is missing art");
            assert!(!compiled.set_available("part/0"), "aliases of missing art remain unavailable");
            assert!(!compiled.set_available("mixed"), "every animation frame needs its source art");
        }
        let recovered = description.compile_cached(&Checker, 16, &mut cache).unwrap();
        assert_eq!(small.sprite_names, recovered.sprite_names);
        assert_eq!(small.sprite("large/0"), recovered.sprite("large/0"));
        assert_eq!(small.set("mixed"), recovered.set("mixed"));
        assert!(recovered.set_available("large/0") && recovered.set_available("part/0") && recovered.set_available("mixed"), "cache retains source art rather than the unavailable placeholder");
        assert_eq!(sprite_pixels(&recovered, "large/0"), vec![[255, 10, 20, 255]; 16]);
    }

    #[test]
    fn unavailable_growth_metadata_survives_apply_cloning_and_later_aliases() {
        let base = Description::parse("grid = { layout = \"orthogonal\", step = [1, 1] }").unwrap();
        let (mut full, mut growing) = base.compile_growing(&Checker, 4, true).unwrap();
        let (mut layout, mut layout_growing) = base.compile_growing(&Checker, 4, false).unwrap();
        let mut tables = full.without_pixels();
        let growth = growing.grow(&full, UNAVAILABLE_ART, &Checker).unwrap();
        let copy = growth.clone();
        let layout_growth = layout_growing.grow(&layout, UNAVAILABLE_ART, &Checker).unwrap();
        full.apply(&growth);
        tables.apply(&copy);
        layout.apply(&layout_growth);
        assert_eq!(full.sprite_names, layout.sprite_names);
        assert_eq!(full.sprite_names, tables.sprite_names);
        let alias = "[sheets.late]\nsprite = \"large/0\"\ncell = [1, 1]\ngrid = [1, 1]\n";
        let next = growing.grow(&full, alias, &Checker).unwrap();
        let layout_next = layout_growing.grow(&layout, alias, &Checker).unwrap();
        full.apply(&next);
        tables.apply(&next);
        layout.apply(&layout_next);
        for compiled in [&full, &tables, &layout, &full.without_pixels()] {
            assert!(compiled.set_available("clear/0"));
            for name in ["large/0", "part/0", "mixed", "late/0"] { assert!(!compiled.set_available(name), "{name}"); }
            assert_eq!(compiled.sprite("late/0"), full.sprite("late/0"));
        }
    }

    #[test]
    fn cached_compiles_load_only_new_sheets_and_agree_with_plain_ones() {
        let d = Description::parse(MIXED).unwrap();
        let counting = Counting(std::cell::Cell::new(0));
        let mut cache = SheetCache::default();
        d.compile_cached(&counting, 256, &mut cache).unwrap();
        let first = counting.0.get();
        assert!(first > 0);
        // Grown by a sheet of a new image: only that one is loaded.
        let grown = format!("{MIXED}\n[images.c]\nsource = \"ccc\"\n[sheets.t]\nimage = \"c\"\ncell = [4, 4]\ngrid = [2, 1]\n");
        let d2 = Description::parse(&grown).unwrap();
        let cached = d2.compile_cached(&counting, 256, &mut cache).unwrap();
        assert_eq!(counting.0.get(), first + 1);
        let plain = d2.compile(&Checker, 256).unwrap();
        assert_eq!(tables(&cached), tables(&plain));
        let pixels = |c: &Compiled| -> Vec<Vec<[u8; 4]>> {
            c.atlas.sprites.iter().map(|s| (0..s.height).flat_map(|y| (0..s.width).map(move |x| (x, y))).map(|(x, y)| c.atlas.pages[s.page as usize].get(s.atlas_x + x, s.atlas_y + y)).collect()).collect()
        };
        assert_eq!(pixels(&cached), pixels(&plain));
        // A changed sheet is made again; the cache keeps only what was used.
        let changed = grown.replace("anchor = [0, -4]", "anchor = [1, -4]");
        let n = cache.len();
        let c = Description::parse(&changed).unwrap().compile_cached(&counting, 256, &mut cache).unwrap();
        assert_eq!(counting.0.get(), first + 2);
        assert_eq!(c.atlas.sprites[c.sprite_names.iter().position(|s| s == "s/0").unwrap()].anchor_x, 1);
        assert_eq!(cache.len(), n);
        Description::parse(MIXED).unwrap().compile_cached(&counting, 256, &mut cache).unwrap();
        assert_eq!(cache.len(), n - 1);
        // Renamed (as art added earlier in the order renames what follows):
        // the same art, nothing loaded.
        let loads = counting.0.get();
        let renamed = MIXED.replace("[images.b]", "[images.b2]").replace("image = \"b\"", "image = \"b2\"").replace("[sheets.s]", "[sheets.s0]").replace("s/", "s0/");
        let c = Description::parse(&renamed).unwrap().compile_cached(&counting, 256, &mut cache).unwrap();
        assert_eq!(counting.0.get(), loads);
        assert!(c.sprite_names.contains(&"s0/5".to_owned()));
    }

    const BASE: &str = r#"
        grid = { layout = "orthogonal", step = [10, 10] }
        [images.a]
        source = "a"
        [sheets.s]
        image = "a"
        cell = [10, 10]
        grid = [4, 1]
        [sets.anim]
        frames = ["s/0", "s/1"]
        [[layers]]
        name = "l"
        sets = ["s/*", "anim", "U@*"]
        [[layers]]
        name = "m"
        sets = ["Anim@*"]
        "#;

    /// Two additions: units of art (sheets of a new image, an animation of
    /// them), then more, some of it again, and parts of a sprite of the
    /// first.
    const ADD1: &str = r#"
        [images.u]
        source = "uuu"
        [sheets.u]
        image = "u"
        cell = [8, 5]
        grid = [5, 2]
        group = "U@one"
        [sets."Anim@one"]
        frames = ["U@one/0", "U@one/3", "s/2"]
        "#;
    const ADD2: &str = r#"
        [images.u]
        source = "vvvvv"
        [sheets.u]
        image = "u"
        cell = [20, 20]
        grid = [2, 1]
        group = "U@two"
        [images.again]
        source = "uuu"
        [sheets.again]
        image = "again"
        cell = [8, 5]
        grid = [5, 2]
        group = "U@one"
        [sheets.parts]
        sprite = "U@two/1"
        origin = [5, 4]
        cell = [3, 2]
        grid = [2, 1]
        group = "Part"
        [sets."Anim@two"]
        frames = ["U@two/0", "U@one/9"]
        "#;
    /// The same art as one description.
    const WHOLE: &str = r#"
        [images.u1]
        source = "uuu"
        [sheets.u1]
        image = "u1"
        cell = [8, 5]
        grid = [5, 2]
        group = "U@one"
        [sets."Anim@one"]
        frames = ["U@one/0", "U@one/3", "s/2"]
        [images.u2]
        source = "vvvvv"
        [sheets.u2]
        image = "u2"
        cell = [20, 20]
        grid = [2, 1]
        group = "U@two"
        [sets."Anim@two"]
        frames = ["U@two/0", "U@one/9"]
        "#;

    /// Each sprite's pixels by name.
    fn sprite_pixels(c: &Compiled, name: &str) -> Vec<[u8; 4]> {
        let s = c.atlas.sprites[c.sprite(name).unwrap().0 as usize];
        let page = &c.atlas.pages[s.page as usize];
        (0..s.height).flat_map(|y| (0..s.width).map(move |x| page.get(s.atlas_x + x, s.atlas_y + y))).collect()
    }

    fn frame_names(c: &Compiled, set: &str) -> Vec<String> {
        let (id, _) = c.set(set).unwrap();
        (0..).map_while(|i| c.sets.frame(id, i)).map(|s| c.sprite_names[s.0 as usize].clone()).collect()
    }

    #[test]
    fn growing_art_has_pages_for_the_largest_sprite_it_may_grow_by() {
        // The art may grow by a picture of a 3000-pixel screen: pages for it
        // from the start, as far as the device takes them.
        let base = Description::parse(&format!("largest = 3000\n{BASE}")).unwrap();
        assert_eq!(base.largest_sprite(), 3000);
        let (grown, _) = base.compile_growing(&Checker, 16384, true).unwrap();
        assert_eq!(grown.atlas.page_size, 3072);
        let (tables, _) = base.compile_growing(&Checker, 16384, false).unwrap();
        assert_eq!(tables.atlas.page_size, 3072);
        let (small, _) = base.compile_growing(&Checker, 2048, true).unwrap();
        assert_eq!(small.atlas.page_size, 2048);
        let (plain, _) = Description::parse(BASE).unwrap().compile_growing(&Checker, 16384, true).unwrap();
        assert_eq!(plain.atlas.page_size, DEFAULT_PAGE);
    }

    #[test]
    fn grown_art_keeps_what_was_there_and_draws_what_a_whole_compile_does() {
        let base = Description::parse(BASE).unwrap();
        let (mut grown, mut growing) = base.compile_growing(&Checker, 64, true).unwrap();
        let (mut tables, mut tables_growing) = base.compile_growing(&Counting(std::cell::Cell::new(0)), 64, false).unwrap();
        let before = (grown.sprite_names.clone(), grown.value("l", "s/3"), grown.value("l", "anim"), grown.set("anim").unwrap().0);
        for add in [ADD1, ADD2] {
            let g = growing.grow(&grown, add, &Checker).unwrap();
            grown.apply(&g);
            let t = tables_growing.grow(&tables, add, &Counting(std::cell::Cell::new(0))).unwrap();
            assert!(t.atlas.blits.is_empty());
            tables.apply(&t);
        }
        // What was there is as it was.
        assert!(grown.sprite_names.starts_with(&before.0));
        assert_eq!((grown.value("l", "s/3"), grown.value("l", "anim"), grown.set("anim").unwrap().0), (before.1, before.2, before.3));
        // The new sets at the end of the layers' tables.
        assert_eq!(grown.value("l", "U@one/0"), Some(6));
        assert_eq!(grown.value("m", "Anim@one"), Some(1));
        assert_eq!(grown.value("m", "Anim@two"), Some(2));
        // Art there already is kept, a sheet made again adds nothing.
        assert_eq!(grown.sprite_names.iter().filter(|n| n.starts_with("U@one/")).count(), 10);
        // The same pixels as one compile of everything.
        let whole = Description::parse(&format!("{BASE}{WHOLE}")).unwrap().compile(&Checker, 64).unwrap();
        for name in whole.sprite_names.iter() {
            assert_eq!(sprite_pixels(&grown, name), sprite_pixels(&whole, name), "{name}");
        }
        for set in ["anim", "Anim@one", "Anim@two"] {
            assert_eq!(frame_names(&grown, set), frame_names(&whole, set));
        }
        // Parts of a sprite: its pixels, none of their own.
        let part = sprite_pixels(&grown, "Part/1");
        let two = sprite_pixels(&grown, "U@two/1");
        assert_eq!(part, [two[4 * 20 + 8], two[4 * 20 + 9], two[4 * 20 + 10], two[5 * 20 + 8], two[5 * 20 + 9], two[5 * 20 + 10]]);
        // The tables alone agree.
        assert_eq!(tables.sprite_names, grown.sprite_names);
        let sizes = |c: &Compiled| c.atlas.sprites.iter().map(|s| (s.width, s.height, s.anchor_x, s.anchor_y)).collect::<Vec<_>>();
        assert_eq!(sizes(&tables), sizes(&grown));
        assert_eq!(tables.value("m", "Anim@two"), grown.value("m", "Anim@two"));
        // A set given again with other frames is replaced: its layer value
        // draws the new one.
        let value = grown.value("m", "Anim@one");
        let g = growing.grow(&grown, "[sets.\"Anim@one\"]\nframes = [\"s/0\", \"U@one/1\"]\n", &Checker).unwrap();
        grown.apply(&g);
        assert_eq!(frame_names(&grown, "Anim@one"), ["s/0", "U@one/1"]);
        assert_eq!(grown.value("m", "Anim@one"), value);
        let layer = grown.layers.iter().find(|l| l.name == "m").unwrap();
        assert_eq!(layer.lut[value.unwrap() as usize], grown.set("Anim@one").unwrap().0);
        // The same frames again: nothing.
        assert!(growing.grow(&grown, "[sets.\"Anim@one\"]\nframes = [\"s/0\", \"U@one/1\"]\n", &Checker).unwrap().is_empty());
        // A failed addition adds nothing; the next one numbers on.
        let n = grown.atlas.sprites.len();
        let bad = "[images.x]\nsource = \"x\"\n[sheets.x]\nimage = \"x\"\ncell = [2, 2]\ngroup = \"X\"\n[sets.\"Anim@bad\"]\nframes = [\"nothing\"]\n";
        assert!(growing.grow(&grown, bad, &Checker).is_err());
        let g = growing.grow(&grown, &bad.replace("nothing", "X/0"), &Checker).unwrap();
        assert_eq!(g.atlas.first as usize, n);
        grown.apply(&g);
        assert_eq!(grown.value("m", "Anim@bad"), Some(3));
    }


    #[test]
    fn grown_indexed_art_shares_pixels_and_keeps_the_palette_rows() {
        let base = r#"
            grid = { layout = "orthogonal", step = [8, 4] }
            [palettes.player]
            source = "pal{v}"
            variants = [1, 22]
            [images.body]
            source = "a.flc"
            remap = [2, 6]
            [sheets.body]
            image = "body"
            all_frames = true
            cell = [8, 4]
            [[layers]]
            name = "units"
            sets = ["body/*", "Shadow@*"]
            palettes = true
        "#;
        let add = r#"
            [images.shadow]
            source = "a.flc"
            shadow = true
            [sheets.shadow]
            image = "shadow"
            all_frames = true
            cell = [8, 4]
            group = "Shadow@a"
        "#;
        let (mut grown, mut growing) = Description::parse(base).unwrap().compile_growing(&Indexed, 64, true).unwrap();
        let before = (grown.palette("player@22"), grown.atlas.named_palettes, grown.value_in("units", "body/1", 2));
        let g = growing.grow(&grown, add, &Indexed).unwrap();
        // The shadow's indices are the body's: no pixels, a palette row of its own.
        assert!(g.atlas.blits.is_empty());
        assert_eq!(g.atlas.palettes.len(), tile_render_shared::PALETTE_SIZE as usize);
        grown.apply(&g);
        assert_eq!((grown.palette("player@22"), grown.atlas.named_palettes, grown.value_in("units", "body/1", 2)), before);
        let whole = Description::parse(&format!("{base}{add}")).unwrap().compile(&Indexed, 64).unwrap();
        for (name, index) in [("body/2", 3), ("body/2", 22), ("Shadow@a/2", 22), ("Shadow@a/0", 9)] {
            let color = |c: &Compiled| {
                let s = c.atlas.sprites[c.sprite(name).unwrap().0 as usize];
                let page = &c.atlas.index_pages[s.page as usize];
                let i = page.get(s.atlas_x + index % 8, s.atlas_y) as u32;
                tile_render_shared::indexed_color(i, s.palette, s.remap, c.palette("player@22").unwrap(), c.atlas.named_palettes, &c.atlas.palettes)
            };
            assert_eq!(color(&grown), color(&whole), "{name} at {index}");
        }
        assert!(grown.value("units", "Shadow@a/1").is_some());
        // A named palette added later, based on one there: its row counts
        // on past the own rows, values pick it.
        let army = "[palettes.army]\nbase = \"player@1\"\ncopy = [[\"player@22\", 2, 5, 2]]\n";
        let g = growing.grow(&grown, army, &Indexed).unwrap();
        grown.apply(&g);
        let whole = Description::parse(&format!("{base}{add}{army}")).unwrap().compile(&Indexed, 64).unwrap();
        let body = |c: &Compiled| c.atlas.sprites[c.sprite("body/0").unwrap().0 as usize];
        for index in [3, 5, 6, 7] {
            let color = |c: &Compiled| tile_render_shared::indexed_color(index, body(c).palette, body(c).remap, c.palette("army").unwrap(), c.atlas.named_palettes, &c.atlas.palettes);
            assert_eq!(color(&grown), color(&whole), "index {index}");
        }
        let row = grown.palette("army").unwrap();
        assert_eq!(grown.value_in("units", "body/1", row).map(|v| v >> 16), Some(row));
    }

    #[test]
    fn expands_variants() {
        let d = Description::parse(
            r#"
            grid = { layout = "orthogonal", step = [10, 10] }
            [images.b]
            source = "b{v:02}.pcx"
            palette = "p{v}.pcx"
            variants = [3, 12]
            [sheets.b]
            image = "b@{v}"
            cell = [10, 10]
            grid = [2, 1]
            group = "B@{v}"
            variants = [3, 12]
            [[layers]]
            name = "l"
            sets = ["B@*"]
            "#,
        )
        .unwrap();
        assert_eq!(d.images["b@3"].source, "b03.pcx");
        assert_eq!(d.images["b@12"].options["palette"].as_str(), Some("p12.pcx"));
        assert!(!d.images["b@3"].options.contains_key("variants"));
        let c = d.compile(&Checker, 256).unwrap();
        assert_eq!(c.atlas.sprites.len(), 4);
        assert!(c.value("l", "B@12/1").is_some());
        // Sources differ in length only by the padded value: "b03.pcx" vs "b12.pcx".
        let s = c.atlas.sprites[c.sprite_names.iter().position(|n| n == "B@3/0").unwrap()];
        assert_eq!(c.atlas.pages[s.page as usize].get(s.atlas_x, s.atlas_y)[2], 7);
    }

    #[test]
    fn fixed_resize_keeps_native_phase_instead_of_centered_nearest() {
        let image = RgbaImage::from_fn(4, 1, |x, _| [x as u8, 0, 0, 255]);
        let fixed = resize_fixed(&image, (3, 1), [87381, 65536], [0; 2]);
        assert_eq!((0..3).map(|x| fixed.get(x, 0)[0]).collect::<Vec<_>>(), [0, 1, 2]);
        let nearest = resize_nearest(&image, (3, 1));
        assert_eq!((0..3).map(|x| nearest.get(x, 0)[0]).collect::<Vec<_>>(), [0, 2, 3]);
    }

    #[test]
    fn fixed_resize_matches_external_bitmap_copy_axis_samples() {
        // Captured from a 32-bit bitmap-copy oracle, 33x33 -> 24x24.
        // Both axes must be checked; their initial phases differ.
        let xs = [0,2,3,5,6,7,9,10,11,13,14,16,17,18,20,21,22,24,25,27,28,29,31,32];
        let ys = [0,1,3,4,6,7,8,10,11,12,14,15,17,18,19,21,22,23,25,26,28,29,30,32];
        let image = RgbaImage::from_fn(33, 33, |x, y| [x as u8, y as u8, 17, 255]);
        let resized = resize_fixed(&image, (24, 24), [90112; 2], [65535, 32768]);
        for y in 0..24 { for x in 0..24 { assert_eq!(resized.get(x, y), [xs[x as usize], ys[y as usize], 17, 255]); } }
    }

    #[test]
    fn fixed_resize_rejects_missing_output_size_and_out_of_cell_reads() {
        for (options, expected) in [
            ("resize_step = [65536,65536]", "resize_step requires resize"),
            ("resize = [4,4]\nresize_step = [262144,262144]", "resize_step samples outside"),
            ("resize = [4,4]\nresize_step = [0,65536]", "resize_step samples outside"),
            ("resize_offset = [65535,32768]", "resize_offset requires resize_step"),
            ("resize = [4,4]\nresize_step = [65536,65536]\nresize_offset = [65536,0]", "resize_step samples outside"),
        ] {
            let text=format!("grid = {{ layout = \"orthogonal\", step = [1,1] }}\n[images.a]\nsource = \"a\"\n[sheets.icon]\nimage = \"a\"\ncell = [4,4]\ngrid = [1,1]\n{options}\n[[layers]]\nname = \"l\"\nsets = [\"icon/0\"]");
            let error=Description::parse(&text).unwrap().compile(&Checker,256).err().expect("invalid sampler accepted").to_string();
            assert!(error.contains(expected),"{error}");
        }
    }

    #[test]
    fn a_sheet_may_resize_its_cells_nearest_pixel() {
        let text = "grid = { layout = \"orthogonal\", step = [1, 1] }\n\
            [images.a]\nsource = \"a\"\n\
            [sheets.icon]\nimage = \"a\"\norigin = [8, 2]\ncell = [8, 4]\ngrid = [1, 1]\nresize = [4, 3]\n\
            [[layers]]\nname = \"l\"\nsets = [\"icon/0\"]\n";
        let c = Description::parse(text).unwrap().compile(&Checker, 256).unwrap();
        let s = c.atlas.sprites[c.sprite_names.iter().position(|n| n == "icon/0").unwrap()];
        assert_eq!((s.width, s.height), (4, 3));
        // (Checker's pixels hold their x and y.) Each the source pixel under
        // its middle: columns 9, 11, 13, 15, rows 2, 4, 5 of the image.
        let page = &c.atlas.pages[s.page as usize];
        let got: Vec<(u8, u8)> = (0..3).flat_map(|y| (0..4).map(move |x| (x, y))).map(|(x, y)| page.get(s.atlas_x + x, s.atlas_y + y)).map(|p| (p[0], p[1])).collect();
        let want: Vec<(u8, u8)> = [2, 4, 5].iter().flat_map(|&y| [9, 11, 13, 15].map(|x| (x, y))).collect();
        assert_eq!(got, want);
        // Of indexed art, in colours.
        let indexed = text.replace("source = \"a\"", "source = \"a.flc\"").replace("origin = [8, 2]", "origin = [0, 0]");
        let c = Description::parse(&indexed).unwrap().compile(&Indexed, 256).unwrap();
        assert_eq!(c.atlas.sprites[c.sprite("icon/0").unwrap().0 as usize].palette, 0);
    }

    #[test]
    fn rejects_unknown_names() {
        let d = Description::parse("grid = { layout = \"orthogonal\", step = [1, 1] }\n[[layers]]\nname = \"x\"\nsets = [\"nope\"]").unwrap();
        assert!(matches!(d.compile(&Checker, 64), Err(DescError::Unknown { kind: "set", .. })));
    }

    #[test]
    fn lines_follow_the_column_rule() {
        // Tile-edge lines as an isometric game draws them: 2 pixels per column, rows
        // j/2 and j/2 + 1 from the start, the end column excluded.
        for (dx, dy) in [(-64, -32), (-64, 32), (64, 32), (64, -32)] {
            let img = line(&format!("1,2,3,128:{dx},{dy}:2")).unwrap();
            let (ox, oy) = line_origin(dx, dy, 2);
            assert_eq!((img.width, img.height), (64, 33));
            assert_eq!((ox, oy), (dx.min(0), dy.min(0)));
            let mut n = 0;
            for j in 0..64 {
                let x = if dx < 0 { -1 - j } else { j };
                for t in 0..2 {
                    let y = dy.signum() * (j / 2 + t);
                    assert_eq!(img.get((x - ox) as u32, (y - oy) as u32), [1, 2, 3, 128], "({dx}, {dy}) column {j}");
                    n += 1;
                }
            }
            assert_eq!(img.pixels.iter().filter(|p| p[3] != 0).count(), n);
        }
        assert!(line("1,2,3,4:10,20:2").is_err());
    }

    /// Sprite `name` of `c` as a view showing the world `n` times smaller
    /// draws it (the shaders' reference renderer), anchored at the corner
    /// of a picture of the cell's size divided by `n`: what shrinking the
    /// art itself made before.
    fn render_small(c: &Compiled, name: &str, n: u32) -> RgbaImage {
        let id = c.sprite_names.iter().position(|s| s == name).unwrap();
        let s = c.atlas.sprites[id];
        let mut world = c.world(1, 1, false, false);
        let set = c.set(name).unwrap().0;
        let p = tile_render_shared::placed(&s, n);
        // (World positions are divided by `n` too.)
        let n_i = n.max(1) as i32;
        world.free.push(tile_render::PlacedSprite::new(set, -p.corner_x * n_i, -p.corner_y * n_i));
        let size = if p.step == 1 { (s.width, s.height) } else { (s.width / n, s.height / n) };
        let camera = tile_render::Camera { downscale: n, ..tile_render::Camera::new(size) };
        tile_render::reference::render(&world, &c.atlas, &camera, 0, [0; 4])
    }

    #[test]
    fn views_shown_smaller_keep_even_pixels_and_halve_offsets() {
        let d = Description::parse(
            "[grid]\nlayout = \"staggered\"\nstep = [64, 32]\n\
             [images.a]\nsource = \"a\"\n\
             [sheets.s]\nimage = \"a\"\ncell = [5, 3]\ngrid = [1, 1]\nanchor = [-19, -15]\n\
             [sheets.f]\nimage = \"a\"\ncell = [4, 4]\ngrid = [1, 1]\nanchor = [0, -12]\nscaling = \"scale_keep_anchor\"\n\
             [sheets.u]\nimage = \"a\"\ncell = [4, 4]\ngrid = [1, 1]\nanchor = [3, 3]\nscaling = \"keep\"\n\
             [[layers]]\nname = \"l\"\nsets = [\"s/*\", \"f/*\", \"u/*\"]\ncull_offset = [0, -32]\n",
        )
        .unwrap();
        let c = d.compile(&Checker, 64).unwrap();
        // One copy of the art: the sprites at full size.
        assert_eq!(c.step, (64, 32));
        let sprite = |name: &str| c.atlas.sprites[c.sprite_names.iter().position(|n| n == name).unwrap()];
        let small = |name: &str| {
            let p = tile_render_shared::placed(&sprite(name), 2);
            (p.inset_x + p.width, p.inset_y + p.height, p.corner_x, p.corner_y)
        };
        assert_eq!((sprite("s/0").width, sprite("s/0").height), (5, 3));
        assert_eq!(small("s/0"), (2, 1, -9, -7));
        assert_eq!(small("f/0"), (2, 2, 0, -12));
        assert_eq!(small("u/0"), (4, 4, 3, 3));
        // Pixel (1, 0) of the shrunk sprite is (2, 0) of the cell.
        assert_eq!(render_small(&c, "s/0", 2).get(1, 0)[0], 2);
        assert_eq!(render_small(&c, "u/0", 2).get(3, 2)[..2], [3, 2]);
    }

    /// Pixels `(x, y, ·)` of 8 × 4: red = column, green = row. Column 0 has
    /// palette index 254 and column 7 index 255; the options' `transparent`
    /// indices (default 254 and 255) are clear, the others opaque.
    struct Columns;
    impl ImageLoader for Columns {
        fn load(&self, _: &str, options: &toml::Table) -> Result<Vec<RgbaImage>, String> {
            let clear: Vec<i64> = match options.get("transparent").and_then(|t| t.as_array()) {
                Some(list) => list.iter().filter_map(|v| v.as_integer()).collect(),
                None => vec![254, 255],
            };
            Ok(vec![RgbaImage::from_fn(8, 4, |x, y| {
                let index = [254, 1, 2, 3, 4, 5, 6, 255][x as usize];
                if clear.contains(&index) { [0; 4] } else { [x as u8, y as u8, 7, 255] }
            })])
        }
    }

    /// The shrunk sprite `s/0` of `text` (a description with one 8 × 4 sheet
    /// `s`) as columns of red values, `None` where clear, per row.
    fn shrunk(text: &str, n: u32) -> Vec<Vec<Option<u8>>> {
        let c = Description::parse(text).unwrap().compile(&Columns, 64).unwrap();
        let img = render_small(&c, "s/0", n);
        (0..img.height).map(|y| (0..img.width).map(|x| Some(img.get(x, y)).filter(|p| p[3] != 0).map(|p| p[0])).collect()).collect()
    }

    /// Two 4 × 4 cursor cells at (1, 1) and (6, 1), a 1-pixel grid of grey
    /// between them; the first's hot spot (2, 3) marked in orange in the
    /// grid, the second unmarked.
    struct Marked;
    impl ImageLoader for Marked {
        fn load(&self, _: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
            Ok(vec![RgbaImage::from_fn(11, 6, |x, y| match (x, y) {
                (3, 0) | (0, 4) => [228, 152, 24, 255],
                (_, 0) | (0, _) | (5, _) | (10, _) | (_, 5) => [70, 70, 70, 255],
                _ => [1, 2, 3, 255],
            })])
        }
    }

    #[test]
    fn anchor_marks_beside_a_cell_give_its_hot_spot() {
        let text = "[grid]\nlayout = \"orthogonal\"\nstep = [4, 4]\n\
            [images.c]\nsource = \"c\"\n\
            [sheets.c]\nimage = \"c\"\ncell = [4, 4]\ngrid = [2, 1]\norigin = [1, 1]\nspacing = [1, 0]\nanchor = [-1, -1]\nanchor_marks = [230, 150, 20]\n";
        let d = Description::parse(text).unwrap();
        for c in [d.compile(&Marked, 64).unwrap(), d.compile_with(&Marked, 64, false, None).unwrap()] {
            let anchor = |name: &str| {
                let s = c.atlas.sprites[c.sets.frame(c.set(name).unwrap().0, 0).unwrap().0 as usize];
                (s.anchor_x, s.anchor_y)
            };
            assert_eq!(anchor("c/0"), (-2, -3));
            // No marks: the sheet's anchor.
            assert_eq!(anchor("c/1"), (-1, -1));
        }
    }

    const BOXED: &str = "[grid]\nlayout = \"orthogonal\"\nstep = [8, 4]\n\
        [images.a]\nsource = \"a\"\n\
        [sheets.s]\nimage = \"a\"\ncell = [8, 4]\ngrid = [1, 1]\n";

    #[test]
    fn sampling_from_the_cell_takes_even_columns() {
        // Columns 1..=6 are opaque: the shrunk sprite shows 0 (clear), 2, 4, 6.
        assert_eq!(shrunk(BOXED, 2)[0], [None, Some(2), Some(4), Some(6)]);
    }

    #[test]
    fn sampling_from_the_box_follows_the_boxs_origin() {
        // The box is columns 1..=6 (origin 1, width 6), all four rows. Odd
        // origin: samples are columns 1, 3, 5 from the box's origin divided
        // by 2, rounded down (0); a box of 6 columns covers 3 pixels, so the
        // fourth is clear although the cell's column 6 is opaque.
        let rows = shrunk(&format!("{BOXED}sample_from = \"box\"\n"), 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], [Some(1), Some(3), Some(5), None]);
        // Even origin in y (0): rows 0 and 2.
        assert_eq!(rows[1].len(), 4);
    }

    #[test]
    fn the_box_origin_is_divided_and_the_samples_follow_its_parity() {
        // Columns 3.. only (1 and 2 are made clear): origin 3 -> pixel 1
        // holds column 3, pixel 2 column 5, nothing before or after.
        let text = format!("{BOXED}sample_from = \"box\"\n[blank_loader]\ntransparent = [254, 255, 1, 2]\n");
        let rows = shrunk(&text, 2);
        assert_eq!(rows[0], [None, Some(3), Some(5), None]);
    }

    #[test]
    fn rows_are_sampled_from_the_boxs_top_too() {
        // A box starting at row 1 (rows 1..4, height 3) of a 4-row cell: one
        // pixel row (3 / 2) at row 1 / 2 = 0, sampling cell row 1.
        struct Rows;
        impl ImageLoader for Rows {
            fn load(&self, _: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                Ok(vec![RgbaImage::from_fn(2, 4, |x, y| if y == 0 { [0; 4] } else { [x as u8, y as u8, 0, 255] })])
            }
        }
        let text = "[grid]\nlayout = \"orthogonal\"\nstep = [8, 4]\n[images.a]\nsource = \"a\"\n\
                    [sheets.s]\nimage = \"a\"\ncell = [2, 4]\ngrid = [1, 1]\nsample_from = \"box\"\n";
        let c = Description::parse(text).unwrap().compile(&Rows, 64).unwrap();
        let s = c.atlas.sprites[0];
        assert_eq!((s.box_x, s.box_y, s.box_w, s.box_h), (0, 1, 2, 3));
        let img = render_small(&c, "s/0", 2);
        assert_eq!((img.width, img.height), (1, 2));
        // Pixel row 0 holds cell row 1 (green 1), row 1 is past the box's 3 / 2 rows.
        assert_eq!(img.get(0, 0), [0, 1, 0, 255]);
        assert_eq!(img.get(0, 1)[3], 0);
    }

    #[test]
    fn the_blank_load_decides_the_box() {
        // Drawn with 254 and 255 clear, but only 255 blank (the game's sprite
        // format): column 0 is in the box, so the origin is even and the
        // samples are columns 0, 2, 4 (column 0 itself is clear).
        let text = format!("{BOXED}sample_from = \"box\"\n[blank_loader]\ntransparent = [255]\n");
        assert_eq!(shrunk(&text, 2)[0], [None, Some(2), Some(4), None]);
        // An image's own `blank` overrides it: 254 blank again -> odd origin.
        let text = format!("[blank_loader]\ntransparent = [255]\n{}", BOXED.replace("source = \"a\"\n", "source = \"a\"\nblank = { transparent = [254, 255] }\n"));
        assert_eq!(shrunk(&format!("{text}sample_from = \"box\"\n"), 2)[0], [Some(1), Some(3), Some(5), None]);
    }

    #[test]
    fn art_for_views_shown_smaller_can_come_from_another_cell() {
        // A game that keeps a second sprite for its zoomed-out view: it is in
        // the atlas too, after the named sprites, drawn instead there.
        let text = "[grid]\nlayout = \"orthogonal\"\nstep = [8, 4]\n[images.a]\nsource = \"a\"\n\
                    [sheets.s]\nimage = \"a\"\ncell = [4, 4]\ngrid = [1, 1]\norigin = [0, 0]\nscaled_origin = [8, 4]\n";
        let c = Description::parse(text).unwrap().compile(&Checker, 64).unwrap();
        assert_eq!((c.sprite_names.len(), c.atlas.sprites.len()), (1, 2));
        assert_eq!(c.atlas.sprites[0].downscaled, 2);
        let full = render_small(&c, "s/0", 1);
        assert_eq!(full.get(0, 0)[..2], [0, 0]);
        // The cell at (8, 4), every second pixel.
        let small = render_small(&c, "s/0", 2);
        assert_eq!([small.get(0, 0), small.get(1, 0)].map(|p| [p[0], p[1]]), [[8, 4], [10, 4]]);
        // A compile without the pixels numbers them the same.
        let layout = Description::parse(text).unwrap().compile_layout(&Counting(std::cell::Cell::new(0)), 64).unwrap();
        assert_eq!((layout.atlas.sprites.len(), layout.atlas.sprites[0].downscaled), (2, 2));
    }

    #[test]
    fn boxes_change_nothing_at_full_size() {
        let text = format!("{BOXED}sample_from = \"box\"\n[blank_loader]\ntransparent = [255]\n");
        let c = Description::parse(&text).unwrap().compile(&Columns, 64).unwrap();
        let s = c.atlas.sprites[0];
        assert_eq!((s.width, s.height, s.anchor_x, s.anchor_y), (8, 4, 0, 0));
        let page = &c.atlas.pages[s.page as usize];
        assert_eq!(page.get(s.atlas_x + 3, s.atlas_y + 2), [3, 2, 7, 255]);
        assert_eq!(render_small(&c, "s/0", 1).get(3, 2), [3, 2, 7, 255]);
    }

    #[test]
    fn boxes_are_found_and_empty_ones_draw_nothing() {
        let img = RgbaImage::from_fn(6, 5, |x, y| if (2..=4).contains(&x) && (1..=2).contains(&y) { [1, 1, 1, 9] } else { [7, 7, 7, 0] });
        assert_eq!(opaque_box(&img), Some([2, 1, 3, 2]));
        assert_eq!(opaque_box(&RgbaImage::new(3, 3)), None);
        // A cell that is all blank: an empty box, nothing drawn shrunk
        // (columns 1 and 2 of `Columns`, made blank; drawn they are not).
        let text = format!("{BOXED}cell = [2, 4]\norigin = [1, 0]\nsample_from = \"box\"\n[blank_loader]\ntransparent = [1, 2]\n").replace("cell = [8, 4]\n", "");
        let c = Description::parse(&text).unwrap().compile(&Columns, 64).unwrap();
        let s = c.atlas.sprites[0];
        assert_eq!((s.box_w, s.box_h), (0, 0));
        assert!(render_small(&c, "s/0", 2).pixels.iter().all(|p| p[3] == 0));
        assert_eq!(render_small(&c, "s/0", 1).get(1, 0), [2, 0, 7, 255]);
    }

    // What compiling a description smaller made before views shown smaller
    // sampled the full-size art themselves: the art shrunk on the CPU. Kept
    // here only to show that the renderer draws exactly the same.

    /// Every `n`-th pixel of every `n`-th row, from the top-left.
    fn downscale(img: &RgbaImage, n: u32) -> RgbaImage {
        RgbaImage::from_fn(img.width / n, img.height / n, |x, y| img.get(x * n, y * n))
    }

    /// `img` shrunk by `n` the way a game does that keeps its sprites
    /// cropped to `bounds` (their box): it samples the box at every `n`-th
    /// pixel from the box's top-left, covering `box size / n` pixels
    /// (rounded down), drawn at the box's origin divided by `n` (rounded
    /// down); the cell's own size, rounded down, is the size of the result.
    fn downscale_from_box(img: &RgbaImage, n: u32, bounds: Option<[u32; 4]>) -> RgbaImage {
        let (w, h) = (img.width / n, img.height / n);
        let Some([bx, by, bw, bh]) = bounds else { return RgbaImage::new(w, h) };
        let (x0, y0) = (bx / n, by / n);
        RgbaImage::from_fn(w, h, |x, y| match (x.checked_sub(x0), y.checked_sub(y0)) {
            (Some(i), Some(j)) if i < bw / n && j < bh / n => img.get(bx + n * i, by + n * j),
            _ => [0; 4],
        })
    }

    #[test]
    fn the_old_cpu_shrink_samples_the_box() {
        let img = RgbaImage::from_fn(6, 5, |x, y| if (2..=4).contains(&x) && (1..=2).contains(&y) { [1, 1, 1, 9] } else { [7, 7, 7, 0] });
        assert!(downscale_from_box(&img, 2, None).pixels.iter().all(|p| p[3] == 0));
        let small = downscale_from_box(&img, 2, opaque_box(&img));
        assert_eq!((small.width, small.height), (3, 2));
        assert_eq!(small.pixels.iter().filter(|p| p[3] != 0).count(), 1);
        assert_eq!(small.get(1, 0), [1, 1, 1, 9]);
    }

    /// A 64 × 48 picture of palette indices: a blob of index 9 and 10 in
    /// every 16 × 12 cell, off centre by the cell's position (so boxes start
    /// at odd and even columns and rows), the rest index 255 or (cell
    /// corners) 254; drawn with 254 and 255 clear unless the options' list
    /// `transparent` says otherwise.
    struct Blobs;
    impl ImageLoader for Blobs {
        fn load(&self, _: &str, options: &toml::Table) -> Result<Vec<RgbaImage>, String> {
            let clear: Vec<i64> = match options.get("transparent").and_then(|t| t.as_array()) {
                Some(list) => list.iter().filter_map(|v| v.as_integer()).collect(),
                None => vec![254, 255],
            };
            Ok(vec![RgbaImage::from_fn(64, 48, |x, y| {
                let (c, r, cx, cy) = (x / 16, y / 12, x % 16, y % 12);
                let index = if (cx < 2 && cy < 2) || (cx > 13 && cy > 9 && c % 2 == 1) {
                    254
                } else if (1 + c + r..10 + c).contains(&cx) && (r + c % 2..7 + r).contains(&cy) {
                    9 + (cx + cy) % 2
                } else {
                    255
                };
                if clear.contains(&(index as i64)) { [0; 4] } else { [x as u8 * 3, y as u8 * 5, index as u8, 255] }
            })])
        }
    }

    #[test]
    fn views_shown_smaller_draw_what_the_cpu_shrink_did() {
        // A sheet of 4 × 4 cells drawn on a grid both ways: compiled once and
        // drawn by a view at downscale 2, and (as before) each sprite shrunk
        // on the CPU from the same cells (from its box: the box of what the
        // blank load leaves) and drawn 1:1 on a grid of half the steps, with
        // its layers' offsets and anchors halved (or kept) as each sheet
        // says. Sheets sampling from the cell and from the box, each scaling.
        let text = "[grid]\nlayout = \"staggered\"\nstep = [8, 6]\n\
            [blank_loader]\ntransparent = [255]\n\
            [images.a]\nsource = \"a\"\n\
            [sheets.cells]\nimage = \"a\"\ncell = [16, 12]\nanchor = [-3, -7]\n\
            [sheets.boxes]\nimage = \"a\"\ncell = [16, 12]\nanchor = [-5, 9]\nsample_from = \"box\"\n\
            [sheets.kept]\nimage = \"a\"\ncell = [16, 12]\nanchor = [-11, 1]\nsample_from = \"box\"\nscaling = \"scale_keep_anchor\"\n\
            [sheets.screen]\nimage = \"a\"\ncell = [16, 12]\ngrid = [1, 1]\nanchor = [1, -1]\nscaling = \"keep\"\n\
            [[layers]]\nname = \"a\"\nsets = [\"cells/*\"]\noffset = [-1, 3]\n\
            [[layers]]\nname = \"b\"\nsets = [\"boxes/*\"]\noffset = [5, -7]\n\
            [[layers]]\nname = \"c\"\nsets = [\"kept/*\", \"screen/*\"]\noffset = [-3, 0]\n";
        let desc = Description::parse(text).unwrap();
        let c = desc.compile(&Blobs, 256).unwrap();
        let (cols, rows) = (9, 14);
        let fill = |world: &mut tile_render::TileWorld, c: &Compiled| {
            for row in 0..rows {
                for col in 0..cols {
                    let k = (col * 7 + row * 3) % 16;
                    for (l, set) in [("a", format!("cells/{k}")), ("b", format!("boxes/{}", (k + 5) % 16)), ("c", format!("kept/{}", (k + 9) % 16))] {
                        world.set(tile_render::LayerId(c.layer_index(l).unwrap()), col, row, c.value(l, &set).unwrap());
                    }
                    if (col + row) % 5 == 0 {
                        world.set(tile_render::LayerId(2), col, row, c.value("c", "screen/0").unwrap());
                    }
                }
            }
        };
        let mut world = c.world(cols, rows, true, false);
        fill(&mut world, &c);
        // The old way: an atlas of the shrunk sprites, in the same order.
        let blank = Blobs.load("a", &desc.blank_loader).unwrap().remove(0);
        let full = Blobs.load("a", &toml::Table::new()).unwrap().remove(0);
        let mut atlas = tile_render::AtlasBuilder::new(256);
        for name in &c.sprite_names {
            let (sheet, k) = name.split_once('/').unwrap();
            let k: u32 = k.parse().unwrap();
            let s = &desc.sheets[sheet];
            let (x, y) = (k % 4 * 16, k / 4 * 12);
            let cell = full.crop(x, y, 16, 12);
            let (image, anchor) = match (sheet, s.sample_from) {
                ("screen", _) => (cell, s.anchor),
                (_, SampleFrom::Box) => (downscale_from_box(&cell, 2, opaque_box(&blank.crop(x, y, 16, 12))), s.anchor),
                (_, SampleFrom::Cell) => (downscale(&cell, 2), s.anchor),
            };
            let anchor = if s.scaling == SheetScaling::Scale { anchor.map(|a| a / 2) } else { anchor };
            atlas.add(&image, (anchor[0], anchor[1])).unwrap();
        }
        let atlas = atlas.finish();
        let mut old = c.world(cols, rows, true, false);
        old.grid.step = (4, 3);
        for (l, spec) in c.layers.iter().enumerate() {
            old.layer_mut(tile_render::LayerId(l)).offset = (spec.offset.0 / 2, spec.offset.1 / 2);
        }
        fill(&mut old, &c);
        let gpu = tile_render::Headless::new().expect("GPU");
        for (x, y) in [(0, 0), (-7, 3), (11, -5), (29, 17)] {
            let camera = tile_render::Camera { x, y, overhang: (8, 8, 8, 8), ..tile_render::Camera::new((40, 36)) };
            let want = tile_render::reference::render(&old, &atlas, &camera, 0, [0, 0, 0, 255]);
            let got = tile_render::reference::render(&world, &c.atlas, &tile_render::Camera { downscale: 2, ..camera }, 0, [0, 0, 0, 255]);
            assert_eq!(got, want, "camera at ({x}, {y})");
            // The shaders draw the same.
            let mut renderer = tile_render::TileRenderer::new(&gpu.device, wgpu::TextureFormat::Rgba8Unorm, tile_render::Shaders::new(viewer_spirv::SPIRV, viewer_spirv::SPIRV_FALLBACK));
            renderer.set_atlas(&gpu.device, &gpu.queue, &c.atlas);
            renderer.set_world(&gpu.device, &world);
            assert_eq!(gpu.render(&mut renderer, &tile_render::Camera { downscale: 2, ..camera }, 0, [0, 0, 0, 255]), want, "GPU, camera at ({x}, {y})");
            assert!(want.pixels.iter().filter(|p| p[..3] != [0, 0, 0]).count() > 400);
        }
    }

    fn reference_outline(sprite: &RgbaImage, width: u32, color: [u8; 4], smooth: bool) -> RgbaImage {
        let t = width as i32;
        let (w, h) = (sprite.width as i32 + 2 * t, sprite.height as i32 + 2 * t);
        let opaque = |x: i32, y: i32| {
            let (sx, sy) = (x - t, y - t);
            sx >= 0 && sy >= 0 && sx < sprite.width as i32 && sy < sprite.height as i32 && sprite.get(sx as u32, sy as u32)[3] != 0
        };
        let mut outside = vec![false; (w * h) as usize];
        let mut stack: Vec<(i32, i32)> = (0..w).flat_map(|x| [(x, 0), (x, h - 1)]).chain((0..h).flat_map(|y| [(0, y), (w - 1, y)])).collect();
        while let Some((x, y)) = stack.pop() {
            if x < 0 || y < 0 || x >= w || y >= h || outside[(y * w + x) as usize] || opaque(x, y) { continue; }
            outside[(y * w + x) as usize] = true;
            for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] { stack.push((x + dx, y + dy)); }
        }
        RgbaImage::from_fn(w as u32, h as u32, |x, y| {
            let (x, y) = (x as i32, y as i32);
            if !outside[(y * w + x) as usize] { return [0; 4]; }
            if !smooth {
                let near = (-t..=t).any(|dy| (-t..=t).any(|dx| dx * dx + dy * dy <= t * t + t && opaque(x + dx, y + dy)));
                return if near { color } else { [0; 4] };
            }
            let mut nearest = f32::MAX;
            for dy in -t..=t {
                for dx in -t..=t {
                    if !opaque(x + dx, y + dy) { continue; }
                    let a = (dx.abs() as f32 - 0.5).max(0.0);
                    let b = (dy.abs() as f32 - 0.5).max(0.0);
                    nearest = nearest.min(a * a + b * b);
                }
            }
            let cov = (t as f32 + 0.5 - nearest.sqrt()).clamp(0.0, 1.0);
            if cov > 0.0 { color.map(|c| (c as f32 * cov).round() as u8) } else { [0; 4] }
        })
    }

    #[test]
    fn separable_edt_outline_matches_bruteforce_bit_for_bit() {
        let src = RgbaImage::from_fn(48, 36, |x, y| {
            let ring = (x as i32 - 22).pow(2) + (y as i32 - 17).pow(2);
            let on = (49..=169).contains(&ring) || (x == 0 && y == 0) || (x == 47 && y == 35) || (x == 3 && y == 18);
            if on { [10, 20, 30, 255] } else { [0; 4] }
        });
        let color = [220, 180, 90, 217];
        for smooth in [false, true] {
            for width in 1..=8 {
                let got = outline(&src, width, color, smooth);
                let want = reference_outline(&src, width, color, smooth);
                assert_eq!(got, want, "mismatch at smooth={smooth} width={width}");
            }
        }
    }

    #[test]
    fn generated_size_matches_generate_image_for_all_prefixes() {
        struct EmptyLoader;
        impl ImageLoader for EmptyLoader {
            fn load(&self, _: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                Err("unexpected load".into())
            }
        }
        let cases = [
            "solid:17,34,51,255:16x12",
            "line:255,255,255,255:12,8:3",
            "arrow:255,215,0,255:20x28",
            "marker_shadow:0,0,0,128:24x12",
            "crosshair:255,0,0,255:24x24",
            "pointer:255,255,255,255:20x20",
            "gilded_arrow:220,180,60,255:32x40",
            "gilded_arrow:220,180,60,255:32x40@3",
            "panes:200,200,200,255:32x24:vertical11:free",
            "rects:40x24;255,0,255,255:0,0,40,24",
            "glyphs:255,255,255,255:0,0,0,255:2",
            "hourglass:18x26:4",
        ];
        for src in cases {
            let size = Description::generated_size(src).unwrap().unwrap_or_else(|e| panic!("{src}: {e}"));
            let img = Description::generate_image(src).unwrap().unwrap_or_else(|e| panic!("{src}: {e}"));
            assert_eq!(size, (img.width, img.height), "size mismatch for {src}");
        }
        // `pixels = false` compile produces identical sprite dimensions without decoding pixels.
        let text = "[grid]\nlayout = \"orthogonal\"\nstep = [16, 16]\n\
            [images.ga]\nsource = \"gilded_arrow:220,180,60,255:32x40@2\"\n\
            [images.hc]\nsource = \"hourglass:18x26:4\"\n\
            [sheets.ga]\nimage = \"ga\"\ncell = [32, 40]\n\
            [sheets.hc]\nimage = \"hc\"\ncell = [18, 26]\n";
        let desc = Description::parse(text).unwrap();
        let full = desc.compile(&EmptyLoader, 256).unwrap();
        let layout = desc.compile_layout(&EmptyLoader, 256).unwrap();
        assert_eq!(full.sprite_names, layout.sprite_names);
        assert_eq!(full.atlas.sprites.len(), layout.atlas.sprites.len());
        for (f, l) in full.atlas.sprites.iter().zip(&layout.atlas.sprites) {
            assert_eq!((f.width, f.height, f.anchor_x, f.anchor_y), (l.width, l.height, l.anchor_x, l.anchor_y));
        }
    }

    #[test]
    fn parallel_compile_and_grow_match_sequential_bit_for_bit() {
        struct SyncLoader;
        impl ImageLoader for SyncLoader {
            fn load(&self, source: &str, options: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                Blobs.load(source, options)
            }
            fn indexed(&self, source: &str, options: &toml::Table) -> Result<Option<Vec<IndexedFrame>>, String> {
                if !source.starts_with("idx_") { return Ok(None); }
                let seed = source.bytes().fold(0u8, |a, b| a.wrapping_add(b));
                let transparent: Vec<u8> = options.get("transparent")
                    .and_then(|t| t.as_array())
                    .map(|a| a.iter().filter_map(|v| v.as_integer().map(|n| n as u8)).collect())
                    .unwrap_or_else(|| vec![254, 255]);
                let mut pal = [[0u8; 4]; 256];
                for i in 0..256 {
                    pal[i] = if transparent.contains(&(i as u8)) {
                        [0, 0, 0, 0]
                    } else {
                        [i as u8, seed.wrapping_add(i as u8), 200, 255]
                    };
                }
                let pixels = IndexImage::from_fn(48, 24, |x, y| {
                    if x % 16 == 0 || y % 12 == 0 { 255 }
                    else if x % 16 == 1 { 254 }
                    else { ((x + y + u32::from(seed)) % 200) as u8 }
                });
                Ok(Some(vec![IndexedFrame { pixels, palette: pal.to_vec() }]))
            }
            fn indexed_palettes(&self, source: &str, options: &toml::Table) -> Result<Option<Vec<Vec<[u8; 4]>>>, String> {
                Ok(self.indexed(source, options)?.map(|v| v.into_iter().map(|f| f.palette).collect()))
            }
        }
        let base_toml = "[grid]\nlayout = \"staggered\"\nstep = [32, 16]\n\
            [blank_loader]\ntransparent = [255]\n\
            [images.rgba]\nsource = \"rgba\"\n\
            [images.idx0]\nsource = \"idx_a\"\n\
            [images.idx1]\nsource = \"idx_b\"\n\
            [images.ga]\nsource = \"gilded_arrow:220,180,60,255:24x32\"\n\
            [sheets.r]\nimage = \"rgba\"\ncell = [16, 12]\nsample_from = \"box\"\n\
            [sheets.i0]\nimage = \"idx0\"\ncell = [16, 12]\nsample_from = \"box\"\n\
            [sheets.i1]\nimage = \"idx1\"\ncell = [16, 12]\nsample_from = \"box\"\n\
            [sheets.g]\nimage = \"ga\"\ncell = [24, 32]\n\
            [[layers]]\nname = \"main\"\nsets = [\"i0/*\", \"i1/*\"]\n";
        let add_toml = "[images.idx2]\nsource = \"idx_c\"\n\
            [images.idx3]\nsource = \"idx_d\"\n\
            [sheets.i2]\nimage = \"idx2\"\ncell = [16, 12]\nsample_from = \"box\"\n\
            [sheets.i3]\nimage = \"idx3\"\ncell = [16, 12]\nsample_from = \"box\"\n";
        let desc = Description::parse(base_toml).unwrap();
        let (mut seq_c, mut seq_g) = desc.compile_growing(&SyncLoader, 256, true).unwrap();
        let (mut par_c, mut par_g) = desc.compile_growing_parallel(&SyncLoader, 256, true).unwrap();
        assert_eq!(seq_c.atlas.sprites, par_c.atlas.sprites);
        assert_eq!(seq_c.atlas.palettes, par_c.atlas.palettes);
        assert_eq!(seq_c.atlas.pages, par_c.atlas.pages);
        assert_eq!(seq_c.atlas.index_pages, par_c.atlas.index_pages);
        assert_eq!(seq_c.sprite_names, par_c.sprite_names);
        let g_seq = seq_g.grow(&seq_c, add_toml, &SyncLoader).unwrap();
        let g_par = par_g.grow_parallel(&par_c, add_toml, &SyncLoader).unwrap();
        // Coalesced shelf blits produce fewer blits than sprites while preserving exact atlas pixels.
        assert!(g_seq.atlas.blits.len() < g_seq.atlas.sprites.len());
        assert_eq!(g_seq.atlas.sprites, g_par.atlas.sprites);
        assert_eq!(g_seq.atlas.palettes, g_par.atlas.palettes);
        seq_c.apply(&g_seq);
        par_c.apply(&g_par);
        assert_eq!(seq_c.atlas.sprites, par_c.atlas.sprites);
        assert_eq!(seq_c.atlas.pages, par_c.atlas.pages);
        assert_eq!(seq_c.atlas.index_pages, par_c.atlas.index_pages);
    }

    #[test]
    fn compact_font_sheets_match_legacy_per_glyph_sheets() {
        struct GlyphSheetLoader;
        impl ImageLoader for GlyphSheetLoader {
            fn load(&self, _: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                Ok(vec![RgbaImage::from_fn(64, 16, |x, y| {
                    if x % 16 > 0 && y > 1 && y < 14 { [(x * 3) as u8, (y * 15) as u8, 200, 255] } else { [0; 4] }
                })])
            }
        }
        let legacy = "[grid]\nlayout = \"orthogonal\"\nstep = [16, 16]\n\
            [images.f]\nsource = \"font\"\n\
            [sheets.t_0]\nimage = \"f\"\norigin = [0, 0]\ncell = [8, 12]\ngrid = [1, 1]\nanchor = [-1, 10]\ngroup = \"t\"\nfirst_index = 0\n\
            [sheets.t_1]\nimage = \"f\"\norigin = [16, 0]\ncell = [10, 12]\ngrid = [1, 1]\nanchor = [0, 10]\ngroup = \"t\"\nfirst_index = 1\n\
            [sheets.t_2]\nimage = \"f\"\norigin = [32, 0]\ncell = [12, 12]\ngrid = [1, 1]\nanchor = [2, 9]\ngroup = \"t\"\nfirst_index = 2\n\
            [sheets.t_3]\nimage = \"f\"\norigin = [48, 0]\ncell = [14, 12]\ngrid = [1, 1]\nanchor = [1, 10]\ngroup = \"t\"\nfirst_index = 3\n";
        let compact = "[grid]\nlayout = \"orthogonal\"\nstep = [16, 16]\n\
            [images.f]\nsource = \"font\"\n\
            [font_sheets.t]\nimage = \"f\"\nglyphs = [\n\
              [0, 0, 0, 8, 12, -1, 10],\n\
              [1, 16, 0, 10, 12, 0, 10],\n\
              [2, 32, 0, 12, 12, 2, 9],\n\
              [3, 48, 0, 14, 12, 1, 10],\n\
            ]\n";
        let c_leg = Description::parse(legacy).unwrap().compile(&GlyphSheetLoader, 256).unwrap();
        let c_com = Description::parse(compact).unwrap().compile(&GlyphSheetLoader, 256).unwrap();
        assert_eq!(c_leg.sprite_names, c_com.sprite_names);
        assert_eq!(c_leg.atlas.sprites, c_com.atlas.sprites);
        assert_eq!(c_leg.atlas.pages, c_com.atlas.pages);
        for k in 0..4 {
            assert_eq!(c_leg.set(&format!("t/{k}")), c_com.set(&format!("t/{k}")));
        }
    }

    #[test]
    fn binary_cache_roundtrip_metadata_and_grow() {
        let text = "[grid]\nlayout = \"staggered\"\nstep = [32, 16]\n\
            [blank_loader]\ntransparent = [255]\n\
            [images.a]\nsource = \"a\"\n\
            [sheets.s]\nimage = \"a\"\ncell = [16, 12]\nsample_from = \"box\"\n\
            [[layers]]\nname = \"l\"\nsets = [\"s/*\"]\n";
        let desc = Description::parse(text).unwrap();
        let (orig_c, mut orig_g) = desc.compile_growing(&Blobs, 256, true).unwrap();
        let path = std::env::temp_dir().join(format!(
            "render-desc-cache-test-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let key = 0x1234_5678_9ABC_DEF0u64;
        cache::write_cache(&path, key, &orig_c, &orig_g).unwrap();
        // Wrong key is rejected.
        assert!(cache::read_cache(&path, key ^ 1, &Blobs).is_none());
        // Metadata-only load skips pixel pages and yields pixels=false Growing.
        let (meta_c, meta_g) = cache::read_cache_metadata(&path, key, &Blobs).expect("meta hit");
        assert!(!meta_g.pixels());
        assert!(meta_c.atlas.pages.is_empty() && meta_c.atlas.index_pages.is_empty());
        assert_eq!(meta_c.atlas.sprites, orig_c.atlas.sprites);
        assert_eq!(meta_c.sprite_names, orig_c.sprite_names);
        assert_eq!(meta_c.fonts.len(), orig_c.fonts.len());
        // Full cache load restores exact atlas, sets, layers, and Growing state.
        let (mut loaded_c, mut loaded_g) = cache::read_cache(&path, key, &Blobs).expect("full hit");
        assert_eq!(loaded_c.atlas.sprites, orig_c.atlas.sprites);
        assert_eq!(loaded_c.atlas.palettes, orig_c.atlas.palettes);
        assert_eq!(loaded_c.atlas.pages, orig_c.atlas.pages);
        assert_eq!(loaded_c.atlas.index_pages, orig_c.atlas.index_pages);
        assert_eq!(loaded_c.sprite_names, orig_c.sprite_names);
        assert_eq!(loaded_c.layers.len(), orig_c.layers.len());
        for (l, o) in loaded_c.layers.iter().zip(&orig_c.layers) {
            assert_eq!((&l.name, &l.lut, l.offset, l.blend, l.pass), (&o.name, &o.lut, o.offset, o.blend, o.pass));
        }
        for (name, _) in orig_c.names.iter() {
            assert_eq!(loaded_c.set(name), orig_c.set(name));
        }
        // Subsequent grow works cleanly after cache restore without overwriting cached pages.
        let add = "[images.b]\nsource = \"b\"\n[sheets.t]\nimage = \"b\"\ncell = [16, 12]\n";
        let g1 = orig_g.grow(&orig_c, add, &Blobs).unwrap();
        let g2 = loaded_g.grow(&loaded_c, add, &Blobs).unwrap();
        assert_eq!(g1.sprite_names, g2.sprite_names);
        assert_eq!(g1.atlas.sprites.len(), g2.atlas.sprites.len());
        loaded_c.apply(&g2);
        assert!(loaded_c.set("t/0").is_some());
        // Corrupted payload is rejected.
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        assert!(cache::read_cache(&path, key, &Blobs).is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fast_addition_roundtrip_growth_cache_and_merge_match_toml_bit_for_bit() {
        let base_toml = "[grid]\nlayout = \"orthogonal\"\nstep = [16, 16]\n\
            [images.a]\nsource = \"a\"\n\
            [sheets.s]\nimage = \"a\"\ncell = [16, 12]\n\
            [[layers]]\nname = \"main\"\nsets = [\"s/*\", \"anim/*\", \"g/*\"]\n";
        let add1_toml = "[images.b]\nsource = \"a\"\ntransparent = [254, 255]\n\
            [sheets.b]\nimage = \"b\"\ncell = [16, 12]\ngroup = \"g\"\nfirst_index = 0\n\
            [sets.\"anim/0\"]\nframes = [\"g/0\", \"g/1\", \"g/2\", \"g/3\"]\n";
        let add2_toml = "[images.c]\nsource = \"solid:20,40,60,255:32x16\"\n\
            [font_sheets.fc]\nimage = \"c\"\ngroup = \"f\"\nscaling = \"keep\"\nglyphs = [\n\
              [32, 0, 0, 8, 12, 0, -10],\n\
              [33, 8, 0, 8, 12, 1, -10],\n\
            ]\n";

        let base = Description::parse(base_toml).unwrap();
        let (mut c_toml, mut g_toml) = base.compile_growing(&Blobs, 256, true).unwrap();
        let (mut c_fast, mut g_fast) = base.compile_growing(&Blobs, 256, true).unwrap();
        let (mut c_merge, mut g_merge) = base.compile_growing(&Blobs, 256, true).unwrap();
        let (c_cache, mut g_cache) = base.compile_growing(&Blobs, 256, true).unwrap();

        let a1: Addition = toml::from_str(add1_toml).unwrap();
        let a2: Addition = toml::from_str(add2_toml).unwrap();
        let fast1 = a1.encode_fast();
        let fast2 = a2.encode_fast();

        let gr1_t = g_toml.grow(&c_toml, add1_toml, &Blobs).unwrap();
        c_toml.apply(&gr1_t);
        let gr2_t = g_toml.grow(&c_toml, add2_toml, &Blobs).unwrap();
        c_toml.apply(&gr2_t);

        let gr1_f = g_fast.grow(&c_fast, &fast1, &Blobs).unwrap();
        c_fast.apply(&gr1_f);
        let gr2_f = g_fast.grow(&c_fast, &fast2, &Blobs).unwrap();
        c_fast.apply(&gr2_f);
        assert_eq!(c_toml.atlas.sprites, c_fast.atlas.sprites);
        assert_eq!(c_toml.atlas.pages, c_fast.atlas.pages);
        assert_eq!(c_toml.sprite_names, c_fast.sprite_names);
        assert_eq!(c_toml.layers[0].lut, c_fast.layers[0].lut);

        // Merged growth equals sequential apply bit-for-bit.
        let mut merged = gr1_f.clone();
        assert!(merged.try_merge(&gr2_f));
        c_merge.apply(&merged);
        let _ = &mut g_merge;
        assert_eq!(c_toml.atlas.sprites, c_merge.atlas.sprites);
        assert_eq!(c_toml.atlas.pages, c_merge.atlas.pages);
        assert_eq!(c_toml.sprite_names, c_merge.sprite_names);
        assert_eq!(c_toml.layers[0].lut, c_merge.layers[0].lut);

        // Growth cache roundtrip (full + metadata-only + stamp invalidation).
        struct SyncBlobs;
        impl ImageLoader for SyncBlobs {
            fn load(&self, s: &str, o: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                Blobs.load(s, o)
            }
        }
        let path1 = std::env::temp_dir().join(format!(
            "render-desc-grow-cache-{}.bin",
            std::process::id()
        ));
        let stamps = vec![cache::FileStamp {
            path: "a".into(),
            len: 123,
            mtime_secs: 456,
            mtime_nanos: 789,
            exists: true,
        }];
        let (gr1_c, delta1) = g_cache.grow_with_delta_parallel(&c_cache, &fast1, &SyncBlobs).unwrap();
        cache::write_growth_cache(&path1, 0xABCD, &stamps, &gr1_c, &delta1).unwrap();
        // Stamp validator rejecting returns None.
        assert!(cache::read_growth_cache(&path1, 0xABCD, &SyncBlobs, |_| false).is_none());
        // Full cache hit restores exact growth + delta.
        let (restored_g, restored_d) = cache::read_growth_cache(&path1, 0xABCD, &SyncBlobs, |s| s == stamps.as_slice()).unwrap();
        let (mut c_rest, mut g_rest) = base.compile_growing(&Blobs, 256, true).unwrap();
        g_rest.apply_cached_delta(restored_d);
        c_rest.apply(&restored_g);
        let gr2_rest = g_rest.grow(&c_rest, &fast2, &Blobs).unwrap();
        c_rest.apply(&gr2_rest);
        assert_eq!(c_toml.atlas.sprites, c_rest.atlas.sprites);
        assert_eq!(c_toml.atlas.pages, c_rest.atlas.pages);
        assert_eq!(c_toml.sprite_names, c_rest.sprite_names);
        // Metadata-only growth cache skips blit payloads.
        let (meta_g, _) = cache::read_growth_cache_metadata(&path1, 0xABCD, &SyncBlobs, |_| true).unwrap();
        assert!(meta_g.atlas.blits.is_empty());
        assert_eq!(meta_g.atlas.sprites, gr1_c.atlas.sprites);
        let _ = std::fs::remove_file(&path1);
    }

    #[test]
    fn unreadable_image_in_whole_and_addition_leaves_sheet_clear_with_matching_tables() {
        struct FlakyLoader;
        impl ImageLoader for FlakyLoader {
            fn load(&self, source: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                match source {
                    "bad.pcx" => Err("corrupt pcx header".into()),
                    "cancel.pcx" => Err(format!("aborted: {CANCELLED}")),
                    _ => Ok(vec![RgbaImage::from_fn(32, 16, |x, y| [x as u8, y as u8, 99, 255])]),
                }
            }
            fn sizes(&self, source: &str, _: &toml::Table) -> Result<Vec<(u32, u32)>, String> {
                match source {
                    "bad.pcx" => Err("corrupt pcx header (sizes)".into()),
                    "cancel.pcx" => Err(format!("aborted: {CANCELLED}")),
                    _ => Ok(vec![(32, 16)]),
                }
            }
        }
        let whole_toml = "[grid]\nlayout = \"orthogonal\"\nstep = [16, 16]\n\
            [images.good]\nsource = \"good.pcx\"\n\
            [images.bad]\nsource = \"bad.pcx\"\n\
            [sheets.a_good]\nimage = \"good\"\ncell = [16, 16]\n\
            [sheets.b_bad_grid]\nimage = \"bad\"\ncell = [12, 10]\ngrid = [2, 2]\n\
            [sheets.c_bad_only]\nimage = \"bad\"\ncell = [8, 8]\nonly = [1, 3]\n\
            [sheets.d_bad_single]\nimage = \"bad\"\ncell = [16, 16]\n\
            [font_sheets.e_bad_font]\nimage = \"bad\"\nglyphs = [[65, 0, 0, 8, 12, 0, 0], [66, 8, 0, 8, 12, 0, 0]]\n";
        let desc = Description::parse(whole_toml).unwrap();
        let (mut c_pix, mut g_pix) = desc.compile_growing_with_threads(&FlakyLoader, 256, true, 4).unwrap();
        let (mut c_lay, mut g_lay) = desc.compile_growing_with_threads(&FlakyLoader, 256, false, 4).unwrap();
        assert_eq!(c_pix.sprite_names, c_lay.sprite_names);
        assert_eq!(c_pix.atlas.sprites.len(), c_lay.atlas.sprites.len());
        assert_eq!(c_pix.unavailable, c_lay.unavailable);
        assert!(!c_pix.unavailable.is_empty());
        assert!(c_pix.set_available("a_good/0"));
        assert!(!c_pix.set_available("b_bad_grid/0"));
        assert!(!c_pix.set_available("c_bad_only/3"));
        assert!(!c_pix.set_available("d_bad_single/0"));
        assert!(!c_pix.set_available("e_bad_font/65"));

        // Addition with a bad image also succeeds and allows subsequent growths.
        let bad_add = "[images.bad2]\nsource = \"bad.pcx\"\n\
            [sheets.f_bad_add]\nimage = \"bad2\"\ncell = [10, 10]\ngrid = [3, 1]\n";
        let gr_pix = g_pix.grow_with_threads(&c_pix, bad_add, &FlakyLoader, 4).unwrap();
        let gr_lay = g_lay.grow_with_threads(&c_lay, bad_add, &FlakyLoader, 4).unwrap();
        assert_eq!(gr_pix.sprite_names, gr_lay.sprite_names);
        assert_eq!(gr_pix.unavailable, gr_lay.unavailable);
        c_pix.apply(&gr_pix);
        c_lay.apply(&gr_lay);
        assert_eq!(c_pix.sprite_names, c_lay.sprite_names);
        assert_eq!(c_pix.unavailable, c_lay.unavailable);

        let good_add = "[images.good2]\nsource = \"good.pcx\"\n\
            [sheets.g_good_add]\nimage = \"good2\"\ncell = [16, 16]\n";
        let gr2_pix = g_pix.grow_with_threads(&c_pix, good_add, &FlakyLoader, 1).unwrap();
        let gr2_lay = g_lay.grow_with_threads(&c_lay, good_add, &FlakyLoader, 1).unwrap();
        c_pix.apply(&gr2_pix);
        c_lay.apply(&gr2_lay);
        assert_eq!(c_pix.sprite_names, c_lay.sprite_names);
        assert!(c_pix.set_available("g_good_add/0"));
        assert!(c_lay.set_available("g_good_add/0"));

        // CANCELLED must still propagate as Err on both pixels=true and pixels=false.
        let cancel_toml = "[grid]\nlayout = \"orthogonal\"\nstep = [16, 16]\n\
            [images.x]\nsource = \"cancel.pcx\"\n[sheets.x]\nimage = \"x\"\ncell = [16, 16]\n";
        let cancel_desc = Description::parse(cancel_toml).unwrap();
        let e1 = cancel_desc.compile_growing_with_threads(&FlakyLoader, 256, true, 1).err().expect("must cancel");
        let e2 = cancel_desc.compile_growing_with_threads(&FlakyLoader, 256, false, 1).err().expect("must cancel");
        assert!(e1.to_string().contains(CANCELLED));
        assert!(e2.to_string().contains(CANCELLED));
    }

    #[test]
    fn max_threads_one_and_parallel_sizes_match_sequential() {
        struct SyncTestLoader;
        impl ImageLoader for SyncTestLoader {
            fn load(&self, source: &str, options: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                Blobs.load(source, options)
            }
            fn sizes(&self, _: &str, _: &toml::Table) -> Result<Vec<(u32, u32)>, String> {
                Ok(vec![(64, 36)])
            }
        }
        let text = "[grid]\nlayout = \"orthogonal\"\nstep = [16, 16]\n\
            [images.i0]\nsource = \"a0\"\n[images.i1]\nsource = \"a1\"\n[images.i2]\nsource = \"a2\"\n\
            [sheets.s0]\nimage = \"i0\"\ncell = [16, 12]\n\
            [sheets.s1]\nimage = \"i1\"\ncell = [16, 12]\n\
            [sheets.s2]\nimage = \"i2\"\ncell = [16, 12]\n";
        let desc = Description::parse(text).unwrap();
        let (c1, mut g1) = desc.compile_growing_with_threads(&SyncTestLoader, 256, true, 1).unwrap();
        let (c4, mut g4) = desc.compile_growing_with_threads(&SyncTestLoader, 256, true, 4).unwrap();
        assert_eq!(c1.atlas.sprites, c4.atlas.sprites);
        assert_eq!(c1.atlas.pages, c4.atlas.pages);
        assert_eq!(g1.state_hash(), g4.state_hash());

        let (l1, mut lg1) = desc.compile_growing_with_threads(&SyncTestLoader, 256, false, 1).unwrap();
        let (l4, mut lg4) = desc.compile_growing_with_threads(&SyncTestLoader, 256, false, 4).unwrap();
        assert_eq!(l1.sprite_names, l4.sprite_names);
        assert_eq!(l1.atlas.sprites, l4.atlas.sprites);
        assert_eq!(lg1.state_hash(), lg4.state_hash());

        let add = "[images.i3]\nsource = \"a3\"\n[images.i4]\nsource = \"a4\"\n\
            [sheets.s3]\nimage = \"i3\"\ncell = [16, 12]\n[sheets.s4]\nimage = \"i4\"\ncell = [16, 12]\n";
        let gr1 = g1.grow_with_threads(&c1, add, &SyncTestLoader, 1).unwrap();
        let gr4 = g4.grow_with_threads(&c4, add, &SyncTestLoader, 4).unwrap();
        assert_eq!(gr1.atlas.sprites, gr4.atlas.sprites);
        let lgr1 = lg1.grow_with_threads(&l1, add, &SyncTestLoader, 1).unwrap();
        let lgr4 = lg4.grow_with_threads(&l4, add, &SyncTestLoader, 4).unwrap();
        assert_eq!(lgr1.sprite_names, lgr4.sprite_names);
        assert_eq!(lgr1.atlas.sprites, lgr4.atlas.sprites);
    }

    #[test]
    fn table_codecs_roundtrip_compiled_and_growth_without_pixels() {
        let base_toml = "[grid]\nlayout = \"staggered\"\nstep = [32, 16]\n\
            [images.a]\nsource = \"a\"\n\
            [sheets.s]\nimage = \"a\"\ncell = [16, 12]\n\
            [[layers]]\nname = \"l\"\nsets = [\"s/*\", \"t/*\"]\n";
        let desc = Description::parse(base_toml).unwrap();
        let (orig_c, mut orig_g) = desc.compile_growing(&Blobs, 256, true).unwrap();
        let encoded = cache::encode_compiled_tables(&orig_c, &orig_g);
        let (mut dec_c, mut dec_g) = cache::decode_compiled_tables(&encoded, &Blobs).unwrap();
        assert!(!dec_g.pixels());
        assert!(dec_c.atlas.pages.is_empty() && dec_c.atlas.index_pages.is_empty());
        assert_eq!(dec_c.sprite_names, orig_c.sprite_names);
        assert_eq!(dec_c.atlas.sprites, orig_c.atlas.sprites);
        assert_eq!(dec_c.atlas.palettes, orig_c.atlas.palettes);
        assert_eq!(dec_g.state_hash(), orig_g.state_hash());

        let add = "[images.b]\nsource = \"b\"\n[sheets.t]\nimage = \"b\"\ncell = [16, 12]\n";
        struct SyncBlobs;
        impl ImageLoader for SyncBlobs {
            fn load(&self, s: &str, o: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                Blobs.load(s, o)
            }
        }
        let (gr, delta) = orig_g.grow_with_delta_threads(&orig_c, add, &SyncBlobs, 2).unwrap();
        assert!(!gr.atlas.blits.is_empty());
        let gr_no_pix = gr.without_pixels();
        assert!(gr_no_pix.atlas.blits.is_empty());
        assert_eq!(gr_no_pix.atlas.sprites, gr.atlas.sprites);
        assert_eq!(gr_no_pix.sprite_names, gr.sprite_names);

        let g_encoded = cache::encode_growth_tables(&gr, &delta);
        let (dec_gr, dec_delta) = cache::decode_growth_tables(&g_encoded, &SyncBlobs).unwrap();
        assert!(dec_gr.atlas.blits.is_empty());
        assert_eq!(dec_gr.atlas.sprites, gr.atlas.sprites);
        assert_eq!(dec_gr.sprite_names, gr.sprite_names);
        assert_eq!(dec_gr.sets, gr.sets);
        assert_eq!(dec_gr.layer_values, gr.layer_values);
        dec_g.apply_cached_delta(dec_delta);
        dec_c.apply(&dec_gr);
        assert_eq!(dec_g.state_hash(), orig_g.state_hash());
        assert!(dec_c.set("t/0").is_some());
    }

    #[test]
    fn compile_overlay_from_base_matches_full_compile_bit_for_bit_when_one_of_ten_files_changes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingLoader {
            override_file: Option<String>,
            override_seed: u8,
            rgba_loads: [AtomicUsize; 5],
            idx_loads: [AtomicUsize; 5],
        }
        impl CountingLoader {
            fn new(override_file: Option<String>, override_seed: u8) -> Self {
                Self {
                    override_file,
                    override_seed,
                    rgba_loads: std::array::from_fn(|_| AtomicUsize::new(0)),
                    idx_loads: std::array::from_fn(|_| AtomicUsize::new(0)),
                }
            }
            fn record(&self, source: &str) {
                if let Some(s) = source.strip_prefix("rgba_").and_then(|s| s.strip_suffix(".pcx")) {
                    if let Ok(i) = s.parse::<usize>() {
                        if i < 5 { self.rgba_loads[i].fetch_add(1, Ordering::Relaxed); }
                    }
                } else if let Some(s) = source.strip_prefix("idx_").and_then(|s| s.strip_suffix(".pcx")) {
                    if let Ok(i) = s.parse::<usize>() {
                        if i < 5 { self.idx_loads[i].fetch_add(1, Ordering::Relaxed); }
                    }
                }
            }
            fn count_rgba(&self, i: usize) -> usize { self.rgba_loads[i].load(Ordering::Relaxed) }
            fn count_idx(&self, i: usize) -> usize { self.idx_loads[i].load(Ordering::Relaxed) }
        }
        impl ImageLoader for CountingLoader {
            fn identity(&self, source: &str, options: &toml::Table) -> String {
                let tag = if self.override_file.as_deref() == Some(source) { self.override_seed } else { 0 };
                format!("{source}:v{tag}:{options:?}")
            }
            fn load(&self, source: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                self.record(source);
                let seed = source.bytes().fold(0u8, |a, b| a.wrapping_add(b))
                    .wrapping_add(if self.override_file.as_deref() == Some(source) { self.override_seed } else { 0 });
                Ok(vec![RgbaImage::from_fn(32, 16, |x, y| {
                    if x == 0 || y == 0 { [0; 4] } else { [seed.wrapping_add(x as u8), (y * 13) as u8, 170, 255] }
                })])
            }
            fn indexed(&self, source: &str, _: &toml::Table) -> Result<Option<Vec<IndexedFrame>>, String> {
                if !source.starts_with("idx_") {
                    return Ok(None);
                }
                self.record(source);
                let seed = source.bytes().fold(0u8, |a, b| a.wrapping_add(b))
                    .wrapping_add(if self.override_file.as_deref() == Some(source) { self.override_seed } else { 0 });
                let mut pal = vec![[0u8; 4]; 256];
                for i in 1..255 {
                    pal[i] = [i as u8, seed.wrapping_add(i as u8), 220, 255];
                }
                let pixels = IndexImage::from_fn(32, 16, |x, y| {
                    if x == 0 || y == 0 { 255 } else { ((x + y + u32::from(seed)) % 200 + 1) as u8 }
                });
                Ok(Some(vec![IndexedFrame { pixels, palette: pal }]))
            }
            fn indexed_palettes(&self, source: &str, options: &toml::Table) -> Result<Option<Vec<Vec<[u8; 4]>>>, String> {
                Ok(self.indexed(source, options)?.map(|v| v.into_iter().map(|f| f.palette).collect()))
            }
        }

        // 10 files: 5 RGBA + 5 indexed + 1 alias + 1 font_sheet.
        let mut toml = String::from("[grid]\nlayout = \"orthogonal\"\nstep = [16, 16]\n");
        for i in 0..5 {
            toml.push_str(&format!("[images.r{i}]\nsource = \"rgba_{i}.pcx\"\n[sheets.r{i}]\nimage = \"r{i}\"\ncell = [16, 16]\n"));
        }
        for i in 0..5 {
            toml.push_str(&format!("[images.x{i}]\nsource = \"idx_{i}.pcx\"\n[sheets.x{i}]\nimage = \"x{i}\"\ncell = [16, 16]\n"));
        }
        toml.push_str("[sheets.alias_r0]\nsprite = \"r0/0\"\norigin = [2, 2]\ncell = [8, 8]\ngrid = [1, 1]\n");
        toml.push_str("[font_sheets.fs0]\nimage = \"r1\"\nglyphs = [[65, 0, 0, 8, 8, 0, 0]]\n");
        toml.push_str("[[layers]]\nname = \"l\"\nsets = [\"r0/*\", \"x2/*\"]\n");
        let desc = Description::parse(&toml).unwrap();

        let base_loader = CountingLoader::new(None, 0);
        let (base_c, base_g) = desc.compile_growing_with_threads(&base_loader, 256, true, 4).unwrap();

        // Also roundtrip base through RDCACHE2 v4 so we verify cached bases support overlay reuse too!
        let cache_path = std::env::temp_dir().join(format!("render-desc-v4-overlay-{}.bin", std::process::id()));
        cache::write_cache(&cache_path, 0xBEEF, &base_c, &base_g).unwrap();
        let (restored_base_c, restored_base_g) = cache::read_cache(&cache_path, 0xBEEF, &base_loader).unwrap();
        let _ = std::fs::remove_file(&cache_path);
        assert_eq!(restored_base_c.atlas.pages, base_c.atlas.pages);
        assert_eq!(restored_base_c.atlas.index_pages, base_c.atlas.index_pages);

        // Now change ONLY 1 of the 10 files (`idx_2.pcx`).
        let mod_loader = CountingLoader::new(Some("idx_2.pcx".into()), 77);
        let ov = desc.compile_overlay_from_base(&restored_base_c, &restored_base_g, &mod_loader, 256, 4).unwrap();
        // Zero re-decodes of the 9 unchanged files!
        for i in 0..5 {
            assert_eq!(mod_loader.count_rgba(i), 0, "rgba_{i}.pcx should not re-decode");
            if i != 2 {
                assert_eq!(mod_loader.count_idx(i), 0, "idx_{i}.pcx should not re-decode");
            }
        }
        assert!(mod_loader.count_idx(2) >= 1);
        // Overlay blits target ONLY pages >= base_pages / base_index_pages.
        for b in &ov.overlay.blits {
            match b.pixels {
                tile_render::BlitPixels::Rgba(_) => assert!(b.page >= ov.overlay.base_pages),
                tile_render::BlitPixels::Index(_) => assert!(b.page >= ov.overlay.base_index_pages),
            }
        }
        // Materialized overlay matches fresh full compile pixel-for-pixel across every sprite!
        let mat = ov.materialize_whole(&restored_base_c).unwrap();
        let fresh = desc.compile_with_threads(&mod_loader, 256, 4).unwrap();
        assert_eq!(mat.sprite_names, fresh.sprite_names);
        assert_eq!(mat.atlas.sprites.len(), fresh.atlas.sprites.len());
        let mut w_mat = mat.world(4, 4, false, false);
        let mut w_fresh = fresh.world(4, 4, false, false);
        for (idx, name) in mat.sprite_names.iter().enumerate() {
            let x = (idx as i32 % 8) * 18;
            let y = (idx as i32 / 8) * 18;
            let s_mat = mat.set(name).unwrap().0;
            let s_fresh = fresh.set(name).unwrap().0;
            w_mat.free.push(tile_render::PlacedSprite::new(s_mat, x, y));
            w_fresh.free.push(tile_render::PlacedSprite::new(s_fresh, x, y));
        }
        let cam = tile_render::Camera::new((160, 128));
        let img_mat = tile_render::reference::render(&w_mat, &mat.atlas, &cam, 0, [5, 7, 9, 255]);
        let img_fresh = tile_render::reference::render(&w_fresh, &fresh.atlas, &cam, 0, [5, 7, 9, 255]);
        assert_eq!(img_mat, img_fresh, "materialized overlay must match fresh full compile pixel-for-pixel");
    }

    #[test]
    fn sampling_subpixel_dual_mask_and_palette_image_alias_and_fast_wire_v2_roundtrip() {
        struct DualAndIndexedLoader;
        impl ImageLoader for DualAndIndexedLoader {
            fn load(&self, source: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                match source {
                    "dual.rgba" => Ok(vec![RgbaImage::from_fn(16, 16, |x, y| {
                        // Top 8 rows = dark mask, bottom 8 rows = light mask.
                        let in_glyph = x >= 2 && x < 14 && (y % 8) >= 1 && (y % 8) < 7;
                        if in_glyph { [200, 150, 100, 255] } else { [0, 0, 0, 255] }
                    })]),
                    _ => Ok(vec![RgbaImage::from_fn(32, 32, |x, y| [x as u8, y as u8, 50, 255])]),
                }
            }
            fn indexed(&self, source: &str, options: &toml::Table) -> Result<Option<Vec<IndexedFrame>>, String> {
                if source != "ui.pcx" {
                    return Ok(None);
                }
                let keyed = options.get("keyed").and_then(toml::Value::as_bool).unwrap_or(false);
                let mut pal = vec![[0u8; 4]; 256];
                for i in 0..256 {
                    pal[i] = if keyed && i == 255 { [0, 0, 0, 0] } else { [i as u8, (255 - i) as u8, 80, 255] };
                }
                let pixels = IndexImage::from_fn(32, 32, |x, y| if x == 0 || y == 0 { 255 } else { ((x + y) % 250) as u8 });
                Ok(Some(vec![IndexedFrame { pixels, palette: pal }]))
            }
            fn indexed_palettes(&self, source: &str, options: &toml::Table) -> Result<Option<Vec<Vec<[u8; 4]>>>, String> {
                Ok(self.indexed(source, options)?.map(|v| v.into_iter().map(|f| f.palette).collect()))
            }
        }
        let toml = "largest = 64\n[grid]\nlayout = \"staggered\"\nstep = [32, 16]\n\
            [loader]\nfoo = 1\n\
            [blank_loader]\ntransparent = [255]\n\
            [images.dual]\nsource = \"dual.rgba\"\n\
            [images.ui_o]\nsource = \"ui.pcx\"\nkeyed = false\n\
            [images.ui_k]\nsource = \"ui.pcx\"\nkeyed = true\n\
            [sheets.dual_s]\nimage = \"dual\"\ncell = [16, 8]\ngrid = [1, 1]\nsampling = \"subpixel_dual_mask\"\n\
            [sheets.ui_base]\nimage = \"ui_o\"\norigin = [0, 0]\ncell = [32, 32]\ngrid = [1, 1]\n\
            [sheets.ui_keyed_crop]\nsprite = \"ui_base/0\"\npalette_image = \"ui_k\"\norigin = [0, 0]\ncell = [16, 16]\ngrid = [1, 1]\n\
            [font_sheets.dual_f]\nimage = \"dual\"\nsampling = \"subpixel_dual_mask\"\nglyphs = [[65, 0, 0, 16, 8, 0, -6]]\n\
            [[layers]]\nname = \"main\"\nsets = [\"ui_base/*\"]\n";
        let desc = Description::parse(toml).unwrap();
        let fast = desc.encode_fast();
        assert!(fast.starts_with(fast_wire::FAST_DESCRIPTION_MAGIC));
        let reparsed = Description::parse(&fast).unwrap();
        let c1 = desc.compile(&DualAndIndexedLoader, 256).unwrap();
        let c2 = reparsed.compile(&DualAndIndexedLoader, 256).unwrap();
        assert_eq!(c1.sprite_names, c2.sprite_names);
        assert_eq!(c1.atlas.sprites, c2.atlas.sprites);
        assert_eq!(c1.atlas.palettes, c2.atlas.palettes);
        assert_eq!(c1.atlas.pages, c2.atlas.pages);
        assert_eq!(c1.atlas.index_pages, c2.atlas.index_pages);

        // Check Sampling::SubpixelDualMask descriptor properties.
        let ds = c1.atlas.sprites[c1.sprite("dual_s/0").unwrap().0 as usize];
        assert_eq!(ds.sampling, tile_render_shared::SAMPLING_SUBPIXEL_DUAL_MASK);
        assert_eq!((ds.width, ds.height), (16, 8));
        assert_eq!(tile_render_shared::subpixel_dual_mask_offset(&ds), (0, 8));
        let df = c1.atlas.sprites[c1.sprite("dual_f/65").unwrap().0 as usize];
        assert_eq!(df.sampling, tile_render_shared::SAMPLING_SUBPIXEL_DUAL_MASK);
        assert_eq!((df.width, df.height), (16, 8));
        assert_eq!(tile_render_shared::subpixel_dual_mask_offset(&df), (0, 8));

        // Check palette_image indexed alias shares the EXACT same texel placement with a distinct palette row.
        let base_s = c1.atlas.sprites[c1.sprite("ui_base/0").unwrap().0 as usize];
        let alias_s = c1.atlas.sprites[c1.sprite("ui_keyed_crop/0").unwrap().0 as usize];
        assert_eq!((base_s.page, base_s.atlas_x, base_s.atlas_y), (alias_s.page, alias_s.atlas_x, alias_s.atlas_y));
        assert_ne!(base_s.palette, alias_s.palette);
        assert_ne!(alias_s.palette, 0);
        // Keyed crop trimmed row 0 / col 0 (index 255 is transparent in keyed palette), opaque base did not.
        assert_eq!((alias_s.blank & 0x7F, (alias_s.blank >> 8) & 0x7F), (1, 1));
        assert_eq!(alias_s.blank & tile_render_shared::BLANK_OPAQUE, 0);
        assert_eq!((base_s.blank & 0x7F, (base_s.blank >> 8) & 0x7F), (0, 0));
        assert_ne!(base_s.blank & tile_render_shared::BLANK_OPAQUE, 0);
    }

    #[test]
    fn without_pixels_and_growth_apply_share_base_arc_tables_and_preserve_lookups() {
        struct FlatLoader;
        impl ImageLoader for FlatLoader {
            fn load(&self, _: &str, _: &toml::Table) -> Result<Vec<RgbaImage>, String> {
                Ok(vec![RgbaImage::from_fn(32, 32, |_, _| [200, 120, 40, 255])])
            }
        }
        let base_toml = "grid = { layout = 'orthogonal', step = [8, 8] }\n\
            [images.a]\nsource = 'a'\n\
            [sheets.base]\nimage = 'a'\ncell = [8, 8]\ngrid = [4, 4]\n\
            [[layers]]\nname = 'ground'\nsets = ['base/*', 'extra/*']\n";
        let (base, mut growing) = Description::parse(base_toml).unwrap().compile_growing(&FlatLoader, 256, true).unwrap();
        let copy = base.without_pixels();
        assert!(base.shares_tables_with(&copy));
        assert!(copy.atlas.pages.is_empty());
        assert_eq!(base.sprite_names, copy.sprite_names);
        for name in &base.sprite_names {
            assert_eq!(base.sprite(name), copy.sprite(name));
            assert_eq!(base.set(name), copy.set(name));
        }

        // Apply multiple growths to `copy` while `base` stays pinned: base Arc chunks stay shared!
        let mut grown = copy.without_pixels();
        let mut fresh = base.without_pixels();
        for step in 0..20usize {
            let add = format!(
                "[images.i{step}]\nsource = 'i{step}'\n\
                 [sheets.extra{step}]\nimage = 'i{step}'\ncell = [8, 8]\ngrid = [2, 1]\n\
                 [sets.'base/0']\nframes = ['extra{step}/0']\n"
            );
            let growth = growing.grow(&fresh, &add, &FlatLoader).unwrap();
            grown.apply(&growth);
            fresh.apply(&growth);
            assert!(base.shares_tables_with(&grown), "step {step}: base Arc tables must stay shared");
        }
        assert_eq!(grown.sprite_names.len(), base.sprite_names.len() + 40);
        assert_eq!(base.sprite_names.len(), 16);
        assert!(grown.sprite_names.starts_with(&base.sprite_names));
        // Overridden set reflects latest growth in `grown` while `base` stays untouched.
        assert_ne!(grown.set("base/0"), base.set("base/0"));
        assert_eq!(grown.set("base/0"), fresh.set("base/0"));
        let prefixed_grown: Vec<_> = grown.sets_with_prefix("base/").collect();
        let prefixed_fresh: Vec<_> = fresh.sets_with_prefix("base/").collect();
        assert_eq!(prefixed_grown, prefixed_fresh);
        // Cache metadata encode/decode round-trip preserves multi-layer `Compiled` tables.
        let encoded = cache::encode_compiled_tables(&grown, &growing);
        let (decoded, _) = cache::decode_compiled_tables(&encoded, &FlatLoader).expect("decode tables");
        assert_eq!(decoded.sprite_names, grown.sprite_names);
        assert_eq!(decoded.set("base/0"), grown.set("base/0"));
        assert_eq!(decoded.value("ground", "base/1"), grown.value("ground", "base/1"));
        assert_eq!(decoded.sets_with_prefix("").collect::<Vec<_>>(), grown.sets_with_prefix("").collect::<Vec<_>>());
    }
}
