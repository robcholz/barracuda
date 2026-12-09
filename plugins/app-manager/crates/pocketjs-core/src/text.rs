//! Font atlas registry + text measurement + inline-run layout.
//!
//! Parses font-atlas blobs (spec.ts "FONT ATLAS binary format", constants in
//! spec::font_atlas) into a MAX_FONT_SLOTS registry. cmap lookups binary
//! search (entries are sorted ascending by codepoint); a miss resolves to
//! gid 0 (the tofu box) and bumps the per-core miss counter.
//!
//! v1 line model (documented limitation): NO automatic word wrap — a run
//! breaks only on explicit '\n'. Measurement is the max line width (sum of
//! advances + tracking per glyph) by lines x line height.
//!
//! Soft wrap (opt-in, `Ui::set_soft_wrap`): layout also breaks a run into
//! rows that fit the width its box is given, by the greedy rules of
//! `Fonts::wrap_text`, and paint draws the rows layout chose (`soft_wrap`).

use alloc::{rc::Rc, vec::Vec};
use core::{
    cell::Cell,
    ops::{Deref, Range},
};

use crate::spec;

#[inline]
fn rd_u16(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(off)?, *b.get(off + 1)?]))
}

#[inline]
fn rd_u32(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *b.get(off)?,
        *b.get(off + 1)?,
        *b.get(off + 2)?,
        *b.get(off + 3)?,
    ]))
}

/// One cmap entry (sorted ascending by codepoint in the blob).
#[derive(Clone, Copy, Debug)]
pub struct CmapEntry {
    pub codepoint: u32,
    pub gid: u16,
    /// Logical px advance; independent of atlas raster density.
    pub advance: u8,
    /// Left-side-bearing shift (cmap byte +7): logical px the outline was shifted
    /// RIGHT at bake so negative-LSB ink stays inside the cell. The cell is
    /// placed at penX - xoff when drawing.
    pub xoff: u8,
}

/// Font-atlas bytes that every UI core drawing with them shares.
pub type SharedBytes = Rc<dyn AsRef<[u8]>>;

/// An atlas's coverage cells: its own copy, or a range of a shared blob that
/// is copied only when streaming rewrites the cells.
#[derive(Default)]
pub struct Bitmap {
    owned: Vec<u8>,
    shared: Option<(SharedBytes, Range<usize>)>,
}

impl Bitmap {
    fn shared(bytes: SharedBytes, range: Range<usize>) -> Self {
        Self {
            owned: Vec::new(),
            shared: Some((bytes, range)),
        }
    }

    /// The cells to rewrite, copied out of a shared blob first.
    pub fn to_mut(&mut self) -> &mut Vec<u8> {
        if let Some((bytes, range)) = self.shared.take() {
            self.owned = AsRef::<[u8]>::as_ref(&*bytes)[range].to_vec();
        }
        &mut self.owned
    }
}

impl From<Vec<u8>> for Bitmap {
    fn from(owned: Vec<u8>) -> Self {
        Self {
            owned,
            shared: None,
        }
    }
}

impl Deref for Bitmap {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.shared {
            Some((bytes, range)) => &AsRef::<[u8]>::as_ref(&**bytes)[range.clone()],
            None => &self.owned,
        }
    }
}

/// One parsed font atlas (a (family-weight, px) bake bound to a slot).
pub struct Atlas {
    /// Logical cell dimensions. Coverage dimensions are these times
    /// `raster_density`.
    pub cell_w: u32,
    pub cell_h: u32,
    pub(crate) texture_cell_w: u32,
    /// Logical px from cell top to the baseline.
    pub baseline: u32,
    /// Default logical line advance in px.
    pub line_height: u32,
    /// Raster samples per logical pixel (v2 atlases resolve to 1).
    pub raster_density: u8,
    pub slot: u8,
    pub flags: u8,
    pub glyph_count: u16,
    pub(crate) cmap: Vec<CmapEntry>,
    pub(crate) stream: Option<crate::font_stream::Stream>,
    /// Coverage cells: glyphCount x (cellH*density) x (cellW*density)
    /// alpha bytes, left-to-right.
    pub bitmap: Bitmap,
}

