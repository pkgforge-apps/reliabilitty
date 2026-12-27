//! Software text rendering with fontdb and swash. No X11 dependency.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use fontdb::{Database, Family, Query, Stretch, Style, Weight};
use swash::scale::image::Content;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::shape::cluster::Glyph;
use swash::shape::{Direction, ShapeContext};
use swash::text::Script;
use swash::{FontRef, GlyphId};
use unicode_width::UnicodeWidthChar;

use crate::config::{FontConfig, FontDescription};
use crate::fonts::FontIndex;
use crate::rtl;
use crate::scrollbar;
use crate::theme::{self, Rgb, Theme};
use crate::vt::{Attrs, Cell, Color, HoverLink, LineView, Terminal};

#[derive(Default)]
struct FastHasher(u64);

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        for &byte in bytes {
            h = (h.rotate_left(5) ^ byte as u64).wrapping_mul(K);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u16(&mut self, value: u16) {
        self.0 = (self.0.rotate_left(5) ^ value as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.0 = (self.0.rotate_left(5) ^ value as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.0 = (self.0.rotate_left(5) ^ value as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

/// A 32-bit pixel buffer. Opaque canvases use `0x00RRGGBB`; ARGB canvases
/// use straight-alpha `0xAARRGGBB`.
pub struct Canvas {
    /// Visible width of the window.
    pub width: u16,
    pub height: u16,
    /// Pixels per row in `pixels`. Stays fixed while the window is resized so
    /// rows never have to be repacked and the shared texture keeps its layout.
    pub stride: u16,
    pub pixels: Vec<u32>,
    /// True when pixels contain alpha and must be composited.
    pub argb: bool,
}

impl Canvas {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            stride: width,
            pixels: vec![0; width as usize * height as usize],
            argb: false,
        }
    }

    fn clip(&self, x: i32, y: i32, width: i32, height: i32) -> Option<(u32, u32, u32, u32)> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let x0 = x.max(0) as u32;
        let y0 = y.max(0) as u32;
        let x1 = (x + width).min(self.width as i32).max(0) as u32;
        let y1 = (y + height).min(self.height as i32).max(0) as u32;
        (x0 < x1 && y0 < y1).then_some((x0, y0, x1, y1))
    }

    fn repack_stride(&mut self, new_stride: u16, background: u32) {
        let old_stride = self.stride as usize;
        let target_stride = new_stride as usize;
        let rows = self.height as usize;
        let cols = old_stride.min(target_stride);
        let mut pixels = vec![background; target_stride * rows];
        for row in 0..rows {
            let source = row * old_stride;
            let destination = row * target_stride;
            pixels[destination..destination + cols]
                .copy_from_slice(&self.pixels[source..source + cols]);
        }
        self.pixels = pixels;
        self.stride = new_stride;
    }

    /// Grows the row stride with headroom, repacking existing rows once.
    /// Returns true when the layout changed and the whole texture must be sent.
    pub fn ensure_stride(&mut self, width: u16, background: u32) -> bool {
        if self.stride >= width {
            return false;
        }
        let stride = width
            .saturating_add((width / 2).min(512))
            .max(width.saturating_add(64));
        self.repack_stride(stride, background);
        true
    }

    /// Resets the stride to the visible width after a drag settles.
    /// Returns true when the stride actually shrank.
    pub fn compact_stride(&mut self, background: u32) -> bool {
        if self.stride == self.width {
            return false;
        }
        let width = self.width;
        self.repack_stride(width, background);
        true
    }

    pub fn resize(&mut self, width: u16, height: u16, background: u32) {
        let old_width = self.width as usize;
        let old_height = self.height as usize;
        let stride = self.stride as usize;
        let rows = height as usize;
        self.pixels.resize(stride * rows, background);
        if width as usize > old_width {
            for row in 0..old_height.min(rows) {
                let start = row * stride + old_width;
                let end = row * stride + width as usize;
                if end <= self.pixels.len() {
                    self.pixels[start..end].fill(background);
                }
            }
        }
        self.width = width;
        self.height = height;
    }

    pub fn fill(&mut self, color: u32) {
        self.pixels.fill(color);
    }

    /// Scrolls the whole canvas vertically by whole rows. Positive rows move
    /// content up (a new blank area appears at the bottom). Returns the number
    /// of pixel rows actually shifted.
    pub fn scroll_rows(&mut self, rows: i32, cell_height: i32, background: u32) -> i32 {
        if rows == 0 || cell_height <= 0 {
            return 0;
        }
        let shift = (rows * cell_height).clamp(-(self.height as i32), self.height as i32);
        if shift == 0 {
            return 0;
        }
        let w = self.stride as usize;
        let pixels = shift.unsigned_abs() as usize * w;
        let len = self.pixels.len();
        if shift > 0 {
            self.pixels.copy_within(pixels.., 0);
            self.pixels[len - pixels..].fill(background);
        } else {
            self.pixels.copy_within(..len - pixels, pixels);
            self.pixels[..pixels].fill(background);
        }
        shift
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, width: i32, height: i32, color: u32) {
        let Some((x0, y0, x1, y1)) = self.clip(x, y, width, height) else {
            return;
        };
        let stride = self.stride as usize;
        if x0 == 0 && x1 as usize == stride {
            let start = y0 as usize * stride;
            let end = y1 as usize * stride;
            self.pixels[start..end].fill(color);
            return;
        }
        for row in y0..y1 {
            let start = row as usize * stride + x0 as usize;
            let end = row as usize * stride + x1 as usize;
            self.pixels[start..end].fill(color);
        }
    }

    pub fn stroke_rect(&mut self, x: i32, y: i32, width: i32, height: i32, color: u32) {
        self.fill_rect(x, y, width, 1, color);
        self.fill_rect(x, y + height - 1, width, 1, color);
        self.fill_rect(x, y, 1, height, color);
        self.fill_rect(x + width - 1, y, 1, height, color);
    }

    fn blend_mask(&mut self, x: i32, y: i32, width: u32, height: u32, data: &[u8], color: Rgb) {
        let Some((x0, y0, x1, y1)) = self.clip(x, y, width as i32, height as i32) else {
            return;
        };
        let source = rgb(color);
        let stride = self.stride as usize;
        let width = width as usize;
        let col_offset = (x0 as i32 - x) as usize;
        let count = (x1 - x0) as usize;
        if self.argb {
            let opaque = 0xff00_0000 | source;
            for row in y0..y1 {
                let source_start = (row as i32 - y) as usize * width + col_offset;
                let dest_start = row as usize * stride + x0 as usize;
                let src = &data[source_start..source_start + count];
                let dst = &mut self.pixels[dest_start..dest_start + count];
                for (pixel, &alpha) in dst.iter_mut().zip(src) {
                    if alpha == 0 {
                        continue;
                    }
                    if alpha == 255 {
                        *pixel = opaque;
                    } else {
                        *pixel = blend_alpha(*pixel, source, alpha as u32);
                    }
                }
            }
        } else {
            let sr = color[0] as u32;
            let sg = color[1] as u32;
            let sb = color[2] as u32;
            for row in y0..y1 {
                let source_start = (row as i32 - y) as usize * width + col_offset;
                let dest_start = row as usize * stride + x0 as usize;
                let src = &data[source_start..source_start + count];
                let dst = &mut self.pixels[dest_start..dest_start + count];
                for (pixel, &alpha) in dst.iter_mut().zip(src) {
                    if alpha == 0 {
                        continue;
                    }
                    if alpha == 255 {
                        *pixel = source;
                    } else {
                        *pixel = blend_rgb(*pixel, sr, sg, sb, alpha as u32);
                    }
                }
            }
        }
    }

    fn blend_rgba(&mut self, x: i32, y: i32, width: u32, height: u32, data: &[u8]) {
        let Some((x0, y0, x1, y1)) = self.clip(x, y, width as i32, height as i32) else {
            return;
        };
        let stride = self.stride as usize;
        let width = width as usize;
        let col_offset = (x0 as i32 - x) as usize;
        let count = (x1 - x0) as usize;
        if self.argb {
            for row in y0..y1 {
                let source_start = ((row as i32 - y) as usize * width + col_offset) * 4;
                let dest_start = row as usize * stride + x0 as usize;
                let dst = &mut self.pixels[dest_start..dest_start + count];
                for (offset, pixel) in dst.iter_mut().enumerate() {
                    let i = source_start + offset * 4;
                    let alpha = data[i + 3] as u32;
                    if alpha == 0 {
                        continue;
                    }
                    let source = rgb([data[i], data[i + 1], data[i + 2]]);
                    *pixel = blend_alpha(*pixel, source, alpha);
                }
            }
        } else {
            for row in y0..y1 {
                let source_start = ((row as i32 - y) as usize * width + col_offset) * 4;
                let dest_start = row as usize * stride + x0 as usize;
                let dst = &mut self.pixels[dest_start..dest_start + count];
                for (offset, pixel) in dst.iter_mut().enumerate() {
                    let i = source_start + offset * 4;
                    let alpha = data[i + 3] as u32;
                    if alpha == 0 {
                        continue;
                    }
                    let source = rgb([data[i], data[i + 1], data[i + 2]]);
                    *pixel = blend(*pixel, source, alpha);
                }
            }
        }
    }
}

#[inline]
fn blend_rgb(destination: u32, source_r: u32, source_g: u32, source_b: u32, alpha: u32) -> u32 {
    let destination_r = (destination >> 16) & 0xff;
    let destination_g = (destination >> 8) & 0xff;
    let destination_b = destination & 0xff;
    let inverse = 255 - alpha;
    let red = (source_r * alpha + destination_r * inverse) / 255;
    let green = (source_g * alpha + destination_g * inverse) / 255;
    let blue = (source_b * alpha + destination_b * inverse) / 255;
    (red << 16) | (green << 8) | blue
}

#[inline]
fn blend(destination: u32, source: u32, alpha: u32) -> u32 {
    if alpha == 255 {
        return source;
    }
    blend_rgb(
        destination,
        (source >> 16) & 0xff,
        (source >> 8) & 0xff,
        source & 0xff,
        alpha,
    )
}

pub fn rgb(color: Rgb) -> u32 {
    ((color[0] as u32) << 16) | ((color[1] as u32) << 8) | color[2] as u32
}

/// Scales a colour for the scrollbar track and thumb.
fn shade(color: Rgb, factor: f32) -> Rgb {
    [
        (color[0] as f32 * factor) as u8,
        (color[1] as f32 * factor) as u8,
        (color[2] as f32 * factor) as u8,
    ]
}

pub fn argb(color: Rgb, alpha: u8) -> u32 {
    ((alpha as u32) << 24) | rgb(color)
}

pub fn pixel(canvas: &Canvas, color: Rgb, alpha: u8) -> u32 {
    if canvas.argb {
        argb(color, alpha)
    } else {
        rgb(color)
    }
}

#[inline]
fn blend_alpha(destination: u32, source: u32, alpha: u32) -> u32 {
    // Fully covered pixels, opaque destinations (the common case on an ARGB
    // visual with opacity 1.0), and fully transparent destinations all avoid
    // variable-denominator division.
    if alpha == 255 {
        return 0xff00_0000 | (source & 0x00ff_ffff);
    }
    let destination_alpha = destination >> 24;
    if destination_alpha == 255 {
        let inverse = 255 - alpha;
        let red =
            (((source >> 16) & 0xff) * alpha + ((destination >> 16) & 0xff) * inverse + 127) / 255;
        let green =
            (((source >> 8) & 0xff) * alpha + ((destination >> 8) & 0xff) * inverse + 127) / 255;
        let blue = ((source & 0xff) * alpha + (destination & 0xff) * inverse + 127) / 255;
        return 0xff00_0000 | (red << 16) | (green << 8) | blue;
    }
    if destination_alpha == 0 {
        return (alpha << 24) | (source & 0x00ff_ffff);
    }
    let inverse = 255 - alpha;
    let denominator = alpha * 255 + destination_alpha * inverse;
    if denominator == 0 {
        return 0;
    }
    let red = (((source >> 16) & 0xff) * alpha * 255
        + ((destination >> 16) & 0xff) * destination_alpha * inverse
        + denominator / 2)
        / denominator;
    let green = (((source >> 8) & 0xff) * alpha * 255
        + ((destination >> 8) & 0xff) * destination_alpha * inverse
        + denominator / 2)
        / denominator;
    let blue = ((source & 0xff) * alpha * 255
        + (destination & 0xff) * destination_alpha * inverse
        + denominator / 2)
        / denominator;
    let out_alpha = (alpha * 255 + destination_alpha * inverse + 127) / 255;
    (out_alpha << 24) | (red << 16) | (green << 8) | blue
}

type SharedFontBytes = Arc<dyn AsRef<[u8]> + Send + Sync>;

struct LoadedFont {
    data: SharedFontBytes,
    index: u32,
    synthetic_bold: bool,
}

impl LoadedFont {
    fn font(&self) -> Option<FontRef<'_>> {
        FontRef::from_index((*self.data).as_ref(), self.index as usize)
    }
}

/// Per-row scratch for right-to-left layout. `runs` is empty for rows that
/// are drawn the ordinary way.
#[derive(Default)]
struct RtlRow {
    chars: Vec<char>,
    runs: Vec<(usize, usize)>,
    fgs: Vec<Rgb>,
}

impl RtlRow {
    fn load(&mut self, line: &LineView, width: usize, foreground: Rgb) {
        self.chars
            .extend((0..width).map(|col| match line.cell(col) {
                Some(cell) if cell.width != 0 => cell.ch,
                _ => '\0',
            }));
        rtl::runs(&self.chars, &mut self.runs);
        self.fgs.resize(width, foreground);
    }
}

struct GlyphBitmap {
    width: u32,
    height: u32,
    left: i32,
    top: i32,
    content: Content,
    data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GlyphKey {
    font: u32,
    glyph: u16,
}

#[derive(Clone, Copy, Debug)]
struct GlyphRef {
    font: u32,
    glyph: u16,
}

const ASCII_CACHE_LEN: usize = 96 * 4;

struct FontMetrics {
    cell_width: u16,
    cell_height: u16,
    baseline: f32,
    underline_offset: f32,
    stroke_size: f32,
    size_px: f32,
}

impl FontMetrics {
    fn measure(
        font: FontRef<'_>,
        config: &FontConfig,
        dpi: f32,
        size_override: Option<f32>,
    ) -> Self {
        let size_points = size_override.unwrap_or(config.size);
        let dpi = if config.dpi > 0.0 {
            config.dpi
        } else {
            dpi.clamp(48.0, 384.0)
        };
        let size_px = (size_points * dpi / 72.0).max(1.0);
        let metrics = font.metrics(&[]).scale(size_px);
        let ascent = metrics.ascent.max(1.0);
        let descent = metrics.descent.max(0.0);
        let leading = metrics.leading.max(0.0);
        let cell_height = config
            .cell_height
            .unwrap_or_else(|| (ascent + descent + leading).round().max(1.0) as u16)
            .max(1);
        let baseline = ascent + leading / 2.0;
        let glyph_metrics = font.glyph_metrics(&[]).scale(size_px);
        let charmap = font.charmap();
        let mut advance = glyph_metrics.advance_width(charmap.map('M'));
        if advance <= 0.0 {
            advance = glyph_metrics.advance_width(charmap.map('0'));
        }
        if advance <= 0.0 {
            advance = size_px * 0.6;
        }
        let cell_width = config
            .cell_width
            .unwrap_or_else(|| advance.floor().max(1.0) as u16)
            .max(1);
        let underline_offset = if metrics.underline_offset > 0.0 {
            metrics.underline_offset
        } else {
            size_px * 0.1
        };
        let stroke_size = if metrics.stroke_size > 0.0 {
            metrics.stroke_size.max(1.0)
        } else {
            1.0
        };
        Self {
            cell_width,
            cell_height,
            baseline,
            underline_offset,
            stroke_size,
            size_px,
        }
    }
}

pub struct Renderer {
    cell_width: u16,
    cell_height: u16,
    baseline: f32,
    underline_offset: f32,
    stroke_size: f32,
    hinting: bool,
    size_px: f32,
    glyph_offset_x: f32,
    glyph_offset_y: f32,
    cursor_thickness: f32,
    unfocused_hollow: bool,
    fonts: Vec<LoadedFont>,
    primary: [usize; 4],
    font_index: FontIndex,
    fallback_families: Vec<String>,
    loaded_families: HashMap<String, Option<u32>>,
    ascii_glyphs: [Option<Option<GlyphRef>>; ASCII_CACHE_LEN],
    glyph_cache: FastMap<GlyphKey, Option<GlyphBitmap>>,
    fallback_cache: FastMap<(char, u8), Option<GlyphRef>>,
    scale_context: ScaleContext,
    shape_context: ShapeContext,
    bidi: bool,
}

impl Renderer {
    /// Loads fonts and computes cell metrics. `dpi` is only used when the
    /// configuration leaves it at zero.
    pub fn new(
        config: &FontConfig,
        dpi: f32,
        size_override: Option<f32>,
        mut font_index: FontIndex,
    ) -> Result<Self, String> {
        font_index.load_matching_family(&config.normal.family);
        for extra in [&config.bold, &config.italic, &config.bold_italic]
            .into_iter()
            .flatten()
        {
            font_index.load_matching_family(&extra.family);
        }

        let regular_id = match query_face(
            font_index.database(),
            &config.normal,
            Weight::NORMAL,
            Style::Normal,
        ) {
            Some(id) => id,
            None => {
                font_index.ensure_full();
                query_face(
                    font_index.database(),
                    &config.normal,
                    Weight::NORMAL,
                    Style::Normal,
                )
                .ok_or_else(|| format!("no font found for family {:?}", config.normal.family))?
            }
        };
        let (regular_data, regular_index) = face_data(font_index.database_mut(), regular_id)?;
        let regular = LoadedFont {
            data: regular_data,
            index: regular_index,
            synthetic_bold: false,
        };

        let bold = load_style(
            &mut font_index,
            &config.normal,
            config.bold.as_ref(),
            Weight::BOLD,
            Style::Normal,
            regular_id,
            &regular,
        );
        let italic = load_style(
            &mut font_index,
            &config.normal,
            config.italic.as_ref(),
            Weight::NORMAL,
            Style::Italic,
            regular_id,
            &regular,
        );
        let bold_italic = load_style(
            &mut font_index,
            &config.normal,
            config.bold_italic.as_ref(),
            Weight::BOLD,
            Style::Italic,
            regular_id,
            &regular,
        );

        let mut fonts = vec![regular, bold, italic, bold_italic];
        let primary = [0, 1, 2, 3];

        let font = fonts[0]
            .font()
            .ok_or_else(|| "the regular font could not be parsed".to_string())?;
        let FontMetrics {
            cell_width,
            cell_height,
            baseline,
            underline_offset,
            stroke_size,
            size_px,
        } = FontMetrics::measure(font, config, dpi, size_override);

        let fallback_families = config.fallback.clone();
        let mut renderer = Self {
            cell_width,
            cell_height,
            baseline,
            underline_offset,
            stroke_size,
            hinting: config.hinting,
            size_px,
            glyph_offset_x: config.glyph_offset.x,
            glyph_offset_y: config.glyph_offset.y,
            cursor_thickness: 0.15,
            unfocused_hollow: true,
            fonts: std::mem::take(&mut fonts),
            primary,
            font_index,
            fallback_families,
            loaded_families: HashMap::new(),
            ascii_glyphs: [None; ASCII_CACHE_LEN],
            glyph_cache: FastMap::default(),
            fallback_cache: FastMap::default(),
            scale_context: ScaleContext::new(),
            shape_context: ShapeContext::new(),
            bidi: config.bidi,
        };
        renderer.remember_primary_families(config);
        Ok(renderer)
    }

    /// Rebuilds the renderer in place, keeping its cached `FontIndex`.
    pub fn rebuild(
        &mut self,
        config: &FontConfig,
        dpi: f32,
        size_override: Option<f32>,
    ) -> Result<(), String> {
        let index = std::mem::replace(&mut self.font_index, FontIndex::empty());
        match Renderer::new(config, dpi, size_override, index) {
            Ok(next) => {
                *self = next;
                Ok(())
            }
            Err(error) => {
                // Restore a fresh index on error so the current renderer stays valid.
                self.font_index = FontIndex::new();
                Err(error)
            }
        }
    }

    pub fn set_cursor_options(&mut self, thickness: f32, unfocused_hollow: bool) {
        self.cursor_thickness = thickness.clamp(0.02, 1.0);
        self.unfocused_hollow = unfocused_hollow;
    }

    pub fn cell_width(&self) -> u16 {
        self.cell_width
    }

    pub fn cell_height(&self) -> u16 {
        self.cell_height
    }

    pub fn cell_size_at_dpi(
        &self,
        config: &FontConfig,
        dpi: f32,
        size_override: Option<f32>,
    ) -> Option<(u16, u16)> {
        let font = self.fonts[self.primary[0]].font()?;
        let metrics = FontMetrics::measure(font, config, dpi, size_override);
        Some((metrics.cell_width, metrics.cell_height))
    }

    /// Draws a single line of text with the regular font. Used for overlays
    /// such as the search bar and the context menu.
    pub fn draw_label(&mut self, canvas: &mut Canvas, text: &str, x: i32, y: i32, color: Rgb) {
        self.draw_text_str(canvas, text, x, y, color, 0);
    }

    /// Marks the configured primary family as already loaded, so fallback does
    /// not duplicate it.
    fn remember_primary_families(&mut self, config: &FontConfig) {
        self.loaded_families
            .insert(config.normal.family.to_ascii_lowercase(), Some(0));
        if let Some(bold) = &config.bold {
            self.loaded_families
                .insert(bold.family.to_ascii_lowercase(), Some(1));
        }
        if let Some(italic) = &config.italic {
            self.loaded_families
                .insert(italic.family.to_ascii_lowercase(), Some(2));
        }
        if let Some(bold_italic) = &config.bold_italic {
            self.loaded_families
                .insert(bold_italic.family.to_ascii_lowercase(), Some(3));
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        canvas: &mut Canvas,
        terminal: &Terminal,
        damage: &crate::vt::Damage,
        padding_x: i32,
        padding_y: i32,
        cursor_on: bool,
        focused: bool,
        background_alpha: u8,
        hover: Option<&HoverLink>,
    ) {
        let theme = terminal.theme();
        let background = pixel(canvas, theme.background, background_alpha);
        if damage.all {
            // Only the visible area needs clearing. A full-buffer fill would
            // also paint the stride padding, and the per-row fill below would
            // then paint the same pixels a second time.
            canvas.fill_rect(0, 0, canvas.width as i32, canvas.height as i32, background);
        }
        let origin_x = padding_x;
        let origin_y = padding_y;
        let cell_w = self.cell_width as i32;
        let cell_h = self.cell_height as i32;
        let rows = terminal.height();
        let has_selection = terminal.has_selection();
        let search = terminal.search_matches();
        let search_current = terminal.search_current();
        let mut search_cursor = 0usize;
        for row in 0..rows {
            if !damage.all && !damage.rows.get(row).copied().unwrap_or(false) {
                continue;
            }
            let Some(line) = terminal.visible_line(row) else {
                continue;
            };
            while search_cursor < search.len() && search[search_cursor].line < line.id {
                search_cursor += 1;
            }
            let match_start = search_cursor;
            while search_cursor < search.len() && search[search_cursor].line == line.id {
                search_cursor += 1;
            }
            let line_matches = &search[match_start..search_cursor];
            let hover_range = hover.and_then(|hover| hover.range(line.id, line.revision()));
            let y0 = origin_y + row as i32 * cell_h;
            if !damage.all {
                canvas.fill_rect(
                    origin_x,
                    y0,
                    terminal.width() as i32 * cell_w,
                    cell_h,
                    background,
                );
            }
            let mut match_index = 0usize;
            let mut rtl = RtlRow::default();
            if self.bidi && line.cells.iter().any(|cell| rtl::is_rtl_letter(cell.ch)) {
                rtl.load(&line, terminal.width(), theme.foreground);
            }
            for col in 0..terminal.width() {
                let Some(cell) = line.cell(col) else {
                    break;
                };
                if cell.width == 0 {
                    continue;
                }
                // The row fill already painted default-background blanks with
                // no attributes; redrawing them only repeats work.
                if cell.ch == ' '
                    && cell.meta == 0
                    && cell.bg == Color::Default
                    && cell.attrs == Attrs::default()
                    && !has_selection
                    && line_matches.is_empty()
                {
                    continue;
                }
                let selected = has_selection && terminal.is_selected(line.id, col);
                while match_index < line_matches.len() && line_matches[match_index].end < col {
                    match_index += 1;
                }
                let highlight = line_matches.get(match_index).and_then(|item| {
                    (col >= item.start && col <= item.end)
                        .then_some(Some(match_start + match_index) == search_current)
                });
                let hovered = hover_range.is_some_and(|(start, end)| col >= start && col < end);
                let fg = self.draw_cell(
                    canvas,
                    terminal,
                    cell,
                    origin_x + rtl::mirror(&rtl.runs, col) as i32 * cell_w,
                    y0,
                    selected,
                    highlight,
                    background,
                    background_alpha,
                    rtl::run_at(&rtl.runs, col).is_none(),
                    hovered,
                );
                if !rtl.runs.is_empty() {
                    rtl.fgs[col] = fg;
                }
            }
            if !rtl.runs.is_empty() {
                self.draw_runs(canvas, terminal, &line, &rtl, origin_x, y0);
            }
        }

        let saved = terminal.scrollback_len();
        if saved > 0 {
            let bar_width = scrollbar::width(self.cell_width) as i32;
            let bar_x = origin_x + terminal.width() as i32 * cell_w + 1;
            let track_height = rows as i32 * cell_h;
            let track = shade(theme.background, 0.6);
            canvas.fill_rect(
                bar_x,
                origin_y,
                bar_width - 1,
                track_height,
                pixel(canvas, track, background_alpha),
            );
            let (thumb_y, thumb_height) =
                scrollbar::thumb(rows, saved, terminal.scroll_offset(), track_height);
            let thumb_color = shade(theme.foreground, 0.7);
            canvas.fill_rect(
                bar_x,
                origin_y + thumb_y,
                bar_width - 1,
                thumb_height,
                pixel(canvas, thumb_color, 255),
            );
        }

        if cursor_on && terminal.scroll_offset() == 0 && terminal.cursor_visible() {
            let row = terminal.cursor.y;
            let col = terminal.cursor.x;
            if let Some(line) = terminal.visible_line(row)
                && let Some(cell) = line.cell(col)
            {
                let x = origin_x + col as i32 * cell_w;
                let y = origin_y + row as i32 * cell_h;
                let style = terminal.cursor.style;
                let thickness = ((cell_w.min(cell_h) as f32) * self.cursor_thickness)
                    .max(1.0)
                    .round() as i32;
                let cursor_color = pixel(canvas, theme.cursor, 255);
                match style {
                    crate::vt::CursorStyle::Block => {
                        if focused || !self.unfocused_hollow {
                            canvas.fill_rect(x, y, cell_w, cell_h, cursor_color);
                            self.draw_text(canvas, terminal, cell, x, y, theme.cursor_text);
                        } else {
                            canvas.stroke_rect(x, y, cell_w, cell_h, cursor_color);
                        }
                    }
                    crate::vt::CursorStyle::Beam => {
                        canvas.fill_rect(x, y, thickness, cell_h, cursor_color);
                    }
                    crate::vt::CursorStyle::Underline => {
                        canvas.fill_rect(
                            x,
                            y + cell_h - thickness,
                            cell_w,
                            thickness,
                            cursor_color,
                        );
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_cell(
        &mut self,
        canvas: &mut Canvas,
        terminal: &Terminal,
        cell: Cell,
        x: i32,
        y: i32,
        selected: bool,
        highlight: Option<bool>,
        row_background: u32,
        background_alpha: u8,
        text: bool,
        hovered: bool,
    ) -> Rgb {
        let theme = terminal.theme();
        let width = cell.width.max(1) as i32 * self.cell_width as i32;
        let height = self.cell_height as i32;
        let (mut fg, mut bg) = colors(terminal, cell);
        if selected {
            fg = theme.selection_foreground;
            bg = theme.selection_background;
        }
        if let Some(current) = highlight {
            bg = search_background(theme, current);
            fg = readable_on(bg);
        }
        let attrs = cell.attrs;
        if attrs.contains(Attrs::REVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        if attrs.contains(Attrs::HIDDEN) {
            fg = bg;
        }
        let background = if canvas.argb {
            let alpha = if cell.bg == Color::Default
                && !selected
                && highlight.is_none()
                && !attrs.contains(Attrs::REVERSE)
            {
                background_alpha
            } else {
                255
            };
            argb(bg, alpha)
        } else {
            rgb(bg)
        };
        if background != row_background {
            canvas.fill_rect(x, y, width, height, background);
        }
        let foreground = pixel(canvas, fg, 255);

        let underline_y = y + (self.baseline + self.underline_offset).round() as i32;
        let stroke = self.stroke_size.round().max(1.0) as i32;
        if attrs.contains(Attrs::UNDERLINE) || terminal.cell_has_link(cell) || hovered {
            canvas.fill_rect(x, underline_y, width, stroke, foreground);
        }
        if attrs.contains(Attrs::DOUBLE_UNDERLINE) {
            canvas.fill_rect(x, underline_y, width, stroke, foreground);
            canvas.fill_rect(x, underline_y + stroke + 1, width, stroke, foreground);
        }
        if attrs.contains(Attrs::STRIKETHROUGH) {
            let strike_y = y + (self.baseline - self.cell_height as f32 * 0.25).round() as i32;
            canvas.fill_rect(x, strike_y, width, stroke, foreground);
        }
        if attrs.contains(Attrs::OVERLINE) {
            canvas.fill_rect(x, y, width, stroke, foreground);
        }
        if text {
            self.draw_text(canvas, terminal, cell, x, y, fg);
        }
        fg
    }

    /// Draws the right-to-left runs of a row. Cells were already filled; the
    /// text of each run is laid out from its right edge, pieces in logical
    /// order going left.
    fn draw_runs(
        &mut self,
        canvas: &mut Canvas,
        terminal: &Terminal,
        line: &LineView,
        rtl: &RtlRow,
        origin_x: i32,
        y: i32,
    ) {
        let cell_w = self.cell_width as i32;
        for &(start, end) in &rtl.runs {
            let mut right = origin_x + end as i32 * cell_w;
            let mut i = start;
            while i < end {
                let (next, shaped) = rtl::piece(&rtl.chars, i, end);
                let shaped_width = if shaped {
                    self.draw_shaped(canvas, terminal, line, rtl, (i, next), right, y)
                } else {
                    None
                };
                right -= shaped_width.unwrap_or_else(|| {
                    let width = (next - i) as i32 * cell_w;
                    for (offset, &fg) in rtl.fgs[i..next].iter().enumerate() {
                        let x = if shaped {
                            right - (offset as i32 + 1) * cell_w
                        } else {
                            right - width + offset as i32 * cell_w
                        };
                        if let Some(cell) = line.cell(i + offset) {
                            self.draw_text(canvas, terminal, cell, x, y, fg);
                        }
                    }
                    width
                });
                i = next;
            }
        }
    }

    /// Shapes the cells `cols` as one Arabic-script word and draws it against
    /// `right`, squeezing the advances when the word is wider than its cells.
    /// Returns the width of the cells, or `None` when no single font has every
    /// letter.
    #[allow(clippy::too_many_arguments)]
    fn draw_shaped(
        &mut self,
        canvas: &mut Canvas,
        terminal: &Terminal,
        line: &LineView,
        rtl: &RtlRow,
        cols: (usize, usize),
        right: i32,
        y: i32,
    ) -> Option<i32> {
        let first = line.cell(cols.0)?;
        let style = style_index(first.attrs);
        let mut text = String::new();
        let mut starts = Vec::with_capacity(cols.1 - cols.0);
        for col in cols.0..cols.1 {
            let cell = line.cell(col)?;
            starts.push(text.len());
            text.push(cell.ch);
            text.push_str(terminal.cell_extra(cell).unwrap_or(""));
        }
        let font_index = self.font_covering(&text, style)?;
        let glyphs = self.shape_word(font_index, &text)?;
        let span = (cols.1 - cols.0) as f32 * self.cell_width as f32;
        let natural: f32 = glyphs.iter().map(|(glyph, _)| glyph.advance).sum();
        let scale = (span / natural).min(1.0);
        let baseline = y as f32 + self.baseline;
        let (offset_x, offset_y) = (
            self.glyph_offset_x.round() as i32,
            self.glyph_offset_y.round() as i32,
        );
        let mut pen = right as f32 - natural * scale;
        for (glyph, source) in glyphs {
            let col = cols.0 + starts.partition_point(|&at| at <= source) - 1;
            let at = GlyphRef {
                font: font_index,
                glyph: glyph.id,
            };
            let x = (pen + glyph.x * scale).round() as i32;
            self.blit(
                canvas,
                at,
                x,
                baseline - glyph.y,
                offset_x,
                offset_y,
                rtl.fgs[col],
            );
            pen += glyph.advance * scale;
        }
        Some(span as i32)
    }

    fn draw_text(
        &mut self,
        canvas: &mut Canvas,
        terminal: &Terminal,
        cell: Cell,
        x: i32,
        y: i32,
        color: Rgb,
    ) {
        let style = style_index(cell.attrs);
        let extra = if cell.meta != 0 {
            terminal.cell_extra(cell)
        } else {
            None
        };
        if cell.ch == ' ' && extra.is_none() {
            return;
        }
        if extra.is_none() {
            let half = (self.cell_height / 2) as i32;
            let (oy, height) = match cell.ch {
                '\u{2580}' => (0, half),
                '\u{2584}' => (half, self.cell_height as i32 - half),
                '\u{2588}' => (0, self.cell_height as i32),
                _ => (0, 0),
            };
            if height > 0 {
                let solid = pixel(canvas, color, 255);
                canvas.fill_rect(x, y + oy, self.cell_width as i32, height, solid);
                return;
            }
            let baseline = y as f32 + self.baseline;
            let glyph_offset_x = self.glyph_offset_x.round() as i32;
            let glyph_offset_y = self.glyph_offset_y.round() as i32;
            self.draw_char(
                canvas,
                cell.ch,
                cell.width as usize,
                x,
                y,
                baseline,
                glyph_offset_x,
                glyph_offset_y,
                color,
                style,
            );
            return;
        }
        if let Some(extra) = extra {
            let mut combined = String::with_capacity(cell.ch.len_utf8() + extra.len());
            combined.push(cell.ch);
            combined.push_str(extra);
            self.draw_text_str(canvas, &combined, x, y, color, style);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_char(
        &mut self,
        canvas: &mut Canvas,
        ch: char,
        width: usize,
        pen_x: i32,
        y: i32,
        baseline: f32,
        glyph_offset_x: i32,
        glyph_offset_y: i32,
        color: Rgb,
        style: u8,
    ) {
        if ch == '\u{200d}' || (0xfe00..=0xfe0f).contains(&(ch as u32)) {
            return;
        }
        let Some(glyph) = self.resolve_glyph(ch, style) else {
            if width > 0 {
                missing_glyph(
                    canvas,
                    pen_x,
                    y,
                    self.cell_width as i32,
                    self.cell_height as i32,
                    pixel(canvas, color, 255),
                );
            }
            return;
        };
        self.blit(
            canvas,
            glyph,
            pen_x,
            baseline,
            glyph_offset_x,
            glyph_offset_y,
            color,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn blit(
        &mut self,
        canvas: &mut Canvas,
        glyph: GlyphRef,
        pen_x: i32,
        baseline: f32,
        glyph_offset_x: i32,
        glyph_offset_y: i32,
        color: Rgb,
    ) {
        if let Some(bitmap) = self.rasterize(glyph) {
            let gx = pen_x + bitmap.left + glyph_offset_x;
            let gy = (baseline - bitmap.top as f32).round() as i32 + glyph_offset_y;
            match bitmap.content {
                Content::Color => {
                    canvas.blend_rgba(gx, gy, bitmap.width, bitmap.height, &bitmap.data);
                }
                _ => {
                    canvas.blend_mask(gx, gy, bitmap.width, bitmap.height, &bitmap.data, color);
                }
            }
        }
    }

    fn draw_text_str(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        x: i32,
        y: i32,
        color: Rgb,
        style: u8,
    ) {
        let baseline = y as f32 + self.baseline;
        let glyph_offset_x = self.glyph_offset_x.round() as i32;
        let glyph_offset_y = self.glyph_offset_y.round() as i32;
        let mut pen_x = x;
        for ch in text.chars() {
            let width = ch.width().unwrap_or(0);
            self.draw_char(
                canvas,
                ch,
                width,
                pen_x,
                y,
                baseline,
                glyph_offset_x,
                glyph_offset_y,
                color,
                style,
            );
            pen_x += width.min(2) as i32 * self.cell_width as i32;
        }
    }

    /// Shapes `text` as one right-to-left Arabic-script run and returns its
    /// glyphs in left-to-right drawing order, each with the byte offset of its
    /// source cluster. swash keeps clusters in logical order, so they are
    /// reversed here; the glyphs inside a cluster keep their order.
    fn shape_word(&mut self, font_index: u32, text: &str) -> Option<Vec<(Glyph, usize)>> {
        let font = self.fonts[font_index as usize].font()?;
        let mut shaper = self
            .shape_context
            .builder(font)
            .script(Script::Arabic)
            .direction(Direction::RightToLeft)
            .size(self.size_px)
            .build();
        shaper.add_str(text);
        let mut logical = Vec::new();
        let mut ends = Vec::new();
        shaper.shape_with(|cluster| {
            let source = cluster.source.start as usize;
            logical.extend(cluster.glyphs.iter().map(|glyph| (*glyph, source)));
            ends.push(logical.len());
        });
        let mut visual = Vec::with_capacity(logical.len());
        for (index, &end) in ends.iter().enumerate().rev() {
            let start = if index == 0 { 0 } else { ends[index - 1] };
            visual.extend_from_slice(&logical[start..end]);
        }
        Some(visual)
    }

    /// A loaded font that has a glyph for every character of `text`.
    fn font_covering(&mut self, text: &str, style: u8) -> Option<u32> {
        for ch in text.chars() {
            let font = self.resolve_glyph(ch, style)?.font;
            if text
                .chars()
                .all(|c| glyph_in_font(&self.fonts[font as usize], c).is_some())
            {
                return Some(font);
            }
        }
        None
    }

    fn resolve_glyph(&mut self, ch: char, style: u8) -> Option<GlyphRef> {
        let ascii_slot = if (' '..='\x7f').contains(&ch) {
            let slot = (style as usize) * 96 + (ch as usize - 0x20);
            if let Some(cached) = self.ascii_glyphs[slot] {
                return cached;
            }
            Some(slot)
        } else {
            if let Some(cached) = self.fallback_cache.get(&(ch, style)) {
                return *cached;
            }
            None
        };
        let mut found = None;
        let primary = self.primary[style as usize];
        if let Some(glyph) = glyph_in_font(&self.fonts[primary], ch) {
            found = Some(GlyphRef {
                font: primary as u32,
                glyph,
            });
        }
        if found.is_none() {
            for index in 0..self.fallback_families.len() {
                let Some(font_index) = self.load_family_at(index) else {
                    continue;
                };
                if let Some(glyph) = glyph_in_font(&self.fonts[font_index as usize], ch) {
                    found = Some(GlyphRef {
                        font: font_index,
                        glyph,
                    });
                    break;
                }
            }
        }
        if let Some(slot) = ascii_slot {
            self.ascii_glyphs[slot] = Some(found);
        } else {
            self.fallback_cache.insert((ch, style), found);
        }
        found
    }

    fn load_family_at(&mut self, index: usize) -> Option<u32> {
        let key = self.fallback_families[index].to_ascii_lowercase();
        if let Some(value) = self.loaded_families.get(&key) {
            return *value;
        }
        let family = self.fallback_families[index].clone();
        self.font_index.load_matching_family(&family);
        let query = Query {
            families: &[family_value(&family)],
            weight: Weight::NORMAL,
            stretch: Stretch::Normal,
            style: Style::Normal,
        };
        let id = match self.font_index.database().query(&query) {
            Some(id) => Some(id),
            None => {
                self.font_index.ensure_full();
                self.font_index.database().query(&query)
            }
        };
        let Some(id) = id else {
            self.loaded_families.insert(key, None);
            return None;
        };
        let Ok((data, index)) = face_data(self.font_index.database_mut(), id) else {
            self.loaded_families.insert(key, None);
            return None;
        };
        let font = LoadedFont {
            data,
            index,
            synthetic_bold: false,
        };
        let font_index = self.fonts.len() as u32;
        self.fonts.push(font);
        self.loaded_families.insert(key, Some(font_index));
        Some(font_index)
    }

    fn rasterize(&mut self, glyph: GlyphRef) -> Option<&GlyphBitmap> {
        let key = GlyphKey {
            font: glyph.font,
            glyph: glyph.glyph,
        };
        if !self.glyph_cache.contains_key(&key) {
            if self.glyph_cache.len() > 65536 {
                self.glyph_cache.clear();
            }
            let bitmap = self.rasterize_uncached(glyph);
            self.glyph_cache.insert(key, bitmap);
        }
        self.glyph_cache.get(&key).and_then(Option::as_ref)
    }

    fn rasterize_uncached(&mut self, glyph: GlyphRef) -> Option<GlyphBitmap> {
        let font = self.fonts[glyph.font as usize].font()?;
        let synthetic = self.fonts[glyph.font as usize].synthetic_bold;
        let size = self.size_px;
        let mut scaler = self
            .scale_context
            .builder(font)
            .size(size)
            .hint(self.hinting)
            .build();
        let mut render = Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Bitmap(StrikeWith::BestFit),
            Source::Outline,
        ]);
        render.format(swash::zeno::Format::Alpha);
        if synthetic {
            render.embolden((size * 0.03).max(1.0));
        }
        let image = render.render(&mut scaler, GlyphId::from(glyph.glyph))?;
        Some(GlyphBitmap {
            width: image.placement.width,
            height: image.placement.height,
            left: image.placement.left,
            top: image.placement.top,
            content: image.content,
            data: image.data,
        })
    }
}

fn family_value(name: &str) -> Family<'_> {
    match name.to_ascii_lowercase().as_str() {
        "monospace" => Family::Monospace,
        "sans-serif" | "sans" => Family::SansSerif,
        "serif" => Family::Serif,
        "cursive" => Family::Cursive,
        "fantasy" => Family::Fantasy,
        _ => Family::Name(name),
    }
}

fn style_of(desc: &FontDescription, weight: Weight, style: Style) -> (Weight, Style) {
    let Some(name) = &desc.style else {
        return (weight, style);
    };
    let name = name.to_ascii_lowercase();
    let weight = if name.contains("thin") {
        Weight::THIN
    } else if name.contains("extralight") || name.contains("ultralight") {
        Weight::EXTRA_LIGHT
    } else if name.contains("light") {
        Weight::LIGHT
    } else if name.contains("medium") {
        Weight::MEDIUM
    } else if name.contains("semibold") || name.contains("demibold") {
        Weight::SEMIBOLD
    } else if name.contains("extrabold") || name.contains("ultrabold") {
        Weight::EXTRA_BOLD
    } else if name.contains("black") || name.contains("heavy") {
        Weight::BLACK
    } else if name.contains("bold") {
        Weight::BOLD
    } else if name.contains("normal") || name.contains("regular") || name.contains("book") {
        Weight::NORMAL
    } else {
        weight
    };
    let style = if name.contains("italic") {
        Style::Italic
    } else if name.contains("oblique") {
        Style::Oblique
    } else {
        style
    };
    (weight, style)
}

fn query_face(
    database: &Database,
    desc: &FontDescription,
    weight: Weight,
    style: Style,
) -> Option<fontdb::ID> {
    let (weight, style) = style_of(desc, weight, style);
    let family = family_value(&desc.family);
    let query = Query {
        families: &[family],
        weight,
        stretch: Stretch::Normal,
        style,
    };
    if let Some(id) = database.query(&query) {
        return Some(id);
    }
    if matches!(family, Family::Monospace) {
        // fontdb maps this generic to "Courier New"; without fontconfig
        // aliases that name can be absent even when a mono font is installed.
        let face = database.faces().find(|face| {
            face.families
                .iter()
                .any(|(name, _)| name.to_ascii_lowercase().contains("mono"))
        })?;
        return Some(face.id);
    }
    None
}

fn face_data(database: &mut Database, id: fontdb::ID) -> Result<(SharedFontBytes, u32), String> {
    // SAFETY: system font files are immutable during a terminal session;
    // mmap-backing avoids copying megabytes of font bytes into anonymous RAM
    // and lets the OS share clean font pages across terminal instances.
    unsafe { database.make_shared_face_data(id) }
        .ok_or_else(|| "font data is unavailable".to_string())
}

#[allow(clippy::too_many_arguments)]
fn load_style(
    font_index: &mut FontIndex,
    normal: &FontDescription,
    override_desc: Option<&FontDescription>,
    weight: Weight,
    style: Style,
    regular_id: fontdb::ID,
    regular: &LoadedFont,
) -> LoadedFont {
    let description = override_desc.unwrap_or(normal);
    let fallback = || LoadedFont {
        data: regular.data.clone(),
        index: regular.index,
        synthetic_bold: weight.0 > face_weight(regular),
    };
    let mut id = query_face(font_index.database(), description, weight, style);
    if id.is_none() && override_desc.is_some() {
        font_index.ensure_full();
        id = query_face(font_index.database(), description, weight, style);
    }
    let Some(id) = id else {
        return fallback();
    };
    if id == regular_id {
        return fallback();
    }
    let Ok((data, index)) = face_data(font_index.database_mut(), id) else {
        return fallback();
    };
    let loaded = LoadedFont {
        data,
        index,
        synthetic_bold: false,
    };
    let synthetic_bold = weight.0 > face_weight(&loaded);
    LoadedFont {
        synthetic_bold,
        ..loaded
    }
}

fn face_weight(font: &LoadedFont) -> u16 {
    font.font()
        .map(|font| font.attributes().weight().0)
        .unwrap_or(0)
}

fn style_index(attrs: Attrs) -> u8 {
    let bold = attrs.contains(Attrs::BOLD) as u8;
    let italic = attrs.contains(Attrs::ITALIC) as u8;
    bold | (italic << 1)
}

fn glyph_in_font(font: &LoadedFont, ch: char) -> Option<u16> {
    let font = font.font()?;
    let glyph = font.charmap().map(ch);
    (glyph != 0).then_some(glyph)
}

fn colors(terminal: &Terminal, cell: Cell) -> (Rgb, Rgb) {
    let fg = resolve_color(terminal, cell.fg, true, cell.attrs);
    let bg = resolve_color(terminal, cell.bg, false, cell.attrs);
    (fg, bg)
}

fn resolve_color(terminal: &Terminal, color: Color, foreground: bool, attrs: Attrs) -> Rgb {
    let theme = terminal.theme();
    let dim = attrs.contains(Attrs::DIM);
    match color {
        Color::Default => {
            if foreground {
                if attrs.contains(Attrs::BOLD) {
                    theme.bright_foreground
                } else if dim {
                    theme.dim_foreground
                } else {
                    theme.foreground
                }
            } else {
                theme.background
            }
        }
        Color::Indexed(index) => {
            let mut index = index;
            if foreground && attrs.contains(Attrs::BOLD) && index < 8 {
                index += 8;
            }
            let palette = if dim {
                &theme.dim_palette
            } else {
                &theme.palette
            };
            palette[index as usize]
        }
        Color::Rgb(rgb) => {
            if dim {
                theme::dim(rgb)
            } else {
                rgb
            }
        }
    }
}

fn missing_glyph(canvas: &mut Canvas, x: i32, y: i32, width: i32, height: i32, color: u32) {
    let left = x + width / 4;
    let right = x + width - width / 4;
    let top = y + height / 4;
    let bottom = y + height - height / 4;
    canvas.stroke_rect(left, top, right - left, bottom - top + 1, color);
}

fn search_background(theme: &Theme, current: bool) -> Rgb {
    if current {
        theme.search_current_background
    } else {
        theme.search_match_background
    }
}

fn readable_on(color: Rgb) -> Rgb {
    let luminance = (299 * color[0] as u32 + 587 * color[1] as u32 + 114 * color[2] as u32) / 1000;
    if luminance > 140 {
        [0, 0, 0]
    } else {
        [255, 255, 255]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_clips_rectangles() {
        let mut canvas = Canvas::new(4, 4);
        canvas.fill_rect(-2, -2, 3, 3, 0xff0000);
        assert_eq!(canvas.pixels[0], 0xff0000);
        assert_eq!(canvas.pixels[3], 0);
        canvas.fill_rect(3, 3, 10, 10, 0x00ff00);
        assert_eq!(canvas.pixels[15], 0x00ff00);
    }

    #[test]
    fn canvas_resize_keeps_a_fixed_stride_and_fills_new_edges() {
        let mut canvas = Canvas::new(3, 2);
        for (index, pixel) in canvas.pixels.iter_mut().enumerate() {
            *pixel = 10 + index as u32;
        }
        assert!(canvas.ensure_stride(4, 99));
        let stride = canvas.stride as usize;
        assert!(stride >= 4);
        canvas.resize(4, 3, 99);
        assert_eq!(canvas.width, 4);
        assert_eq!(canvas.height, 3);
        assert_eq!(canvas.stride as usize, stride);
        assert_eq!(&canvas.pixels[0..3], &[10, 11, 12]);
        assert_eq!(canvas.pixels[3], 99);
        assert_eq!(&canvas.pixels[stride..stride + 3], &[13, 14, 15]);
        assert_eq!(canvas.pixels[stride + 3], 99);

        // Shrinking must not repack the rows or change the stride.
        canvas.resize(2, 3, 77);
        assert_eq!(canvas.stride as usize, stride);
        assert_eq!(&canvas.pixels[0..2], &[10, 11]);
        assert_eq!(&canvas.pixels[stride..stride + 2], &[13, 14]);

        assert!(canvas.compact_stride(77));
        assert!(!canvas.compact_stride(77));
        assert_eq!(canvas.stride, canvas.width);
        assert_eq!(&canvas.pixels[0..2], &[10, 11]);
        assert_eq!(&canvas.pixels[2..4], &[13, 14]);
    }

    #[test]
    fn opaque_destination_alpha_blend_matches_general_formula() {
        for alpha in 1..255u32 {
            let dst = 0xff20_4080;
            let src = 0x00e0_9030;
            let fast = blend_alpha(dst, src, alpha);
            let inv = 255 - alpha;
            let denom = alpha * 255 + 255 * inv;
            let r =
                (((src >> 16) & 0xff) * alpha * 255 + ((dst >> 16) & 0xff) * 255 * inv + denom / 2)
                    / denom;
            let g =
                (((src >> 8) & 0xff) * alpha * 255 + ((dst >> 8) & 0xff) * 255 * inv + denom / 2)
                    / denom;
            let b = ((src & 0xff) * alpha * 255 + (dst & 0xff) * 255 * inv + denom / 2) / denom;
            let exact = 0xff00_0000 | (r << 16) | (g << 8) | b;
            assert_eq!(fast, exact, "alpha={alpha}");
        }
    }

    #[test]
    fn alpha_blends_towards_the_source() {
        let mut canvas = Canvas::new(1, 1);
        canvas.fill(0x000000);
        canvas.blend_mask(0, 0, 1, 1, &[128], [255, 255, 255]);
        let pixel = canvas.pixels[0];
        assert!((0x7f7f7f..=0x808080).contains(&pixel));
    }

    #[test]
    fn fully_covered_and_transparent_destinations_skip_blending_math() {
        let mut canvas = Canvas::new(2, 1);
        canvas.fill(0x0012_3456);
        canvas.blend_mask(0, 0, 1, 1, &[255], [0xab, 0xcd, 0xef]);
        assert_eq!(canvas.pixels[0], 0x00ab_cdef);

        canvas.argb = true;
        canvas.pixels[1] = 0;
        canvas.blend_mask(1, 0, 1, 1, &[128], [0x11, 0x22, 0x33]);
        assert_eq!(canvas.pixels[1], 0x8011_2233);
    }

    #[test]
    fn argb_canvas_keeps_background_translucent() {
        let mut canvas = Canvas::new(2, 1);
        canvas.argb = true;
        canvas.fill(argb([0, 0, 0], 128));
        canvas.fill_rect(0, 0, 1, 1, argb([255, 255, 255], 255));
        assert_eq!(canvas.pixels[0], 0xffff_ffff);
        assert_eq!(canvas.pixels[1] >> 24, 128);
        canvas.blend_mask(1, 0, 1, 1, &[255], [255, 255, 255]);
        assert_eq!(canvas.pixels[1] >> 24, 255);
        assert_eq!(canvas.pixels[1] & 0x00ff_ffff, 0x00ff_ffff);
    }

    #[test]
    fn monospace_uses_an_installed_mono_face() {
        let mut database = Database::new();
        database.push_face_info(fontdb::FaceInfo {
            id: fontdb::ID::dummy(),
            source: fontdb::Source::Binary(Arc::new(Vec::new())),
            index: 0,
            families: vec![(
                "DejaVu Sans Mono".into(),
                fontdb::Language::English_UnitedStates,
            )],
            post_script_name: String::new(),
            style: Style::Normal,
            weight: Weight::NORMAL,
            stretch: Stretch::Normal,
            monospaced: true,
        });
        let desc = FontDescription::default();
        assert!(query_face(&database, &desc, Weight::NORMAL, Style::Normal).is_some());
    }

    #[test]
    fn hover_underline_is_drawn_on_hovered_url() {
        let Ok(mut renderer) = Renderer::new(&FontConfig::default(), 96.0, None, FontIndex::new())
        else {
            return;
        };
        let theme = Theme::from_config(&crate::config::ColorsConfig::default()).unwrap();
        let mut terminal = Terminal::new(20, 1, 0, theme, crate::vt::CursorStyle::Block, false);
        crate::vt::Parser::new().advance(b"https://a.co", &mut terminal);
        let hover = terminal.hover_link_at(0, 0).unwrap();
        let cell_width = renderer.cell_width();
        let mut plain = Canvas::new(cell_width * 20, renderer.cell_height());
        let mut hovered = Canvas::new(cell_width * 20, renderer.cell_height());
        let damage = crate::vt::Damage {
            all: true,
            rows: Vec::new(),
            scroll: 0,
        };
        renderer.draw(&mut plain, &terminal, &damage, 0, 0, false, true, 255, None);
        renderer.draw(
            &mut hovered,
            &terminal,
            &damage,
            0,
            0,
            false,
            true,
            255,
            Some(&hover),
        );
        assert_ne!(plain.pixels, hovered.pixels);

        crate::vt::Parser::new().advance(b"x", &mut terminal);
        let mut stale = Canvas::new(cell_width * 20, renderer.cell_height());
        let mut plain_after = Canvas::new(cell_width * 20, renderer.cell_height());
        renderer.draw(
            &mut stale,
            &terminal,
            &damage,
            0,
            0,
            false,
            true,
            255,
            Some(&hover),
        );
        renderer.draw(
            &mut plain_after,
            &terminal,
            &damage,
            0,
            0,
            false,
            true,
            255,
            None,
        );
        assert_eq!(stale.pixels, plain_after.pixels);
    }

    fn render_row(bidi: bool, bytes: &[u8]) -> Option<(Canvas, u16)> {
        let config = FontConfig {
            bidi,
            ..FontConfig::default()
        };
        let mut renderer = Renderer::new(&config, 96.0, None, FontIndex::new()).ok()?;
        let theme = Theme::from_config(&crate::config::ColorsConfig::default()).ok()?;
        let mut terminal = Terminal::new(6, 1, 0, theme, crate::vt::CursorStyle::Block, false);
        crate::vt::Parser::new().advance(bytes, &mut terminal);
        let cell_width = renderer.cell_width();
        let mut canvas = Canvas::new(cell_width * 6, renderer.cell_height());
        let damage = terminal.take_damage();
        renderer.draw(
            &mut canvas,
            &terminal,
            &damage,
            0,
            0,
            false,
            true,
            255,
            None,
        );
        Some((canvas, cell_width))
    }

    #[test]
    fn shaped_words_are_returned_in_left_to_right_drawing_order() {
        let Ok(mut renderer) = Renderer::new(&FontConfig::default(), 96.0, None, FontIndex::new())
        else {
            return;
        };
        let text = "\u{645}\u{631}\u{62d}\u{628}\u{627}";
        let Some(font) = renderer.font_covering(text, 0) else {
            return;
        };
        let glyphs = renderer.shape_word(font, text).unwrap();
        let sources: Vec<usize> = glyphs.iter().map(|&(_, source)| source).collect();
        assert!(
            sources.windows(2).all(|pair| pair[0] >= pair[1]),
            "{sources:?}"
        );
        assert!(sources.first() > sources.last(), "{sources:?}");
    }

    #[test]
    fn rows_without_rtl_text_draw_the_same_with_rtl_text_on() {
        let bytes = b"\x1b[41mab\x1b[0m cd";
        let (Some((off, _)), Some((on, _))) = (render_row(false, bytes), render_row(true, bytes))
        else {
            return;
        };
        assert_eq!(off.pixels, on.pixels);
    }

    #[test]
    fn rtl_run_cells_are_mirrored_only_with_rtl_text_on() {
        let bytes = "\x1b[41m\u{5d0}\x1b[0m\u{5d1}\u{5d2}".as_bytes();
        let (Some((off, width)), Some((on, _))) =
            (render_row(false, bytes), render_row(true, bytes))
        else {
            return;
        };
        let at = |canvas: &Canvas, col: u16| canvas.pixels[(col * width) as usize];
        let red = at(&off, 0);
        assert_ne!(red, at(&off, 2));
        assert_eq!(at(&on, 2), red);
        assert_ne!(at(&on, 0), red);
    }

    #[test]
    fn search_highlights_use_a_readable_foreground() {
        assert_eq!(readable_on([240, 198, 116]), [0, 0, 0]);
        assert_eq!(readable_on([16, 16, 16]), [255, 255, 255]);
    }

    #[test]
    fn search_colours_do_not_follow_the_ansi_palette() {
        let mut colors = crate::config::ColorsConfig::default();
        colors.normal.yellow = Some("#000000".into());
        colors.bright.blue = Some("#000000".into());
        let theme = Theme::from_config(&colors).unwrap();
        assert_eq!(search_background(&theme, false), [0xf0, 0xc6, 0x74]);
        assert_eq!(search_background(&theme, true), [0x7a, 0xa6, 0xda]);
    }

    #[test]
    fn current_search_match_is_distinct_from_the_others() {
        let theme = Theme::from_config(&crate::config::ColorsConfig::default()).unwrap();
        let current = search_background(&theme, true);
        let other = search_background(&theme, false);
        let distance: u32 = current
            .iter()
            .zip(other)
            .map(|(left, right)| left.abs_diff(right) as u32)
            .sum();
        assert!(distance > 200, "{current:?} is too close to {other:?}");
    }

    #[test]
    fn style_index_maps_attributes() {
        assert_eq!(style_index(Attrs::default()), 0);
        assert_eq!(style_index(Attrs::BOLD), 1);
        assert_eq!(style_index(Attrs::ITALIC), 2);
        assert_eq!(style_index(Attrs::BOLD.union(Attrs::ITALIC)), 3);
    }
}