impl Atlas {
    /// Parse a font-atlas blob (copies the bytes it keeps). `None` on bad
    /// magic/version/slot or truncation.
    pub fn parse(bytes: &[u8]) -> Option<Atlas> {
        let (mut atlas, range) = Self::parse_layout(bytes)?;
        atlas.bitmap = bytes[range].to_vec().into();
        Some(atlas)
    }

    /// Parse a shared font-atlas blob, drawing from its bytes in place.
    pub fn parse_shared(bytes: SharedBytes) -> Option<Atlas> {
        let (mut atlas, range) = Self::parse_layout(AsRef::<[u8]>::as_ref(&*bytes))?;
        atlas.bitmap = Bitmap::shared(bytes, range);
        Some(atlas)
    }

    /// The atlas without its cells, and where the cells are in `bytes`.
    fn parse_layout(bytes: &[u8]) -> Option<(Atlas, Range<usize>)> {
        use spec::font_atlas as fa;
        if rd_u32(bytes, 0)? != fa::MAGIC {
            return None;
        }
        let version = rd_u16(bytes, 4)?;
        // Atlas v2 used bytes 14..15 as reserved and had one coverage sample
        // per logical pixel. Keep loading it so old packs remain usable.
        let raster_density = if version == 2 {
            1
        } else if version == fa::VERSION {
            let density = *bytes.get(14)?;
            if density == 0 {
                return None;
            }
            density
        } else {
            return None;
        };
        let glyph_count = rd_u16(bytes, 6)?;
        let cell_w = *bytes.get(8)? as u32;
        let cell_h = *bytes.get(9)? as u32;
        let baseline = *bytes.get(10)? as u32;
        let line_height = *bytes.get(11)? as u32;
        let slot = *bytes.get(12)?;
        let flags = *bytes.get(13)?;
        if slot as usize >= spec::MAX_FONT_SLOTS || glyph_count == 0 || cell_w == 0 || cell_h == 0 {
            return None;
        }
        let cmap_off = fa::HEADER_SIZE;
        let bitmap_off = (glyph_count as usize)
            .checked_mul(fa::CMAP_ENTRY_SIZE)?
            .checked_add(cmap_off)?;
        let coverage_w = (cell_w as usize).checked_mul(raster_density as usize)?;
        let coverage_h = (cell_h as usize).checked_mul(raster_density as usize)?;
        let bitmap_len = (glyph_count as usize)
            .checked_mul(coverage_h)?
            .checked_mul(coverage_w)?;
        let bitmap_end = bitmap_off.checked_add(bitmap_len)?;
        if bytes.len() < bitmap_end {
            return None;
        }
        let mut cmap = Vec::with_capacity(glyph_count as usize);
        for i in 0..glyph_count as usize {
            let o = cmap_off + i * fa::CMAP_ENTRY_SIZE;
            let gid = rd_u16(bytes, o + 4)?;
            if gid >= glyph_count {
                return None;
            }
            cmap.push(CmapEntry {
                codepoint: rd_u32(bytes, o)?,
                gid,
                advance: *bytes.get(o + 6)?,
                xoff: *bytes.get(o + 7)?,
            });
        }
        let atlas = Atlas {
            cell_w,
            cell_h,
            baseline,
            line_height,
            raster_density,
            slot,
            flags,
            glyph_count,
            cmap,
            stream: None,
            texture_cell_w: cell_w,
            bitmap: Bitmap::default(),
        };
        Some((atlas, bitmap_off..bitmap_end))
    }

    /// GPU cells omit transparent right-hand archive padding. Source coverage
    /// retains its fixed row stride; this width includes every resident ink pixel.
    pub fn texture_coverage_width(&self) -> u32 {
        self.texture_cell_w * self.raster_density as u32
    }

    /// Binary-search the cmap. `None` = unmapped codepoint (caller decides
    /// whether that bumps the miss counter).
    pub fn lookup(&self, codepoint: u32) -> Option<(u16, u8)> {
        self.lookup_entry(codepoint).map(|e| (e.gid, e.advance))
    }

    /// Full cmap entry for a codepoint (gid + advance + xoff).
    pub fn lookup_entry(&self, codepoint: u32) -> Option<&CmapEntry> {
        self.cmap
            .binary_search_by(|e| e.codepoint.cmp(&codepoint))
            .ok()
            .map(|i| &self.cmap[i])
    }

    #[inline]
    pub fn bytes_per_row(&self) -> usize {
        self.coverage_width() as usize
    }

    #[inline]
    pub fn coverage_width(&self) -> u32 {
        self.cell_w * self.raster_density as u32
    }

    #[inline]
    pub fn coverage_height(&self) -> u32 {
        self.cell_h * self.raster_density as u32
    }

    /// The density-scaled coverage bytes of one glyph (top row first).
    pub fn glyph_rows(&self, gid: u16) -> &[u8] {
        let per_glyph = self.coverage_height() as usize * self.bytes_per_row();
        let start = gid as usize * per_glyph;
        &self.bitmap[start..start + per_glyph]
    }

    /// Average one logical pixel's density×density coverage samples. This is
    /// the reference reduction for logical-resolution software/CPU fallback
    /// renderers; density 1 returns the original byte exactly.
    pub fn logical_coverage(&self, gid: u16, x: u32, y: u32) -> u8 {
        if gid >= self.glyph_count || x >= self.cell_w || y >= self.cell_h {
            return 0;
        }
        let density = self.raster_density as usize;
        let rows = self.glyph_rows(gid);
        let bpr = self.bytes_per_row();
        let x0 = x as usize * density;
        let y0 = y as usize * density;
        let mut sum = 0u32;
        for sample_y in 0..density {
            let row = (y0 + sample_y) * bpr;
            for sample_x in 0..density {
                sum += rows[row + x0 + sample_x] as u32;
            }
        }
        let samples = (density * density) as u32;
        ((sum + samples / 2) / samples) as u8
    }
}

/// A placed glyph from inline-run layout: cell top-left relative to the box
/// origin.
#[derive(Clone, Copy, Debug)]
pub struct GlyphPos {
    pub gid: u16,
    pub codepoint: u32,
    pub x: f32,
    pub y: f32,
}

/// A host-installed native text measurer: `(text, slot, tracking,
/// line_h_override) -> (max line width, total height)` in logical px, with the
/// same `'\n'`-only line-break contract as [`Fonts::measure_run`]
/// (`line_h_override` NAN = the measurer's default for the slot). Installed by
/// native-text backends (docs/BACKENDS.md) through `Ui::set_text_measure`
/// before the guest mounts; fixed-function hosts never install one.
pub type MeasureFn = alloc::boxed::Box<dyn Fn(&str, u8, f32, f32) -> (f32, f32)>;

/// A host-installed native line wrapper: `(text, slot, max_w) -> soft-break
/// columns` (ascending, in UTF-16 code units — the guest slices JS strings
/// with them). Installed by native-text backends through `Ui::set_text_wrap`
/// next to the measurer, so break positions and measured advances always
/// come from the same provider; without one, `wrap_text` computes greedy
/// breaks over whatever provider `measure_run` resolves to.
pub type WrapFn = alloc::boxed::Box<dyn Fn(&str, u8, f32) -> alloc::vec::Vec<u32>>;

/// The per-core atlas registry.
pub struct Fonts {
    slots: [Option<Atlas>; spec::MAX_FONT_SLOTS],
    /// cmap-miss counter (Cell: measurement is `&self` per the pinned `Ui`
    /// signature but a miss must still count).
    pub misses: Cell<u32>,
    /// Native measurer; when present, tracking-0 runs measure through it
    /// (and draw.rs emits TEXT_RUN instead of GLYPH_RUN for them). Tracked
    /// runs keep the baked path on BOTH sides so a node's measured metrics
    /// always match its painted glyphs.
    native: Option<MeasureFn>,
    /// Native line wrapper (OP wrapText); absent = greedy over `measure_run`.
    wrap_native: Option<WrapFn>,
    /// Layout wraps text to its box (`Ui::set_soft_wrap`).
    pub soft_wrap: bool,
}

impl Default for Fonts {
    fn default() -> Self {
        Self::new()
    }
}

impl Fonts {
    pub(crate) fn merge_atlases(&mut self, staged: &mut Fonts) {
        for (destination, source) in self.slots.iter_mut().zip(staged.slots.iter_mut()) {
            if source.is_some() {
                *destination = source.take();
            }
        }
    }

    pub fn new() -> Fonts {
        Fonts {
            slots: Default::default(),
            misses: Cell::new(0),
            native: None,
            wrap_native: None,
            soft_wrap: false,
        }
    }

    /// Install (or clear) the native measurer. Callers relayout afterwards —
    /// every text leaf's metrics change provider.
    pub fn set_native_measure(&mut self, f: Option<MeasureFn>) {
        self.native = f;
    }

    /// Install (or clear) the native line wrapper (OP wrapText).
    pub fn set_native_wrap(&mut self, f: Option<WrapFn>) {
        self.wrap_native = f;
    }

    /// True when a native measurer is installed.
    #[inline]
    pub fn native_active(&self) -> bool {
        self.native.is_some()
    }

    /// Parse + register an atlas at the slot in its header.
    pub fn load(&mut self, bytes: &[u8]) -> bool {
        Atlas::parse(bytes).map(|a| self.register(a)).is_some()
    }

    /// Register a shared atlas at `slot`, or at the slot in its header; the
    /// registered slot, `None` on a bad blob or slot.
    pub fn load_shared(&mut self, bytes: SharedBytes, slot: Option<u8>) -> Option<u8> {
        let mut atlas = Atlas::parse_shared(bytes)?;
        if let Some(slot) = slot {
            if slot as usize >= spec::MAX_FONT_SLOTS {
                return None;
            }
            atlas.slot = slot;
        }
        Some(self.register(atlas))
    }

    fn register(&mut self, atlas: Atlas) -> u8 {
        let slot = atlas.slot;
        self.slots[slot as usize] = Some(atlas);
        slot
    }

    #[inline]
    pub fn atlas(&self, slot: u8) -> Option<&Atlas> {
        self.slots.get(slot as usize)?.as_ref()
    }

    pub(crate) fn atlas_mut(&mut self, slot: u8) -> Option<&mut Atlas> {
        self.slots.get_mut(slot as usize)?.as_mut()
    }

    /// (gid, advance, xoff) for a codepoint; a miss resolves to gid 0 (tofu,
    /// cell width advance) and bumps the miss counter.
    fn glyph(&self, atlas: &Atlas, cp: u32) -> (u16, f32, f32) {
        match atlas.lookup_entry(cp) {
            Some(e) => (e.gid, e.advance as f32, e.xoff as f32),
            None => {
                self.misses.set(self.misses.get().wrapping_add(1));
                (
                    0,
                    atlas
                        .stream
                        .as_ref()
                        .map_or(atlas.cell_w as f32, |s| s.advance as f32),
                    0.0,
                )
            }
        }
    }

    /// Measure a run: (max line width, line count x line height). Empty text
    /// or an unregistered slot measures (0, 0). With a native measurer
    /// installed, tracking-0 runs route to it — the auto-gate the JS-facing
    /// `measureText` op uses. Layout does NOT call this: it picks a provider
    /// per node and records it (`measure_run_provider`; layout.rs build()).
    pub fn measure_run(
        &self,
        text: &str,
        slot: u8,
        tracking: f32,
        line_h_override: f32,
    ) -> (f32, f32) {
        self.measure_run_provider(
            self.native.is_some() && tracking == 0.0,
            text,
            slot,
            tracking,
            line_h_override,
        )
    }

    /// Measure with an EXPLICIT provider choice. `native: true` requires an
    /// installed measurer (falls back to the atlas without one); layout
    /// records the choice on the node so paint always uses the provider
    /// that sized the box (docs/BACKENDS.md).
    pub fn measure_run_provider(
        &self,
        native: bool,
        text: &str,
        slot: u8,
        tracking: f32,
        line_h_override: f32,
    ) -> (f32, f32) {
        if text.is_empty() {
            return (0.0, 0.0);
        }
        if native {
            if let Some(f) = &self.native {
                return f(text, slot, tracking, line_h_override);
            }
        }
        let Some(atlas) = self.atlas(slot) else {
            return (0.0, 0.0);
        };
        let lh = if line_h_override.is_nan() {
            atlas.line_height as f32
        } else {
            line_h_override
        };
        let mut max_w = 0.0f32;
        let mut line_w = 0.0f32;
        let mut lines = 1u32;
        for ch in text.chars() {
            if ch == '\n' {
                max_w = max_w.max(line_w);
                line_w = 0.0;
                lines += 1;
                continue;
            }
            let (_, adv, _) = self.glyph(atlas, ch as u32);
            line_w += adv + tracking;
        }
        max_w = max_w.max(line_w);
        (max_w, lines as f32 * lh)
    }

    /// Soft-wrap break columns for ONE line of text under `max_w` px
    /// (ascending, UTF-16 code units; empty = the line fits). With a native
    /// wrapper installed it decides; otherwise greedy word wrap over
    /// whatever provider `measure_run` resolves to (atlas advances, or the
    /// native measurer for tracking-0 native apps) — break positions always
    /// derive from the metrics that size and paint the text.
    ///
    /// Greedy rules (pinned by the JS-fallback parity test): break BEFORE
    /// the word that overflows; space runs never break — they hang past
    /// `max_w` on the row they follow (classic Notepad); a word wider than a
    /// whole row splits at character level.
    pub fn wrap_text(&self, text: &str, slot: u8, max_w: f32) -> Vec<u32> {
        if let Some(f) = &self.wrap_native {
            return f(text, slot, max_w);
        }
        self.wrap_greedy(text, slot, max_w)
    }

    fn wrap_greedy(&self, text: &str, slot: u8, max_w: f32) -> Vec<u32> {
        let mut breaks = Vec::new();
        if text.is_empty() || max_w.is_nan() || max_w <= 0.0 {
            return breaks;
        }
        let width = |a: usize, b: usize| self.measure_run(&text[a..b], slot, 0.0, f32::NAN).0;
        if width(0, text.len()) <= max_w {
            return breaks;
        }
        // Per-char byte offsets + running UTF-16 columns (the guest slices
        // JS strings, whose indices are UTF-16 code units).
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let n = chars.len();
        let mut u16_at = Vec::with_capacity(n + 1);
        let mut acc = 0u32;
        for &(_, c) in &chars {
            u16_at.push(acc);
            acc += c.len_utf16() as u32;
        }
        u16_at.push(acc);
        let byte_at = |ci: usize| if ci < n { chars[ci].0 } else { text.len() };
        let w = |a: usize, b: usize| width(byte_at(a), byte_at(b));

        let mut seg_from = 0usize; // char index of the current visual row start
        let mut x = 0f32; // committed row width (hanging spaces included)
        let mut i = 0usize;
        while i < n {
            if chars[i].1 == ' ' {
                let mut j = i;
                while j < n && chars[j].1 == ' ' {
                    j += 1;
                }
                x += w(i, j);
                i = j;
                continue;
            }
            let mut j = i;
            while j < n && chars[j].1 != ' ' {
                j += 1;
            }
            let word_w = w(i, j);
            if i > seg_from && x + word_w > max_w {
                breaks.push(u16_at[i]);
                seg_from = i;
                x = 0.0;
            }
            if word_w > max_w {
                // A word wider than a whole row: hard character chunks.
                let mut cw = 0f32;
                for k in i..j {
                    let ch_w = w(k, k + 1);
                    if k > seg_from && cw + ch_w > max_w {
                        breaks.push(u16_at[k]);
                        seg_from = k;
                        cw = 0.0;
                    }
                    cw += ch_w;
                }
                x = cw;
                i = j;
                continue;
            }
            x += word_w;
            i = j;
        }
        breaks
    }

    /// Inline-run layout: place every glyph (cell top-left, relative to the
    /// box origin) honoring text-align within `box_w` and per-line vertical
    /// centering of the glyph cell inside the line box.
    pub fn layout_run(
        &self,
        text: &str,
        slot: u8,
        tracking: f32,
        line_h_override: f32,
        align: u8,
        box_w: f32,
        out: &mut Vec<GlyphPos>,
    ) {
        let Some(atlas) = self.atlas(slot) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let lh = if line_h_override.is_nan() {
            atlas.line_height as f32
        } else {
            line_h_override
        };
        let cell_h = atlas.cell_h as f32;
        let mut line_top = 0.0f32;
        for line in text.split('\n') {
            // Single glyph pass per line (so cmap misses count once): place
            // at pen-from-0, then shift the whole line by the align offset.
            let line_start = out.len();
            let mut pen = 0.0f32;
            let y = line_top + (lh - cell_h) * 0.5;
            for ch in line.chars() {
                let (gid, adv, xoff) = self.glyph(atlas, ch as u32);
                // The cell holds the outline shifted right by xoff (negative
                // LSB accents) — place it at pen - xoff so ink lands at pen.
                out.push(GlyphPos {
                    gid,
                    codepoint: ch as u32,
                    x: pen - xoff,
                    y,
                });
                pen += adv + tracking;
            }
            let offset = match align {
                a if a == spec::TextAlign::Center as u8 => (box_w - pen) * 0.5,
                a if a == spec::TextAlign::Right as u8 => box_w - pen,
                _ => 0.0,
            };
            if offset != 0.0 {
                for g in &mut out[line_start..] {
                    g.x += offset;
                }
            }
            line_top += lh;
        }
    }
}

/// One character of a run shaped for soft wrap: its byte offset in the run
/// and its advance (tracking included), or a hard line break.
#[derive(Clone, Copy, Debug)]
pub struct WrapUnit {
    pub at: u32,
    pub advance: f32,
    pub kind: u8,
}

const UNIT_GLYPH: u8 = 0;
const UNIT_SPACE: u8 = 1;
const UNIT_NEWLINE: u8 = 2;

/// How far a row may run past its width before it wraps: absorbs the float
/// error between the width layout measured at and the one it assigned.
const WRAP_EPSILON: f32 = 0.001;

impl Fonts {
    /// Shape `text` for soft wrap with the provider that sizes its box:
    /// every character's advance, and the widest word (the run's min-content
    /// width). The public miss counter is left as it was: the run's misses
    /// already counted when it was measured.
    pub fn wrap_units(
        &self,
        native: bool,
        text: &str,
        slot: u8,
        tracking: f32,
    ) -> (Vec<WrapUnit>, f32) {
        let misses = self.misses.get();
        let mut units = Vec::with_capacity(text.len());
        let mut buffer = [0u8; 4];
        let (mut word, mut widest) = (0.0f32, 0.0f32);
        for (at, ch) in text.char_indices() {
            let kind = match ch {
                '\n' => UNIT_NEWLINE,
                ' ' => UNIT_SPACE,
                _ => UNIT_GLYPH,
            };
            let advance = if kind == UNIT_NEWLINE {
                0.0
            } else {
                let ch = ch.encode_utf8(&mut buffer);
                self.measure_run_provider(native, ch, slot, tracking, f32::NAN)
                    .0
            };
            if kind == UNIT_GLYPH {
                word += advance;
                widest = widest.max(word);
            } else {
                word = 0.0;
            }
            units.push(WrapUnit {
                at: at as u32,
                advance,
                kind,
            });
        }
        self.misses.set(misses);
        (units, widest)
    }
}

/// Greedy soft wrap of shaped `units` into rows no wider than `max_w`, by the
/// rules of `Fonts::wrap_text`: break before the word that overflows, hang
/// space runs on the row they end, and split a word wider than a whole row
/// at characters. Returns the row count, hard lines included; `breaks`
/// receives the byte offset each soft row starts at.
pub fn soft_wrap(units: &[WrapUnit], max_w: f32, mut breaks: Option<&mut Vec<u32>>) -> u32 {
    let limit = max_w + WRAP_EPSILON;
    let mut rows = 1u32;
    let mut push = |at: u32, rows: &mut u32| {
        *rows += 1;
        if let Some(breaks) = breaks.as_mut() {
            breaks.push(at);
        }
    };
    let width = |from: usize, to: usize| units[from..to].iter().map(|u| u.advance).sum::<f32>();
    let (mut row_from, mut x, mut i) = (0usize, 0.0f32, 0usize);
    while i < units.len() {
        match units[i].kind {
            UNIT_NEWLINE => {
                rows += 1;
                i += 1;
                row_from = i;
                x = 0.0;
            }
            UNIT_SPACE => {
                x += units[i].advance;
                i += 1;
            }
            _ => {
                let mut j = i;
                while j < units.len() && units[j].kind == UNIT_GLYPH {
                    j += 1;
                }
                let word = width(i, j);
                if i > row_from && x + word > limit {
                    push(units[i].at, &mut rows);
                    row_from = i;
                    x = 0.0;
                }
                if word > limit {
                    // A word wider than a whole row: hard character chunks.
                    let mut row = 0.0f32;
                    for k in i..j {
                        if k > row_from && row + units[k].advance > limit {
                            push(units[k].at, &mut rows);
                            row_from = k;
                            row = 0.0;
                        }
                        row += units[k].advance;
                    }
                    x = row;
                } else {
                    x += word;
                }
                i = j;
            }
        }
    }
    rows
}

/// How much wider than its rect a run in a static rect may be before it
/// wraps: the build rounded the rect from the width it wrapped the run at.
const STATIC_SLACK: f32 = 1.0;

/// Soft breaks of a run in a box no solver sized (a static rect a build
/// solved): the rows it takes at `content_w`, the box's width inside its
/// padding. Empty without soft wrap.
pub fn static_soft_breaks(
    fonts: &Fonts,
    run: &str,
    native: bool,
    slot: u8,
    tracking: f32,
    content_w: f32,
) -> Vec<u32> {
    let mut breaks = Vec::new();
    if fonts.soft_wrap {
        let (units, _) = fonts.wrap_units(native, run, slot, tracking);
        soft_wrap(&units, content_w + STATIC_SLACK, Some(&mut breaks));
    }
    breaks
}

/// The width inside a box's horizontal padding.
pub fn content_width(box_w: f32, padding: &[f32; 4]) -> f32 {
    let edge = |value: f32| if value.is_nan() { 0.0 } else { value };
    box_w - edge(padding[1]) - edge(padding[3])
}

/// `run` broken into the rows `soft_wrap` chose: a line break at each byte
/// offset in `breaks`, with the spaces a row hangs dropped.
pub fn with_soft_breaks(run: &str, breaks: &[u32]) -> alloc::string::String {
    let mut out = alloc::string::String::with_capacity(run.len() + breaks.len());
    let mut from = 0usize;
    for &at in breaks {
        let at = at as usize;
        if at <= from || at > run.len() || !run.is_char_boundary(at) {
            continue;
        }
        out.push_str(run[from..at].trim_end_matches(' '));
        out.push('\n');
        from = at;
    }
    out.push_str(&run[from..]);
    out
}
