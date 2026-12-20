use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use crossterm::{cursor::MoveTo, execute};
use dicom_core::{PrimitiveValue, Tag, VR, value::Value};
use dicom_dictionary_std::tags;
use dicom_object::{FileDicomObject, InMemDicomObject};
use flate2::{Compression, write::ZlibEncoder};
use ratatui::layout::Rect;

use crate::pixel_codec::{self, Codec, DecodedFrame, FrameColor, FrameLayout};

const IMAGE_ID: u32 = 100;
const PLACEMENT_ID: u32 = 100;
const UPLOAD_CHUNK_SIZE: usize = 4096;
/// Raw bytes per chunk; a multiple of 3, so only the last chunk's base64 has padding.
const UPLOAD_CHUNK_RAW: usize = UPLOAD_CHUNK_SIZE / 4 * 3;
/// Smaller images are sent uncompressed, compressing them does not pay off.
pub const MIN_COMPRESSED_UPLOAD_BYTES: usize = 16 * 1024;

/// A frame of a loaded file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageKey {
    pub file: String,
    pub frame: u32,
}

/// How image data is sent to the terminal; `auto` currently means `zlib`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ImageTransport {
    #[default]
    Auto,
    Direct,
    Zlib,
}

impl ImageTransport {
    pub fn compress(self) -> bool {
        matches!(self, Self::Auto | Self::Zlib)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UploadStats {
    pub width: u32,
    pub height: u32,
    pub raw_bytes: usize,
    /// Escape-sequence bytes written to the terminal.
    pub sent_bytes: usize,
    pub compressed: bool,
    /// Compression, base64 and building the escape sequences.
    pub prepare: Duration,
    pub write: Duration,
}

/// Reused between uploads so a playing cine allocates nothing per frame.
#[derive(Debug, Default)]
pub struct UploadBuffers {
    compressed: Vec<u8>,
    out: Vec<u8>,
}

/// An uploaded image; `width`/`height` are the logical (source pixel) size that zoom, pan and placements refer to,
/// the uploaded size is smaller for frames downscaled during playback.
#[derive(Debug)]
pub struct KittyImage {
    width: u32,
    height: u32,
    uploaded_width: u32,
    uploaded_height: u32,
    image_id: u32,
    placement_id: u32,
}

impl Default for KittyImage {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            uploaded_width: 0,
            uploaded_height: 0,
            image_id: IMAGE_ID,
            placement_id: PLACEMENT_ID,
        }
    }
}

impl KittyImage {
    pub fn new(width: u32, height: u32, uploaded: &RgbImage) -> Self {
        Self {
            width,
            height,
            uploaded_width: uploaded.width,
            uploaded_height: uploaded.height,
            ..Self::default()
        }
    }

    pub fn with_ids(self, image_id: u32, placement_id: u32) -> Self {
        Self {
            image_id,
            placement_id,
            ..self
        }
    }

    pub fn image_id(&self) -> u32 {
        self.image_id
    }

    /// Transmits `rgb` with a single write; the Kitty graphics protocol limits each escape code's payload to 4096
    /// bytes and allows only the `m` and `q` keys after the first chunk.
    pub fn upload(&self, rgb: &RgbImage, compress: bool, buffers: &mut UploadBuffers, out: &mut impl Write) -> io::Result<UploadStats> {
        assert!(rgb.width == self.uploaded_width && rgb.height == self.uploaded_height);
        assert!(rgb.rgb.len() == (rgb.width * rgb.height * 3) as usize);
        let start = Instant::now();
        let compressed = compress && rgb.rgb.len() >= MIN_COMPRESSED_UPLOAD_BYTES;
        let payload = if compressed {
            buffers.compressed.clear();
            let mut encoder = ZlibEncoder::new(&mut buffers.compressed, Compression::fast());
            encoder.write_all(&rgb.rgb)?;
            encoder.finish()?;
            &buffers.compressed[..]
        } else {
            &rgb.rgb[..]
        };

        let stream = &mut buffers.out;
        stream.clear();
        let chunks = payload.len().div_ceil(UPLOAD_CHUNK_RAW).max(1);
        stream.reserve(base64::encoded_len(payload.len(), true).unwrap_or(0) + chunks * 32);
        let format = if compressed { "f=24,o=z" } else { "f=24" };
        let mut raw_chunks = payload.chunks(UPLOAD_CHUNK_RAW);
        for index in 0..chunks {
            let more = u8::from(index + 1 < chunks);
            if index == 0 {
                write!(
                    stream,
                    "\x1b_Ga=t,{format},s={},v={},i={},q=2,m={more};",
                    rgb.width, rgb.height, self.image_id
                )?;
            } else {
                write!(stream, "\x1b_Gq=2,m={more};")?;
            }
            let chunk = raw_chunks.next().unwrap_or_default();
            let start = stream.len();
            stream.resize(start + base64::encoded_len(chunk.len(), true).unwrap_or(0), 0);
            STANDARD
                .encode_slice(chunk, &mut stream[start..])
                .map_err(|err| io::Error::other(err.to_string()))?;
            stream.extend_from_slice(b"\x1b\\");
        }
        let prepared = Instant::now();

        out.write_all(stream)?;
        out.flush()?;
        Ok(UploadStats {
            width: rgb.width,
            height: rgb.height,
            raw_bytes: rgb.rgb.len(),
            sent_bytes: stream.len(),
            compressed,
            prepare: prepared - start,
            write: prepared.elapsed(),
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn is_downscaled(&self) -> bool {
        (self.uploaded_width, self.uploaded_height) != (self.width, self.height)
    }

    /// Re-sending a placement with the same image and placement id replaces the previous one, so zoom and pan
    /// only need a new source rectangle and no re-upload.
    pub fn place(&self, out: &mut impl Write, area: Rect, cell_ratio: f64, view: ImageView) -> io::Result<()> {
        let Some(p) = compute_placement(self.width, self.height, area.width, area.height, cell_ratio, view) else {
            return Ok(());
        };
        let p = scale_source_rect(p, (self.width, self.height), (self.uploaded_width, self.uploaded_height));

        execute!(out, MoveTo(area.x + p.col, area.y + p.row))?;
        write!(
            out,
            "\x1b_Ga=p,i={},p={},x={},y={},w={},h={},c={},r={},C=1,q=2\x1b\\",
            self.image_id, self.placement_id, p.x, p.y, p.w, p.h, p.c, p.r,
        )?;

        out.flush()
    }

    pub fn hide(&self, out: &mut impl Write) -> io::Result<()> {
        write!(out, "\x1b_Ga=d,d=i,i={},p={}\x1b\\", self.image_id, self.placement_id)?;
        out.flush()
    }

    pub fn delete(&self, out: &mut impl Write) -> io::Result<()> {
        write!(out, "\x1b_Ga=d,d=I,i={}\x1b\\", self.image_id)?;

        out.flush()
    }
}

/// Maps the source rectangle of a placement from logical to uploaded pixels, keeping it inside the uploaded image.
pub fn scale_source_rect(p: Placement, logical: (u32, u32), uploaded: (u32, u32)) -> Placement {
    if logical == uploaded || logical.0 == 0 || logical.1 == 0 || uploaded.0 == 0 || uploaded.1 == 0 {
        return p;
    }
    let axis = |offset: u32, len: u32, logical: u32, uploaded: u32| {
        let scale = f64::from(uploaded) / f64::from(logical);
        let start = ((f64::from(offset) * scale).round() as u32).min(uploaded - 1);
        let end = ((f64::from(offset + len) * scale).round() as u32).clamp(start + 1, uploaded);
        (start, end - start)
    };
    let (x, w) = axis(p.x, p.w, logical.0, uploaded.0);
    let (y, h) = axis(p.y, p.h, logical.1, uploaded.1);
    Placement { x, y, w, h, ..p }
}

/// Largest size with the aspect ratio of `width` x `height` that fits into `max_width` x `max_height`, never larger
/// than the source.
pub fn fit_size(width: u32, height: u32, max_width: f64, max_height: f64) -> (u32, u32) {
    if width == 0 || height == 0 || !(max_width >= 1.0 && max_height >= 1.0) {
        return (width, height);
    }
    let scale = (max_width / f64::from(width)).min(max_height / f64::from(height));
    if scale >= 1.0 {
        return (width, height);
    }
    let scaled = |len: u32| ((f64::from(len) * scale).round() as u32).clamp(1, len);
    (scaled(width), scaled(height))
}

/// Area-average (box filter) downscale to `width` x `height` (at most the source size per axis).
pub fn downscale_rgb(image: &RgbImage, width: u32, height: u32) -> RgbImage {
    let (src_w, src_h) = (image.width as usize, image.height as usize);
    let (dst_w, dst_h) = (
        width.clamp(1, image.width.max(1)) as usize,
        height.clamp(1, image.height.max(1)) as usize,
    );
    if src_w == 0 || src_h == 0 || (dst_w, dst_h) == (src_w, src_h) {
        return RgbImage {
            width: image.width,
            height: image.height,
            rgb: image.rgb.clone(),
        };
    }
    let span = |index: usize, src: usize, dst: usize| {
        let start = index * src / dst;
        (start, ((index + 1) * src / dst).max(start + 1))
    };
    let columns: Vec<(usize, usize)> = (0..dst_w).map(|x| span(x, src_w, dst_w)).collect();
    let mut rgb = Vec::with_capacity(dst_w * dst_h * 3);
    let mut sums = vec![[0u32; 3]; dst_w];
    for y in 0..dst_h {
        let (row_start, row_end) = span(y, src_h, dst_h);
        sums.fill([0; 3]);
        for row in image.rgb[row_start * src_w * 3..row_end * src_w * 3].chunks_exact(src_w * 3) {
            let pixels = row.as_chunks::<3>().0;
            for (sum, &(start, end)) in sums.iter_mut().zip(&columns) {
                for pixel in &pixels[start..end] {
                    for (s, &p) in sum.iter_mut().zip(pixel) {
                        *s += u32::from(p);
                    }
                }
            }
        }
        let rows = (row_end - row_start) as u32;
        for (sum, &(start, end)) in sums.iter().zip(&columns) {
            let count = rows * (end - start) as u32;
            rgb.extend(sum.map(|s| ((s + count / 2) / count) as u8));
        }
    }
    RgbImage {
        width: dst_w as u32,
        height: dst_h as u32,
        rgb,
    }
}

/// Terminal cells are taller than wide; used when the terminal does not report its pixel size.
pub const DEFAULT_CELL_WIDTH_OVER_HEIGHT: f64 = 0.5;
pub const MAX_ZOOM: f64 = 32.0;

/// Width over height of one terminal cell, from the reported window pixel size if available.
pub fn cell_ratio(size: Option<crossterm::terminal::WindowSize>) -> f64 {
    cell_pixel_size(size.as_ref())
        .map(|(width, height)| width / height)
        .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
        .unwrap_or(DEFAULT_CELL_WIDTH_OVER_HEIGHT)
}

/// Width and height of one terminal cell in pixels; `None` if the terminal does not report its pixel size.
pub fn cell_pixel_size(size: Option<&crossterm::terminal::WindowSize>) -> Option<(f64, f64)> {
    size.filter(|s| s.width > 0 && s.height > 0 && s.columns > 0 && s.rows > 0)
        .map(|s| (f64::from(s.width) / f64::from(s.columns), f64::from(s.height) / f64::from(s.rows)))
}

/// Zoom 1 fits the whole image into the area; `pan_x`/`pan_y` move the center of the shown part away from the
/// image center, in image pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageView {
    pub zoom: f64,
    pub pan_x: f64,
    pub pan_y: f64,
}

impl Default for ImageView {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
        }
    }
}

/// Source rectangle `x, y, w, h` in image pixels shown in `c` x `r` cells at cell offset `col, row` of the area;
/// `pan_x`/`pan_y` are the pan values after clamping to the image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub col: u16,
    pub row: u16,
    pub c: u16,
    pub r: u16,
    pub pan_x: f64,
    pub pan_y: f64,
}

pub fn compute_placement(img_w: u32, img_h: u32, area_cols: u16, area_rows: u16, cell_ratio: f64, view: ImageView) -> Option<Placement> {
    if img_w == 0 || img_h == 0 || area_cols == 0 || area_rows == 0 || cell_ratio.is_nan() || cell_ratio <= 0.0 {
        return None;
    }
    let (cols, rows) = (f64::from(area_cols), f64::from(area_rows));
    let image_ratio = f64::from(img_w) / f64::from(img_h);
    let (fit_cols, fit_rows) = if image_ratio > cols * cell_ratio / rows {
        (cols, cols * cell_ratio / image_ratio)
    } else {
        (rows * image_ratio / cell_ratio, rows)
    };

    let zoom = if view.zoom.is_finite() {
        view.zoom.clamp(1.0, MAX_ZOOM)
    } else {
        1.0
    };
    let (x, w, c, pan_x) = visible_span(img_w, fit_cols * zoom, cols, view.pan_x);
    let (y, h, r, pan_y) = visible_span(img_h, fit_rows * zoom, rows, view.pan_y);

    Some(Placement {
        x,
        y,
        w,
        h,
        col: (area_cols - c) / 2,
        row: (area_rows - r) / 2,
        c,
        r,
        pan_x,
        pan_y,
    })
}

/// Smallest grid cell: 8 columns and 3 image rows plus the label row.
pub const MIN_GRID_CELL: (u16, u16) = (8, 4);

/// One cell of a thumbnail grid: the thumbnail is placed into `image`, its label goes into the row `label` below.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridCell {
    pub image: Rect,
    pub label: Rect,
}

/// Cells of one grid page; if `cells` has one cell more than `per_page`, that last cell is the "+N more" cell.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GridLayout {
    pub cells: Vec<GridCell>,
    pub per_page: usize,
    pub columns: usize,
}

impl GridLayout {
    pub fn pages(&self, count: usize) -> usize {
        if self.per_page == 0 {
            0
        } else {
            count.div_ceil(self.per_page).max(1)
        }
    }
}

/// Lays out `count` thumbnails in `area`, choosing the column count that gives the largest thumbnails (in pixel units,
/// using `cell_ratio`); ties prefer fewer empty cells. If they do not fit at the minimum cell size (or exceed
/// `max_cells`), the page holds as many cells as fit and its last cell is the "+N more" cell.
pub fn grid_layout(count: usize, area: Rect, cell_ratio: f64, max_cells: usize) -> GridLayout {
    let cell_ratio = if cell_ratio.is_finite() && cell_ratio > 0.0 {
        cell_ratio
    } else {
        DEFAULT_CELL_WIDTH_OVER_HEIGHT
    };
    let (min_w, min_h) = MIN_GRID_CELL;
    let capacity = (usize::from(area.width / min_w) * usize::from(area.height / min_h)).min(max_cells);
    if count == 0 || capacity == 0 {
        return GridLayout::default();
    }
    let (cells, per_page) = if count <= capacity {
        (count, count)
    } else {
        (capacity, (capacity - 1).max(1))
    };
    let mut best: Option<(f64, usize, usize)> = None;
    for columns in 1..=cells {
        let rows = cells.div_ceil(columns);
        let (cell_w, cell_h) = (usize::from(area.width) / columns, usize::from(area.height) / rows);
        if cell_w < usize::from(min_w) || cell_h < usize::from(min_h) {
            continue;
        }
        let score = ((cell_w - 1) as f64 * cell_ratio).min((cell_h - 1) as f64);
        let empty = columns * rows - cells;
        let better = best.is_none_or(|(best_score, best_empty, _)| {
            score > best_score + 1e-9 || ((score - best_score).abs() <= 1e-9 && empty < best_empty)
        });
        if better {
            best = Some((score, empty, columns));
        }
    }
    let Some((_, _, columns)) = best else {
        return GridLayout::default();
    };
    let rows = cells.div_ceil(columns);
    let (cell_w, cell_h) = (area.width / columns as u16, area.height / rows as u16);
    let left = area.x + (area.width - cell_w * columns as u16) / 2;
    let cells = (0..cells)
        .map(|index| {
            let (x, y) = (left + (index % columns) as u16 * cell_w, area.y + (index / columns) as u16 * cell_h);
            GridCell {
                image: Rect::new(x, y, cell_w - 1, cell_h - 1),
                label: Rect::new(x, y + cell_h - 1, cell_w - 1, 1),
            }
        })
        .collect();
    GridLayout { cells, per_page, columns }
}

/// Frame `frame` of `source` with its default window, downscaled to at most `max_px` on the long side.
pub fn thumbnail(source: PixelSource, frame: u32, max_px: u32, overlays: bool) -> Result<RgbImage, String> {
    let rgb = DecodedImage::from_dataset_frame(source, frame)?.to_rgb_with(overlays);
    let (width, height) = fit_size(rgb.width, rgb.height, f64::from(max_px), f64::from(max_px));
    Ok(if (width, height) == (rgb.width, rgb.height) {
        rgb
    } else {
        downscale_rgb(&rgb, width, height)
    })
}

/// Part of one image axis that is visible when the image is scaled to `scaled_cells` and the area has `area_cells`:
/// returns source offset, source length, shown cells and the clamped pan.
fn visible_span(img_len: u32, scaled_cells: f64, area_cells: f64, pan: f64) -> (u32, u32, u16, f64) {
    let img = f64::from(img_len);
    if scaled_cells <= area_cells {
        let cells = scaled_cells.round().clamp(1.0, area_cells) as u16;
        return (0, img_len, cells, 0.0);
    }
    let len = (img * area_cells / scaled_cells).round().clamp(1.0, img);
    let max_pan = (img - len) / 2.0;
    let pan = if pan.is_finite() { pan.clamp(-max_pan, max_pan) } else { 0.0 };
    let offset = (img / 2.0 + pan - len / 2.0).round().clamp(0.0, img - len);
    (offset as u32, len as u32, area_cells as u16, pan)
}

#[derive(Debug, PartialEq)]
pub struct RgbImage {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// Modality values (after the Modality LUT or Rescale Slope/Intercept) of one monochrome frame; for palette color
/// images the stored pixel values and for RGB images the interleaved samples scaled to 8 bit.
#[derive(Debug, Clone, PartialEq)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub values: Vec<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub center: f64,
    pub width: f64,
}

/// One channel of a palette color lookup table, already reduced to 8 bit.
#[derive(Debug, Clone, PartialEq)]
pub struct Lut {
    pub first_mapped: i32,
    pub entries: Vec<u8>,
}

impl Lut {
    /// Stored values below the first mapped value use the first entry, values beyond the table the last one
    /// (PS3.3 C.7.6.3.1.5).
    fn lookup(&self, value: f32) -> u8 {
        self.entries[lut_index(f64::from(value), self.first_mapped, self.entries.len())]
    }
}

/// Inputs below the first mapped value use the first entry, inputs beyond the table the last one (PS3.3 C.11.1.1.1,
/// C.11.2.1.1).
fn lut_index(value: f64, first_mapped: i32, len: usize) -> usize {
    let index = value.floor() - f64::from(first_mapped);
    index.clamp(0.0, len as f64 - 1.0) as usize
}

/// Modality LUT (PS3.3 C.11.1) or VOI LUT (C.11.2) with entries of `bits` bits.
#[derive(Debug, Clone, PartialEq)]
pub struct LutTable {
    first_mapped: i32,
    bits: u32,
    entries: Vec<u16>,
}

impl LutTable {
    fn lookup(&self, value: f64) -> u16 {
        self.entries[lut_index(value, self.first_mapped, self.entries.len())]
    }

    /// Some writers declare more VOI LUT output bits than they use (typically 16 declared, 12 used), which would
    /// show the image far too dark. Like common viewers, a VOI LUT whose top bit is never set is scaled by the
    /// smallest bit depth (at least 8) that holds its maximum entry. Not applied to Modality LUTs, whose output is
    /// a modality value, nor to palettes.
    fn with_effective_voi_bits(mut self) -> Self {
        let max_entry = u32::from(self.entries.iter().copied().max().unwrap_or(0));
        if self.bits > 8 && max_entry < 1 << (self.bits - 1) {
            self.bits = (u32::BITS - max_entry.leading_zeros()).max(8);
        }
        self
    }

    /// Scales the output range 0..2^bits-1 to 8-bit gray.
    fn lookup_gray(&self, value: f64) -> u8 {
        let max = (1u32 << self.bits) - 1;
        let entry = u32::from(self.lookup(value)).min(max);
        (f64::from(entry) * 255.0 / f64::from(max)).round() as u8
    }
}

enum LutError {
    Bits(u16),
    TooShort,
}

/// Reads a LUT from its descriptor (number of entries with 0 meaning 65536, first mapped value, bits per entry) and
/// its data (PS3.3 C.7.6.3.1.5, C.11.1.1.1, C.11.2.1.1).
fn read_lut_table(descriptor: &[u16], data: &PrimitiveValue, signed: bool) -> Result<LutTable, LutError> {
    let len = if descriptor[0] == 0 { 65536 } else { usize::from(descriptor[0]) };
    let first_mapped = if signed {
        i32::from(descriptor[1] as i16)
    } else {
        i32::from(descriptor[1])
    };
    let entries: Vec<u16> = match descriptor[2] {
        8 => {
            let bytes: Vec<u8> = match data {
                PrimitiveValue::U8(b) => b.to_vec(),
                other => u16_words(other).iter().flat_map(|w| w.to_le_bytes()).collect(),
            };
            // Some writers store one 8-bit entry per 16-bit word instead of packing two per word.
            if bytes.len() >= 2 * len {
                bytes.iter().step_by(2).take(len).map(|&b| u16::from(b)).collect()
            } else {
                bytes.into_iter().take(len).map(u16::from).collect()
            }
        }
        9..=16 => u16_words(data).into_iter().take(len).collect(),
        bits => return Err(LutError::Bits(bits)),
    };
    if entries.len() < len {
        return Err(LutError::TooShort);
    }
    Ok(LutTable {
        first_mapped,
        bits: u32::from(descriptor[2]),
        entries,
    })
}

/// Item of a Modality LUT Sequence or VOI LUT Sequence; `signed` is the interpretation of the first mapped value if
/// its VR is not SS.
fn lut_from_item(item: &InMemDicomObject, signed: bool) -> Result<LutTable, String> {
    let descriptor = item.element(tags::LUT_DESCRIPTOR).ok();
    let signed = signed || descriptor.is_some_and(|e| e.vr() == VR::SS);
    let descriptor = descriptor
        .and_then(|e| e.value().primitive().map(u16_words))
        .filter(|d| d.len() >= 3)
        .ok_or("missing LUT Descriptor")?;
    let data = item
        .element(tags::LUT_DATA)
        .ok()
        .and_then(|e| e.value().primitive())
        .ok_or("missing LUT Data")?;
    read_lut_table(&descriptor, data, signed).map_err(|e| match e {
        LutError::Bits(bits) => format!("{bits} bits per entry"),
        LutError::TooShort => "LUT Data too short".to_string(),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct PaletteLut {
    pub red: Lut,
    pub green: Lut,
    pub blue: Lut,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ColorModel {
    Monochrome,
    Palette(Arc<PaletteLut>),
    Rgb,
    /// YBR_FULL or YBR_FULL_422; 4:2:2 pixel pairs are already expanded when decoding.
    YbrFull,
}

impl ColorModel {
    /// Window/level only applies to monochrome images.
    pub fn is_color(&self) -> bool {
        !matches!(self, ColorModel::Monochrome)
    }
}

/// VOI LUT Function (0028,1056), PS3.3 C.11.2.1.2 and C.11.2.1.3.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum VoiFunction {
    #[default]
    Linear,
    LinearExact,
    Sigmoid,
}

const COLOR_WINDOW: Window = Window {
    center: 128.0,
    width: 256.0,
};

/// Budget for decoded frames of one file; frames beyond it are decoded again on every use.
pub const FRAME_CACHE_BYTES: usize = 4 << 30;

/// Decompressed frames of encapsulated pixel data, kept for frame steps and cine.
#[derive(Debug)]
pub struct FrameCache {
    frames: RefCell<HashMap<u32, Arc<DecodedFrame>>>,
    bytes: Cell<usize>,
    budget: usize,
}

impl Default for FrameCache {
    fn default() -> Self {
        Self::with_budget(FRAME_CACHE_BYTES)
    }
}

impl FrameCache {
    pub fn with_budget(budget: usize) -> Self {
        Self {
            frames: RefCell::default(),
            bytes: Cell::new(0),
            budget,
        }
    }

    fn get(&self, frame_index: u32) -> Option<Arc<DecodedFrame>> {
        self.frames.borrow().get(&frame_index).cloned()
    }

    fn insert(&self, frame_index: u32, frame: &Arc<DecodedFrame>) {
        let bytes = self.bytes.get() + frame.byte_size();
        if bytes <= self.budget {
            self.bytes.set(bytes);
            self.frames.borrow_mut().insert(frame_index, frame.clone());
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.frames.borrow().len()
    }
}

/// Dataset of a shown image with the transfer syntax its pixel data is encoded in.
#[derive(Debug, Clone, Copy)]
pub struct PixelSource<'a> {
    pub dataset: &'a InMemDicomObject,
    pub transfer_syntax: &'a str,
    pub cache: Option<&'a FrameCache>,
}

impl<'a> PixelSource<'a> {
    pub fn file(file: &'a FileDicomObject<InMemDicomObject>, cache: Option<&'a FrameCache>) -> Self {
        Self {
            dataset: file,
            transfer_syntax: file.meta().transfer_syntax(),
            cache,
        }
    }

    #[cfg(test)]
    pub fn native(dataset: &'a InMemDicomObject) -> Self {
        Self {
            dataset,
            transfer_syntax: dicom_dictionary_std::uids::EXPLICIT_VR_LITTLE_ENDIAN,
            cache: None,
        }
    }

    /// Codec of encapsulated pixel data, `None` for native pixel data or an unsupported transfer syntax.
    fn codec(&self) -> Option<Codec> {
        let encapsulated = self
            .dataset
            .element(tags::PIXEL_DATA)
            .is_ok_and(|e| matches!(e.value(), Value::PixelSequence(_)));
        encapsulated.then(|| pixel_codec::codec_for(self.transfer_syntax).ok()).flatten()
    }
}

/// A decoded frame together with the presentation state needed to re-window it without decoding again.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedImage {
    pub frame: RawFrame,
    pub window: Window,
    /// Window from the dataset or, if missing, from the frame's min/max.
    pub default_window: Window,
    pub invert: bool,
    pub color: ColorModel,
    pub voi_function: VoiFunction,
    /// VOI LUT from the dataset, only set if the dataset has no window (the window takes precedence, PS3.3 C.11.2
    /// allows either); `default_window` then comes from min/max and is where the W/L keys start.
    pub voi_lut: Option<Arc<LutTable>>,
    /// Dataset features that are ignored, e.g. an invalid VOI LUT; the image is shown anyway.
    pub note: Option<String>,
    /// Overlay planes (60xx) of this frame, drawn over the windowed image by `to_rgb`.
    pub overlays: Vec<OverlayLayer>,
}

impl DecodedImage {
    pub fn from_dataset_frame(source: PixelSource, frame_index: u32) -> Result<Self, String> {
        let dataset = source.dataset;
        let color = color_model(source)?;
        let mut notes = Vec::new();
        if color.is_color() {
            let frame = decode_frame_for(source, frame_index, &color, &mut notes)?;
            let overlays = frame_overlays(source, frame_index, &mut notes);
            return Ok(Self {
                frame,
                window: COLOR_WINDOW,
                default_window: COLOR_WINDOW,
                invert: false,
                color,
                voi_function: VoiFunction::Linear,
                voi_lut: None,
                note: joined_notes(notes),
                overlays,
            });
        }

        let frame = decode_monochrome_frame(source, frame_index, &mut notes)?;
        let (voi, _) = frame_voi(dataset, frame_index, &mut notes);
        let overlays = frame_overlays(source, frame_index, &mut notes);
        let (window, voi_function) = voi.window.unwrap_or_else(|| {
            (
                min_max_fallback_window(frame_index, &frame, || decode_frame(source, 0)),
                VoiFunction::Linear,
            )
        });
        Ok(Self {
            frame,
            window,
            default_window: window,
            invert: is_monochrome1(dataset),
            color,
            voi_function,
            voi_lut: voi.lut,
            note: joined_notes(notes),
            overlays,
        })
    }

    /// Decodes another frame of the same dataset and keeps the current and default window, unless the VOI comes
    /// from the per-frame functional groups: then the frame's window or VOI LUT becomes the default and, if the
    /// window was not adjusted, also the current one. A frame without a window of its own gets the file-stable
    /// min/max fallback window as default (and its VOI LUT, if any), never the previous frame's window, so the
    /// default is the same as with `from_dataset_frame`.
    pub fn with_frame(&self, source: PixelSource, frame_index: u32) -> Result<Self, String> {
        let dataset = source.dataset;
        let mut next = Self {
            frame: decode_frame_for(source, frame_index, &self.color, &mut Vec::new())?,
            window: self.window,
            default_window: self.default_window,
            invert: self.invert,
            color: self.color.clone(),
            voi_function: self.voi_function,
            voi_lut: self.voi_lut.clone(),
            note: self.note.clone(),
            overlays: frame_overlays(source, frame_index, &mut Vec::new()),
        };
        if !self.color.is_color()
            && let (voi, true) = frame_voi(dataset, frame_index, &mut Vec::new())
        {
            let default = voi.window.unwrap_or_else(|| {
                (
                    min_max_fallback_window(frame_index, &next.frame, || decode_frame(source, 0)),
                    VoiFunction::Linear,
                )
            });
            if self.window == self.default_window {
                (next.window, next.voi_function) = default;
            }
            next.default_window = default.0;
            next.voi_lut = voi.lut;
        }
        Ok(next)
    }

    /// The VOI LUT is shown while the window is the default one; changing the window with the W/L keys switches to
    /// the window and resetting it switches back.
    pub fn uses_voi_lut(&self) -> bool {
        self.voi_lut.is_some() && self.window == self.default_window
    }

    #[cfg(test)]
    pub fn to_rgb(&self) -> RgbImage {
        self.to_rgb_with(true)
    }

    pub fn to_rgb_with(&self, overlays: bool) -> RgbImage {
        let mut rgb: Vec<u8> = match &self.color {
            ColorModel::Monochrome => {
                let gray = match self.voi_lut.as_deref().filter(|_| self.uses_voi_lut()) {
                    Some(lut) => apply_voi_lut(&self.frame, lut, self.invert),
                    None => apply_window(&self.frame, self.window, self.voi_function, self.invert),
                };
                gray.into_iter().flat_map(|g| [g, g, g]).collect()
            }
            ColorModel::Palette(lut) => self
                .frame
                .values
                .iter()
                .flat_map(|&v| [lut.red.lookup(v), lut.green.lookup(v), lut.blue.lookup(v)])
                .collect(),
            ColorModel::Rgb | ColorModel::YbrFull => self.frame.values.iter().map(|&v| v.clamp(0.0, 255.0) as u8).collect(),
        };
        if overlays {
            for layer in &self.overlays {
                let color = layer.color();
                for &pixel in &layer.pixels {
                    let start = pixel as usize * 3;
                    if let Some(cell) = rgb.get_mut(start..start + 3) {
                        cell.copy_from_slice(&color);
                    }
                }
            }
        }
        RgbImage {
            width: self.frame.width,
            height: self.frame.height,
            rgb,
        }
    }
}

const OVERLAY_COLORS: [[u8; 3]; 4] = [[255, 255, 0], [0, 255, 255], [255, 0, 255], [0, 255, 0]];

/// Image pixels (row-major indices) set by one overlay group for one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayLayer {
    pub group: u16,
    pub pixels: Vec<u32>,
}

impl OverlayLayer {
    pub fn color(&self) -> [u8; 3] {
        OVERLAY_COLORS[usize::from((self.group - 0x6000) / 2) % OVERLAY_COLORS.len()]
    }
}

/// Overlay planes of the Overlay Plane Module (PS3.3 C.9.2) that apply to `frame_index`; invalid planes are skipped
/// with a note.
fn frame_overlays(source: PixelSource, frame_index: u32, notes: &mut Vec<String>) -> Vec<OverlayLayer> {
    let dataset = source.dataset;
    let (Some(width), Some(height)) = (optional_uint(dataset, tags::COLUMNS), optional_uint(dataset, tags::ROWS)) else {
        return Vec::new();
    };
    (0x6000u16..=0x601E)
        .step_by(2)
        .filter(|&group| has_attribute(dataset, Tag(group, 0x0010)) || has_attribute(dataset, Tag(group, 0x3000)))
        .filter_map(|group| match overlay_pixels(source, group, (width, height), frame_index) {
            Ok(pixels) => pixels.map(|pixels| OverlayLayer { group, pixels }),
            Err(e) => {
                notes.push(format!("overlay {group:04X}: {e}"));
                None
            }
        })
        .collect()
}

/// Rows and columns of the image covered by an overlay of `len` rows (or columns) starting at the 1-based `origin`.
fn overlay_span(origin: i64, len: u32, image_len: u32) -> std::ops::Range<i64> {
    let start = (1 - origin).max(0);
    let end = i64::from(len).min(i64::from(image_len) - (origin - 1));
    start..end.max(start)
}

fn overlay_pixels(source: PixelSource, group: u16, (width, height): (u32, u32), frame_index: u32) -> Result<Option<Vec<u32>>, String> {
    let dataset = source.dataset;
    let rows = optional_uint(dataset, Tag(group, 0x0010)).ok_or("missing OverlayRows")?;
    let columns = optional_uint(dataset, Tag(group, 0x0011)).ok_or("missing OverlayColumns")?;
    let origin = match dataset.element(Tag(group, 0x0050)).map(|e| e.to_multi_int::<i32>()) {
        Err(_) => [1, 1],
        Ok(Ok(values)) if values.len() == 2 => [values[0], values[1]],
        Ok(_) => return Err("invalid OverlayOrigin".to_string()),
    };
    let (origin_row, origin_column) = (i64::from(origin[0]), i64::from(origin[1]));
    let spans = (overlay_span(origin_row, rows, height), overlay_span(origin_column, columns, width));
    let image_index = |y: i64, x: i64| ((origin_row - 1 + y) * i64::from(width) + origin_column - 1 + x) as u32;

    let Ok(data) = dataset.element(Tag(group, 0x3000)) else {
        let bits = embedded_overlay_bits(source, group, frame_index)?;
        let mut pixels = Vec::new();
        for y in spans.0.clone() {
            for x in spans.1.clone() {
                let index = image_index(y, x);
                if bits(index as usize) {
                    pixels.push(index);
                }
            }
        }
        return Ok(Some(pixels));
    };

    let overlay_frames = optional_uint(dataset, Tag(group, 0x0015));
    let frame_origin = optional_uint(dataset, Tag(group, 0x0051));
    let overlay_frame = match (overlay_frames, frame_origin) {
        // Without these Type 1C attributes the overlay has one frame; it is shown on every frame of the image.
        (None, None) => 0,
        _ => match frame_index.checked_sub(frame_origin.unwrap_or(1).max(1) - 1) {
            Some(k) if k < overlay_frames.unwrap_or(1) => k,
            _ => return Ok(None),
        },
    };
    let bytes: std::borrow::Cow<[u8]> = match data.value().primitive() {
        Some(PrimitiveValue::U8(bytes)) => std::borrow::Cow::Borrowed(bytes),
        Some(PrimitiveValue::U16(words)) => words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        _ => return Err("invalid OverlayData".to_string()),
    };
    let plane = u64::from(rows) * u64::from(columns);
    let needed = plane * u64::from(overlay_frames.unwrap_or(1).max(1));
    if (bytes.len() as u64) * 8 < needed {
        return Err(format!(
            "OverlayData too short ({} bytes, {} needed)",
            bytes.len(),
            needed.div_ceil(8)
        ));
    }
    let offset = plane * u64::from(overlay_frame);
    let mut pixels = Vec::new();
    for y in spans.0 {
        for x in spans.1.clone() {
            let bit = offset + y as u64 * u64::from(columns) + x as u64;
            if bytes[(bit / 8) as usize] >> (bit % 8) & 1 != 0 {
                pixels.push(image_index(y, x));
            }
        }
    }
    Ok(Some(pixels))
}

/// Retired embedded overlay: bit OverlayBitPosition of each pixel cell outside the stored bits; native monochrome
/// pixel data only.
fn embedded_overlay_bits(source: PixelSource, group: u16, frame_index: u32) -> Result<impl Fn(usize) -> bool, String> {
    let dataset = source.dataset;
    let layout = pixel_layout(dataset)?;
    let bits_allocated = optional_uint(dataset, Tag(group, 0x0100)).ok_or("missing OverlayData")?;
    let bit_position = optional_uint(dataset, Tag(group, 0x0102)).unwrap_or(0);
    if bits_allocated != layout.bits_allocated {
        return Err("missing OverlayData".to_string());
    }
    let low_stored_bit = layout.high_bit + 1 - layout.bits_stored;
    if bit_position >= layout.bits_allocated || (low_stored_bit..=layout.high_bit).contains(&bit_position) {
        return Err(format!("embedded overlay bit {bit_position} not supported"));
    }
    let Some(Value::Primitive(pixels)) = dataset.element(tags::PIXEL_DATA).ok().map(|e| e.value()) else {
        return Err("embedded overlay in compressed pixel data not supported".to_string());
    };
    if layout.samples_per_pixel != 1 {
        return Err("embedded overlay in a color image not supported".to_string());
    }
    let samples = native_frame_samples(dataset, &layout, pixels, frame_index)?;
    let RawSamples::Owned(raw) = samples.raw else {
        return Err("embedded overlay not supported".to_string());
    };
    Ok(move |index: usize| raw.get(index).is_some_and(|&value| value >> bit_position & 1 != 0))
}

fn joined_notes(notes: Vec<String>) -> Option<String> {
    (!notes.is_empty()).then(|| notes.join("; "))
}

fn optional_uint(dataset: &InMemDicomObject, tag: Tag) -> Option<u32> {
    dataset.element(tag).ok().and_then(|e| e.to_int::<u32>().ok())
}

fn optional_float(dataset: &InMemDicomObject, tag: Tag) -> Option<f64> {
    dataset
        .element(tag)
        .ok()
        .and_then(|e| e.to_float64().ok())
        .filter(|v| v.is_finite())
}

fn optional_str(dataset: &InMemDicomObject, tag: Tag) -> Option<String> {
    let value = dataset.element(tag).ok()?.to_str().ok()?;
    Some(value.trim().to_string()).filter(|v| !v.is_empty())
}

/// First value of a possibly multi-valued DS element such as Window Center.
fn first_float(dataset: &InMemDicomObject, tag: Tag) -> Option<f64> {
    let text = dataset.element(tag).ok()?.to_str().ok()?;
    text.split('\\').next()?.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

fn first_item(dataset: &InMemDicomObject, tag: Tag) -> Option<&InMemDicomObject> {
    dataset.element(tag).ok()?.items()?.first()
}

/// Attributes that enhanced multi-frame objects keep in a functional group macro instead of the top level
/// (PS3.3 C.7.6.16): top level first, then the shared functional groups, then the frame's per-frame group.
/// Returns the item holding them and whether it is per-frame. Without top-level or shared attributes the result
/// counts as per-frame as soon as the file has per-frame groups, even if this frame's group lacks the macro, so
/// such a frame does not inherit the previous frame's values when stepping.
fn attribute_source<'a>(
    dataset: &'a InMemDicomObject,
    top_level: &[Tag],
    macro_tag: Tag,
    frame_index: u32,
) -> (&'a InMemDicomObject, bool) {
    if top_level.iter().any(|&tag| has_attribute(dataset, tag)) {
        return (dataset, false);
    }
    if let Some(item) = first_item(dataset, tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE).and_then(|group| first_item(group, macro_tag)) {
        return (item, false);
    }
    let Some(groups) = dataset
        .element(tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
        .ok()
        .and_then(|e| e.items())
    else {
        return (dataset, false);
    };
    match groups.get(frame_index as usize).and_then(|group| first_item(group, macro_tag)) {
        Some(item) => (item, true),
        None => (dataset, !groups.is_empty()),
    }
}

/// Empty sequences count as missing.
fn has_attribute(dataset: &InMemDicomObject, tag: Tag) -> bool {
    dataset.element(tag).is_ok_and(|e| e.items().is_none_or(|items| !items.is_empty()))
}

fn voi_source(dataset: &InMemDicomObject, frame_index: u32) -> (&InMemDicomObject, bool) {
    attribute_source(
        dataset,
        &[tags::WINDOW_CENTER, tags::WINDOW_WIDTH, tags::VOILUT_SEQUENCE],
        tags::FRAME_VOILUT_SEQUENCE,
        frame_index,
    )
}

fn modality_source(dataset: &InMemDicomObject, frame_index: u32) -> &InMemDicomObject {
    let top_level = [tags::RESCALE_SLOPE, tags::RESCALE_INTERCEPT, tags::MODALITY_LUT_SEQUENCE];
    attribute_source(dataset, &top_level, tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE, frame_index).0
}

enum ModalityTransform {
    Rescale { slope: f64, intercept: f64 },
    Lut(LutTable),
}

/// A Modality LUT replaces Rescale Slope/Intercept (PS3.3 C.11.1); its first mapped value is a stored pixel value.
fn modality_transform(dataset: &InMemDicomObject, frame_index: u32, notes: &mut Vec<String>) -> ModalityTransform {
    let source = modality_source(dataset, frame_index);
    if let Some(item) = first_item(source, tags::MODALITY_LUT_SEQUENCE) {
        match lut_from_item(item, is_signed(dataset)) {
            Ok(lut) => return ModalityTransform::Lut(lut),
            Err(e) => notes.push(format!("Modality LUT not supported ({e}), using rescale slope/intercept")),
        }
    }
    ModalityTransform::Rescale {
        slope: optional_float(source, tags::RESCALE_SLOPE).unwrap_or(1.0),
        intercept: optional_float(source, tags::RESCALE_INTERCEPT).unwrap_or(0.0),
    }
}

/// The VOI LUT's first mapped value is a modality value, signed if the modality output can be negative
/// (PS3.3 C.11.2.1.1).
fn modality_can_be_negative(dataset: &InMemDicomObject, frame_index: u32) -> bool {
    let source = modality_source(dataset, frame_index);
    if has_items(source, tags::MODALITY_LUT_SEQUENCE) {
        return false;
    }
    let slope = optional_float(source, tags::RESCALE_SLOPE).unwrap_or(1.0);
    let intercept = optional_float(source, tags::RESCALE_INTERCEPT).unwrap_or(0.0);
    is_signed(dataset) || slope < 0.0 || intercept < 0.0
}

struct FrameVoi {
    window: Option<(Window, VoiFunction)>,
    /// Only set if there is no window.
    lut: Option<Arc<LutTable>>,
}

/// VOI of the frame and whether it comes from the per-frame functional groups.
fn frame_voi(dataset: &InMemDicomObject, frame_index: u32, notes: &mut Vec<String>) -> (FrameVoi, bool) {
    let (source, per_frame) = voi_source(dataset, frame_index);
    let window = voi_from(source, notes);
    let lut = if window.is_none() {
        voi_lut_from(source, modality_can_be_negative(dataset, frame_index), notes)
    } else {
        None
    };
    (FrameVoi { window, lut }, per_frame)
}

fn voi_lut_from(voi: &InMemDicomObject, signed: bool, notes: &mut Vec<String>) -> Option<Arc<LutTable>> {
    let items = voi.element(tags::VOILUT_SEQUENCE).ok()?.items()?;
    match lut_from_item(items.first()?, signed) {
        Ok(lut) => {
            let lut = lut.with_effective_voi_bits();
            if items.len() > 1 {
                notes.push(format!("{} VOI LUTs, using the first", items.len()));
            }
            Some(Arc::new(lut))
        }
        Err(e) => {
            notes.push(format!("VOI LUT not supported ({e}), using W/L"));
            None
        }
    }
}

/// Window and VOI LUT Function from `voi`; `None` if there is no valid window.
fn voi_from(voi: &InMemDicomObject, notes: &mut Vec<String>) -> Option<(Window, VoiFunction)> {
    let voi_function = match optional_str(voi, tags::VOILUT_FUNCTION).as_deref() {
        None | Some("LINEAR") => VoiFunction::Linear,
        Some("LINEAR_EXACT") => VoiFunction::LinearExact,
        Some("SIGMOID") => VoiFunction::Sigmoid,
        Some(other) => {
            notes.push(format!("VOI LUT function {other} not supported, using LINEAR"));
            VoiFunction::Linear
        }
    };
    window_from_dataset(voi, voi_function).map(|window| (window, voi_function))
}

pub fn number_of_frames(dataset: &InMemDicomObject) -> u32 {
    optional_uint(dataset, tags::NUMBER_OF_FRAMES).filter(|&n| n >= 1).unwrap_or(1)
}

fn is_monochrome1(dataset: &InMemDicomObject) -> bool {
    optional_str(dataset, tags::PHOTOMETRIC_INTERPRETATION).as_deref() == Some("MONOCHROME1")
}

fn has_items(dataset: &InMemDicomObject, tag: Tag) -> bool {
    dataset
        .element(tag)
        .ok()
        .and_then(|e| e.items())
        .is_some_and(|items| !items.is_empty())
}

fn is_signed(dataset: &InMemDicomObject) -> bool {
    optional_uint(dataset, tags::PIXEL_REPRESENTATION) == Some(1)
}

/// Color model of the decoded samples: lossy JPEG color frames are already RGB, other decoders keep the stored
/// photometric interpretation.
pub fn color_model(source: PixelSource) -> Result<ColorModel, String> {
    let dataset = source.dataset;
    let samples_per_pixel = optional_uint(dataset, tags::SAMPLES_PER_PIXEL).unwrap_or(1);
    let photometric = optional_str(dataset, tags::PHOTOMETRIC_INTERPRETATION);
    let decoded_as_rgb = source.codec().is_some_and(|codec| codec.converts_to_rgb(samples_per_pixel));
    match (samples_per_pixel, photometric.as_deref()) {
        (1, Some("PALETTE COLOR")) => Ok(ColorModel::Palette(Arc::new(palette_from_dataset(dataset)?))),
        (1, _) => Ok(ColorModel::Monochrome),
        (3, Some("RGB" | "YBR_FULL" | "YBR_FULL_422" | "YBR_PARTIAL_422" | "YBR_PARTIAL_420")) if decoded_as_rgb => Ok(ColorModel::Rgb),
        (3, Some("RGB")) => Ok(ColorModel::Rgb),
        (3, Some("YBR_FULL" | "YBR_FULL_422")) => Ok(ColorModel::YbrFull),
        (3, Some(other @ ("YBR_PARTIAL_422" | "YBR_PARTIAL_420" | "YBR_ICT" | "YBR_RCT"))) => Err(format!(
            "Image not supported: photometric interpretation {other} (only used with compressed or retired encodings)"
        )),
        (3, other) => Err(format!(
            "Image not supported: photometric interpretation {}",
            other.unwrap_or("missing")
        )),
        (n, _) => Err(format!("Image not supported: {n} samples per pixel")),
    }
}

fn palette_from_dataset(dataset: &InMemDicomObject) -> Result<PaletteLut, String> {
    let signed = is_signed(dataset);
    let channel = |descriptor: Tag, data: Tag, segmented: Tag, name: &str| -> Result<Lut, String> {
        lut_from_dataset(dataset, [descriptor, data, segmented], name, signed)
    };
    Ok(PaletteLut {
        red: channel(
            tags::RED_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
            tags::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            tags::SEGMENTED_RED_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            "Red",
        )?,
        green: channel(
            tags::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
            tags::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            tags::SEGMENTED_GREEN_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            "Green",
        )?,
        blue: channel(
            tags::BLUE_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
            tags::BLUE_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            tags::SEGMENTED_BLUE_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            "Blue",
        )?,
    })
}

/// Reads one palette channel (PS3.3 C.7.6.3.1.5/6): the descriptor holds the number of entries (0 means 65536),
/// the first mapped stored value (signed like the pixels) and the bits per entry.
fn lut_from_dataset(
    dataset: &InMemDicomObject,
    [descriptor_tag, data_tag, segmented_tag]: [Tag; 3],
    name: &str,
    signed: bool,
) -> Result<Lut, String> {
    let words = |tag: Tag| dataset.element(tag).ok().and_then(|e| e.value().primitive().map(u16_words));
    let descriptor = words(descriptor_tag)
        .filter(|d| d.len() >= 3)
        .ok_or_else(|| format!("Image not supported: missing {name} Palette Color Lookup Table Descriptor"))?;
    let Some(data) = dataset.element(data_tag).ok().and_then(|e| e.value().primitive()) else {
        return Err(if dataset.element(segmented_tag).is_ok() {
            "Image not supported: segmented palette color LUT".to_string()
        } else {
            format!("Image not supported: missing {name} Palette Color Lookup Table Data")
        });
    };

    let shift = match descriptor[2] {
        16 => 8,
        8 => 0,
        bits => return Err(format!("Image not supported: palette color LUT with {bits} bits per entry")),
    };
    let table =
        read_lut_table(&descriptor, data, signed).map_err(|_| format!("Image not supported: {name} palette color LUT data too short"))?;
    Ok(Lut {
        first_mapped: table.first_mapped,
        entries: table.entries.iter().map(|&e| (e >> shift) as u8).collect(),
    })
}

/// Values as 16-bit words; US/SS descriptors may also arrive as raw little endian bytes (e.g. VR UN).
fn u16_words(value: &PrimitiveValue) -> Vec<u16> {
    match value {
        PrimitiveValue::U16(v) => v.to_vec(),
        PrimitiveValue::I16(v) => v.iter().map(|&v| v as u16).collect(),
        PrimitiveValue::U8(b) => b.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect(),
        other => other
            .to_multi_int::<i64>()
            .unwrap_or_default()
            .into_iter()
            .map(|v| v as u16)
            .collect(),
    }
}

struct StoredFrame {
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    bits_stored: u32,
    signed: bool,
    /// Interleaved samples, sign-extended if PixelRepresentation is 1.
    values: Vec<i32>,
}

fn decode_frame_for(source: PixelSource, frame_index: u32, color: &ColorModel, notes: &mut Vec<String>) -> Result<RawFrame, String> {
    if !color.is_color() {
        return decode_monochrome_frame(source, frame_index, notes);
    }
    let stored = decode_stored_frame(source, frame_index, notes)?;
    let values = match color {
        ColorModel::Rgb => stored
            .values
            .iter()
            .map(|&v| color_sample_to_8_bit(v, &stored).round() as f32)
            .collect(),
        ColorModel::YbrFull => stored
            .values
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|ybr| ybr_full_to_rgb(ybr.map(|v| color_sample_to_8_bit(v, &stored))))
            .collect(),
        _ => stored.values.iter().map(|&v| v as f32).collect(),
    };
    Ok(RawFrame {
        width: stored.width,
        height: stored.height,
        values,
    })
}

/// Scales a color sample to 0..=255. Signed samples (PixelRepresentation 1, not allowed for color images by most
/// IODs) are offset by half the range, so a signed Cb/Cr of 0 maps to the neutral 128 of the YBR formulas.
fn color_sample_to_8_bit(value: i32, stored: &StoredFrame) -> f64 {
    let max = f64::from((1u32 << stored.bits_stored) - 1);
    let offset = if stored.signed { 1i32 << (stored.bits_stored - 1) } else { 0 };
    f64::from((value + offset).max(0)) * 255.0 / max
}

/// PS3.3 C.7.6.3.1.2, inverse of the YBR_FULL equations.
fn ybr_full_to_rgb([y, cb, cr]: [f64; 3]) -> [f32; 3] {
    let (cb, cr) = (cb - 128.0, cr - 128.0);
    [y + 1.402 * cr, y - 0.344136 * cb - 0.714136 * cr, y + 1.772 * cb].map(|v| v.round().clamp(0.0, 255.0) as f32)
}

/// Decodes one frame of monochrome pixel data into modality values.
pub fn decode_frame(source: PixelSource, frame_index: u32) -> Result<RawFrame, String> {
    decode_monochrome_frame(source, frame_index, &mut Vec::new())
}

fn decode_monochrome_frame(source: PixelSource, frame_index: u32, notes: &mut Vec<String>) -> Result<RawFrame, String> {
    let stored = decode_stored_frame(source, frame_index, notes)?;
    if stored.samples_per_pixel != 1 {
        return Err(format!("Image not supported: {} samples per pixel", stored.samples_per_pixel));
    }
    let values = match modality_transform(source.dataset, frame_index, notes) {
        ModalityTransform::Rescale { slope, intercept } => stored
            .values
            .into_iter()
            .map(|v| (f64::from(v) * slope + intercept) as f32)
            .collect(),
        ModalityTransform::Lut(lut) => stored.values.into_iter().map(|v| f32::from(lut.lookup(f64::from(v)))).collect(),
    };
    Ok(RawFrame {
        width: stored.width,
        height: stored.height,
        values,
    })
}

/// Image Pixel attributes of the dataset, validated.
struct PixelLayout {
    width: u32,
    height: u32,
    bits_allocated: u32,
    samples_per_pixel: u32,
    bits_stored: u32,
    high_bit: u32,
    frames: u32,
}

fn pixel_layout(dataset: &InMemDicomObject) -> Result<PixelLayout, String> {
    let uint_attr = |tag: Tag, name: &str| -> Result<u32, String> {
        optional_uint(dataset, tag).ok_or_else(|| format!("Image not supported: missing {name}"))
    };
    let width = uint_attr(tags::COLUMNS, "Columns")?;
    let height = uint_attr(tags::ROWS, "Rows")?;
    let bits_allocated = uint_attr(tags::BITS_ALLOCATED, "BitsAllocated")?;
    let samples_per_pixel = optional_uint(dataset, tags::SAMPLES_PER_PIXEL).unwrap_or(1);
    if samples_per_pixel != 1 && samples_per_pixel != 3 {
        return Err(format!("Image not supported: {samples_per_pixel} samples per pixel"));
    }
    if width == 0 || height == 0 {
        return Err("Image not supported: empty image".to_string());
    }
    if bits_allocated != 8 && bits_allocated != 16 {
        return Err(format!("Image not supported: {bits_allocated} bits allocated"));
    }
    let bits_stored = optional_uint(dataset, tags::BITS_STORED).unwrap_or(bits_allocated);
    let high_bit = optional_uint(dataset, tags::HIGH_BIT).unwrap_or(bits_stored.saturating_sub(1));
    if bits_stored == 0 || bits_stored > bits_allocated || high_bit + 1 < bits_stored || high_bit >= bits_allocated {
        return Err(format!("Image not supported: BitsStored {bits_stored} with HighBit {high_bit}"));
    }
    Ok(PixelLayout {
        width,
        height,
        bits_allocated,
        samples_per_pixel,
        bits_stored,
        high_bit,
        frames: number_of_frames(dataset),
    })
}

/// Raw samples of one frame, interleaved and at full resolution, before BitsStored/HighBit are applied.
struct FrameSamples {
    raw: RawSamples,
    bits_stored: u32,
    high_bit: u32,
}

enum RawSamples {
    Owned(Vec<u16>),
    Decoded(Arc<DecodedFrame>),
}

impl RawSamples {
    fn as_slice(&self) -> &[u16] {
        match self {
            RawSamples::Owned(samples) => samples,
            RawSamples::Decoded(frame) => &frame.samples,
        }
    }
}

fn decode_stored_frame(source: PixelSource, frame_index: u32, notes: &mut Vec<String>) -> Result<StoredFrame, String> {
    let dataset = source.dataset;
    let pixel_data = dataset.element(tags::PIXEL_DATA).map_err(|_| "No pixel data".to_string())?;
    let codec = match pixel_data.value() {
        Value::PixelSequence(_) => Some(pixel_codec::codec_for(source.transfer_syntax)?),
        Value::Primitive(_) => None,
        Value::Sequence(_) => return Err("Image not supported: invalid pixel data".to_string()),
    };
    let layout = pixel_layout(dataset)?;
    if frame_index >= layout.frames {
        return Err(format!(
            "Image not supported: frame {} of {} requested",
            frame_index + 1,
            layout.frames
        ));
    }

    let samples = match (pixel_data.value(), codec) {
        (Value::Primitive(pixels), _) => native_frame_samples(dataset, &layout, pixels, frame_index)?,
        (Value::PixelSequence(fragments), Some(Codec::EncapsulatedUncompressed)) => {
            let data = pixel_codec::frame_data(
                fragments,
                extended_offsets(dataset).as_deref(),
                layout.frames,
                Codec::EncapsulatedUncompressed,
                frame_index,
            )?;
            native_frame_samples(dataset, &layout, &PrimitiveValue::U8(data.into_owned().into()), 0)?
        }
        (Value::PixelSequence(fragments), Some(codec)) => {
            let decoded = match source.cache.and_then(|cache| cache.get(frame_index)) {
                Some(decoded) => decoded,
                None => {
                    let data = pixel_codec::frame_data(fragments, extended_offsets(dataset).as_deref(), layout.frames, codec, frame_index)?;
                    let photometric = optional_str(dataset, tags::PHOTOMETRIC_INTERPRETATION);
                    let frame_layout = FrameLayout {
                        width: layout.width,
                        height: layout.height,
                        samples_per_pixel: layout.samples_per_pixel,
                        bits_allocated: layout.bits_allocated,
                        photometric: photometric.as_deref(),
                    };
                    let decoded = Arc::new(pixel_codec::decode_frame(codec, &data, &frame_layout, frame_index)?);
                    if let Some(cache) = source.cache {
                        cache.insert(frame_index, &decoded);
                    }
                    decoded
                }
            };
            decoded_frame_samples(dataset, &layout, codec, decoded, notes)?
        }
        _ => return Err("Image not supported: invalid pixel data".to_string()),
    };

    let signed = is_signed(dataset);
    let values = samples
        .raw
        .as_slice()
        .iter()
        .map(|&r| stored_value(r, samples.bits_stored, samples.high_bit, signed))
        .collect();
    Ok(StoredFrame {
        width: layout.width,
        height: layout.height,
        samples_per_pixel: layout.samples_per_pixel,
        bits_stored: samples.bits_stored,
        signed,
        values,
    })
}

/// Extended Offset Table (7FE0,0001), OV; may also arrive as raw little endian bytes.
fn extended_offsets(dataset: &InMemDicomObject) -> Option<Vec<u64>> {
    match dataset.element(tags::EXTENDED_OFFSET_TABLE).ok()?.value().primitive()? {
        PrimitiveValue::U64(offsets) => Some(offsets.to_vec()),
        PrimitiveValue::U8(bytes) => Some(bytes.as_chunks::<8>().0.iter().map(|&b| u64::from_le_bytes(b)).collect()),
        _ => None,
    }
}

/// A decoded frame with less precision than BitsStored (e.g. 8-bit lossy JPEG declared as 12 bit) uses the JPEG
/// precision; a higher precision is masked to BitsStored like native data.
fn decoded_frame_samples(
    dataset: &InMemDicomObject,
    layout: &PixelLayout,
    codec: Codec,
    decoded: Arc<DecodedFrame>,
    notes: &mut Vec<String>,
) -> Result<FrameSamples, String> {
    let (mut bits_stored, mut high_bit) = (layout.bits_stored, layout.high_bit);
    if let Some(precision) = decoded.precision.map(u32::from) {
        if precision > layout.bits_allocated {
            return Err(format!(
                "Image not supported: JPEG precision {precision}, BitsAllocated {}",
                layout.bits_allocated
            ));
        }
        if precision < bits_stored {
            notes.push(format!("JPEG precision {precision}, BitsStored {bits_stored}; using JPEG precision"));
            (bits_stored, high_bit) = (precision, precision - 1);
        }
    }
    if decoded.color == FrameColor::Rgb
        && codec == Codec::JpegLossy
        && optional_str(dataset, tags::PHOTOMETRIC_INTERPRETATION).is_some_and(|p| p.starts_with("YBR_PARTIAL"))
    {
        notes.push("partial range treated as full".to_string());
    }
    Ok(FrameSamples {
        raw: RawSamples::Decoded(decoded),
        bits_stored,
        high_bit,
    })
}

/// Samples of frame `frame_index` of native pixel data; 4:2:2 pixel pairs are expanded and planar data interleaved.
fn native_frame_samples(
    dataset: &InMemDicomObject,
    layout: &PixelLayout,
    pixels: &PrimitiveValue,
    frame_index: u32,
) -> Result<FrameSamples, String> {
    let PixelLayout {
        width,
        height,
        bits_allocated,
        samples_per_pixel,
        ..
    } = *layout;
    let ybr_422 = samples_per_pixel == 3 && optional_str(dataset, tags::PHOTOMETRIC_INTERPRETATION).as_deref() == Some("YBR_FULL_422");
    if ybr_422 && width % 2 != 0 {
        return Err(format!("Image not supported: YBR_FULL_422 with odd width {width}"));
    }
    if ybr_422 && optional_uint(dataset, tags::PLANAR_CONFIGURATION) == Some(1) {
        return Err("Image not supported: YBR_FULL_422 with planar configuration 1".to_string());
    }
    // PS3.3 C.7.6.3.1.2: uncompressed 4:2:2 stores Y1 Y2 Cb Cr per horizontal pixel pair.
    let stored_samples_per_pixel = if ybr_422 { 2 } else { samples_per_pixel };

    let available = match (bits_allocated, pixels) {
        (16, PrimitiveValue::U16(v)) => v.len(),
        (16, PrimitiveValue::U8(b)) => b.len() / 2,
        (8, PrimitiveValue::U8(b)) => b.len(),
        (8, PrimitiveValue::U16(v)) => v.len() * 2,
        _ => return Err("Image not supported: unexpected pixel data type".to_string()),
    };

    let pixel_count = width as usize * height as usize;
    let frame_len = pixel_count * stored_samples_per_pixel as usize;
    let start = frame_index as usize * frame_len;
    let end = start + frame_len;
    if available < end {
        return Err(if frame_index == 0 {
            let samples = if stored_samples_per_pixel == 1 {
                String::new()
            } else {
                format!("x{stored_samples_per_pixel}")
            };
            format!("Image not supported: {available} pixels found, {width}x{height}{samples} expected")
        } else {
            format!(
                "Image not supported: {available} pixels found, {end} needed for frame {}",
                frame_index + 1
            )
        });
    }

    let mut raw: Vec<u16> = match pixels {
        PrimitiveValue::U16(v) if bits_allocated == 16 => v[start..end].to_vec(),
        PrimitiveValue::U8(b) if bits_allocated == 16 => b[start * 2..end * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect(),
        PrimitiveValue::U8(b) => b[start..end].iter().map(|&b| u16::from(b)).collect(),
        PrimitiveValue::U16(v) => v
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .skip(start)
            .take(frame_len)
            .map(u16::from)
            .collect(),
        _ => return Err("Image not supported: unexpected pixel data type".to_string()),
    };

    if ybr_422 {
        raw = raw
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[y1, y2, cb, cr]| [y1, cb, cr, y2, cb, cr])
            .collect();
    } else if samples_per_pixel == 3 && optional_uint(dataset, tags::PLANAR_CONFIGURATION) == Some(1) {
        raw = (0..frame_len).map(|i| raw[(i % 3) * pixel_count + i / 3]).collect();
    }

    Ok(FrameSamples {
        raw: RawSamples::Owned(raw),
        bits_stored: layout.bits_stored,
        high_bit: layout.high_bit,
    })
}

/// Extracts the stored bits ending at HighBit and sign-extends them (PS3.5 8.1.1).
fn stored_value(raw: u16, bits_stored: u32, high_bit: u32, signed: bool) -> i32 {
    let mask = (1u32 << bits_stored) - 1;
    let value = (u32::from(raw) >> (high_bit + 1 - bits_stored)) & mask;
    if signed && value & (1 << (bits_stored - 1)) != 0 {
        value as i32 - (1i32 << bits_stored)
    } else {
        value as i32
    }
}

/// LINEAR requires a width of at least 1, LINEAR_EXACT and SIGMOID a positive width (PS3.3 C.11.2.1.2).
pub fn window_from_dataset(dataset: &InMemDicomObject, function: VoiFunction) -> Option<Window> {
    let center = first_float(dataset, tags::WINDOW_CENTER)?;
    let width = first_float(dataset, tags::WINDOW_WIDTH)?;
    let valid = match function {
        VoiFunction::Linear => width >= 1.0,
        VoiFunction::LinearExact | VoiFunction::Sigmoid => width > 0.0,
    };
    valid.then_some(Window { center, width })
}

/// Taken from frame 0 so it stays the same for every frame of a file, or from the requested frame if frame 0 cannot be
/// decoded (otherwise no frame of such a file could be shown).
fn min_max_fallback_window(frame_index: u32, frame: &RawFrame, decode_frame_0: impl FnOnce() -> Result<RawFrame, String>) -> Window {
    match frame_index {
        0 => window_from_min_max(frame),
        _ => decode_frame_0().map_or_else(|_| window_from_min_max(frame), |first| window_from_min_max(&first)),
    }
}

/// Window that maps the frame's minimum to black and its maximum to white.
pub fn window_from_min_max(frame: &RawFrame) -> Window {
    let (min, max) = frame
        .values
        .iter()
        .filter(|v| v.is_finite())
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), &v| {
            (min.min(f64::from(v)), max.max(f64::from(v)))
        });
    if min > max {
        return Window { center: 0.5, width: 1.0 };
    }
    // Inverse of the linear window bounds c - 0.5 -/+ (w - 1) / 2 (PS3.3 C.11.2.1.2.1).
    Window {
        center: min + (max - min) / 2.0 + 0.5,
        width: max - min + 1.0,
    }
}

pub fn apply_voi_lut(frame: &RawFrame, lut: &LutTable, invert: bool) -> Vec<u8> {
    frame
        .values
        .iter()
        .map(|&v| {
            let gray = lut.lookup_gray(f64::from(v));
            if invert { 255 - gray } else { gray }
        })
        .collect()
}

/// VOI functions from PS3.3 C.11.2.1.2.1 (LINEAR), C.11.2.1.3.2 (LINEAR_EXACT) and C.11.2.1.3.1 (SIGMOID)
/// mapped to 8-bit gray.
pub fn apply_window(frame: &RawFrame, window: Window, function: VoiFunction, invert: bool) -> Vec<u8> {
    let map: Box<dyn Fn(f64) -> f64> = match function {
        VoiFunction::Linear => {
            let width = window.width.max(1.0);
            let center = window.center - 0.5;
            let lower = center - (width - 1.0) / 2.0;
            let upper = center + (width - 1.0) / 2.0;
            Box::new(move |x| {
                if x <= lower {
                    0.0
                } else if x > upper {
                    1.0
                } else {
                    (x - center) / (width - 1.0) + 0.5
                }
            })
        }
        VoiFunction::LinearExact => {
            let (center, width) = (window.center, window.width.max(f64::EPSILON));
            Box::new(move |x| {
                if x <= center - width / 2.0 {
                    0.0
                } else if x > center + width / 2.0 {
                    1.0
                } else {
                    (x - center) / width + 0.5
                }
            })
        }
        VoiFunction::Sigmoid => {
            let (center, width) = (window.center, window.width.max(f64::EPSILON));
            Box::new(move |x| 1.0 / (1.0 + (-4.0 * (x - center) / width).exp()))
        }
    };
    frame
        .values
        .iter()
        .map(|&v| {
            let y = map(f64::from(v)) * 255.0;
            let gray = y.round().clamp(0.0, 255.0) as u8;
            if invert { 255 - gray } else { gray }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{
        DataElement, VR,
        value::{DataSetSequence, PixelFragmentSequence},
    };

    fn dataset(
        rows: Option<u16>,
        columns: Option<u16>,
        bits_allocated: u16,
        pixel_data: Option<Value<InMemDicomObject>>,
    ) -> InMemDicomObject {
        let mut obj = InMemDicomObject::new_empty();
        if let Some(rows) = rows {
            obj.put(DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(rows)));
        }
        if let Some(columns) = columns {
            obj.put(DataElement::new(tags::COLUMNS, VR::US, PrimitiveValue::from(columns)));
        }
        obj.put(DataElement::new(tags::BITS_ALLOCATED, VR::US, PrimitiveValue::from(bits_allocated)));
        if let Some(pixel_data) = pixel_data {
            obj.put(DataElement::new(tags::PIXEL_DATA, VR::OW, pixel_data));
        }
        obj
    }

    fn u16_pixels(values: &[u16]) -> Option<Value<InMemDicomObject>> {
        Some(PrimitiveValue::U16(values.into()).into())
    }

    fn u8_pixels(values: &[u8]) -> Option<Value<InMemDicomObject>> {
        Some(PrimitiveValue::U8(values.into()).into())
    }

    fn rgb_image_from_dataset(obj: &InMemDicomObject) -> Result<RgbImage, String> {
        DecodedImage::from_dataset_frame(PixelSource::native(obj), 0).map(|image| image.to_rgb())
    }

    fn put_us(obj: &mut InMemDicomObject, tag: Tag, value: u16) {
        obj.put(DataElement::new(tag, VR::US, PrimitiveValue::from(value)));
    }

    fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, value: &str) {
        obj.put(DataElement::new(tag, vr, PrimitiveValue::from(value)));
    }

    fn frame(values: &[f32]) -> RawFrame {
        RawFrame {
            width: values.len() as u32,
            height: 1,
            values: values.to_vec(),
        }
    }

    #[test]
    fn missing_pixel_data() {
        let obj = dataset(Some(1), Some(2), 16, None);
        assert_eq!(rgb_image_from_dataset(&obj), Err("No pixel data".to_string()));
    }

    #[test]
    fn missing_rows_or_columns() {
        let obj = dataset(None, Some(2), 16, u16_pixels(&[0, 0]));
        assert_eq!(rgb_image_from_dataset(&obj), Err("Image not supported: missing Rows".to_string()));
        let obj = dataset(Some(1), None, 16, u16_pixels(&[0, 0]));
        assert_eq!(rgb_image_from_dataset(&obj), Err("Image not supported: missing Columns".to_string()));
    }

    #[test]
    fn unsupported_transfer_syntaxes() {
        let obj = dataset(Some(1), Some(2), 16, u16_pixels(&[0, 0]));
        for (uid, name) in [
            ("1.2.840.10008.1.2.4.91", "JPEG 2000 Image Compression (1.2.840.10008.1.2.4.91)"),
            (
                "1.2.840.10008.1.2.4.80",
                "JPEG-LS Lossless Image Compression (1.2.840.10008.1.2.4.80)",
            ),
            (
                "1.2.840.10008.1.2.4.100",
                "MPEG2 Main Profile / Main Level (1.2.840.10008.1.2.4.100)",
            ),
            ("1.2.3.4", "transfer syntax 1.2.3.4"),
        ] {
            let file = with_fragments(&obj, uid, vec![], vec![vec![1, 2, 3, 4]]);
            assert_eq!(decode_file(&file, 0), Err(format!("Image not supported: {name}")));
        }
        let file = with_fragments(&obj, "1.2.840.10008.1.2.1", vec![], vec![vec![1, 2, 3, 4]]);
        assert_eq!(
            decode_file(&file, 0),
            Err("Image not supported: Explicit VR Little Endian (1.2.840.10008.1.2.1)".to_string()),
            "encapsulated pixel data in a native transfer syntax"
        );
    }

    #[test]
    fn image_16_bit() {
        let obj = dataset(Some(1), Some(2), 16, u16_pixels(&[0x0FF0, 0x0100]));
        let image = rgb_image_from_dataset(&obj).unwrap();
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(image.rgb, vec![0xFF, 0xFF, 0xFF, 0, 0, 0]);
    }

    #[test]
    fn image_16_bit_from_bytes() {
        let obj = dataset(Some(1), Some(2), 16, u8_pixels(&[0xF0, 0x0F, 0x00, 0x01]));
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![4080.0, 256.0]);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![0xFF, 0xFF, 0xFF, 0, 0, 0]);
    }

    #[test]
    fn image_8_bit() {
        let obj = dataset(Some(2), Some(1), 8, u8_pixels(&[7, 200]));
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![7.0, 200.0]);
        let image = rgb_image_from_dataset(&obj).unwrap();
        assert_eq!((image.width, image.height), (1, 2));
        assert_eq!(image.rgb, vec![0, 0, 0, 255, 255, 255]);
    }

    #[test]
    fn image_8_bit_stored_as_words() {
        let obj = dataset(Some(1), Some(2), 8, u16_pixels(&[0xC807]));
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![7.0, 200.0]);
    }

    #[test]
    fn multi_frame_uses_first_frame() {
        let obj = dataset(Some(1), Some(1), 8, u8_pixels(&[1, 2, 3]));
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![1.0]);
    }

    #[test]
    fn size_mismatch() {
        let obj = dataset(Some(2), Some(2), 16, u16_pixels(&[1, 2, 3]));
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: 3 pixels found, 2x2 expected".to_string())
        );
    }

    #[test]
    fn unsupported_bits_allocated() {
        let obj = dataset(Some(1), Some(1), 32, u8_pixels(&[0, 0, 0, 0]));
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: 32 bits allocated".to_string())
        );
    }

    #[test]
    fn unsupported_samples_per_pixel() {
        let mut obj = dataset(Some(1), Some(1), 8, u8_pixels(&[0, 0]));
        put_us(&mut obj, tags::SAMPLES_PER_PIXEL, 2);
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: 2 samples per pixel".to_string())
        );
        put_us(&mut obj, tags::SAMPLES_PER_PIXEL, 3);
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: photometric interpretation missing".to_string())
        );
        put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "HSV");
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: photometric interpretation HSV".to_string())
        );
    }

    #[test]
    fn compressed_or_retired_ybr_variants_are_not_supported() {
        for photometric in ["YBR_PARTIAL_422", "YBR_PARTIAL_420", "YBR_ICT", "YBR_RCT"] {
            let mut obj = rgb_dataset(1, 2, 0, &[0; 6]);
            put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, photometric);
            assert_eq!(
                rgb_image_from_dataset(&obj),
                Err(format!(
                    "Image not supported: photometric interpretation {photometric} (only used with compressed or retired encodings)"
                ))
            );
        }
    }

    fn ybr_dataset(photometric: &str, columns: u16, planar_configuration: u16, pixels: &[u8]) -> InMemDicomObject {
        let mut obj = rgb_dataset(1, columns, planar_configuration, pixels);
        put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, photometric);
        obj
    }

    fn rgb_to_ybr_full([r, g, b]: [f64; 3]) -> [u8; 3] {
        let y = 0.299 * r + 0.587 * g + 0.114 * b;
        let cb = -0.1687 * r - 0.3313 * g + 0.5 * b + 128.0;
        let cr = 0.5 * r - 0.4187 * g - 0.0813 * b + 128.0;
        [y, cb, cr].map(|v| v.round().clamp(0.0, 255.0) as u8)
    }

    fn assert_close(actual: &[u8], expected: &[u8]) {
        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected) {
            assert!(a.abs_diff(*e) <= 1, "{actual:?} != {expected:?}");
        }
    }

    #[test]
    fn ybr_full_round_trip() {
        let colors = [
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [128, 128, 128],
            [0, 0, 0],
            [255, 255, 255],
            [200, 100, 50],
        ];
        let pixels: Vec<u8> = colors.iter().flat_map(|c| rgb_to_ybr_full(c.map(f64::from))).collect();
        let obj = ybr_dataset("YBR_FULL", colors.len() as u16, 0, &pixels);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.color, ColorModel::YbrFull);
        assert!(image.color.is_color());
        assert_close(&image.to_rgb().rgb, &colors.concat());
    }

    #[test]
    fn ybr_full_planar_and_clamping() {
        let obj = ybr_dataset("YBR_FULL", 2, 1, &[128, 255, 128, 0, 128, 255]);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![128, 128, 128, 255, 208, 28]);
    }

    #[test]
    fn ybr_full_422_pixel_pairs() {
        let red = rgb_to_ybr_full([255.0, 0.0, 0.0]);
        let gray = rgb_to_ybr_full([100.0, 100.0, 100.0]);
        let obj = ybr_dataset("YBR_FULL_422", 4, 0, &[red[0], red[0], red[1], red[2], 50, 150, gray[1], gray[2]]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.color, ColorModel::YbrFull);
        assert_close(&image.to_rgb().rgb, &[255, 0, 0, 255, 0, 0, 50, 50, 50, 150, 150, 150]);
    }

    #[test]
    fn ybr_full_422_multi_frame_and_truncated() {
        let mut obj = ybr_dataset("YBR_FULL_422", 2, 0, &[1, 2, 128, 128, 3, 4, 128, 128]);
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(
            image.with_frame(PixelSource::native(&obj), 1).unwrap().to_rgb().rgb,
            vec![3, 3, 3, 4, 4, 4]
        );

        let obj = ybr_dataset("YBR_FULL_422", 2, 0, &[1, 2, 128]);
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: 3 pixels found, 2x1x2 expected".to_string())
        );
    }

    #[test]
    fn ybr_full_422_errors() {
        let obj = ybr_dataset("YBR_FULL_422", 3, 0, &[0; 6]);
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: YBR_FULL_422 with odd width 3".to_string())
        );
        let obj = ybr_dataset("YBR_FULL_422", 2, 1, &[0; 4]);
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: YBR_FULL_422 with planar configuration 1".to_string())
        );
    }

    #[test]
    fn ybr_full_16_bit() {
        let mut obj = dataset(Some(1), Some(1), 16, u16_pixels(&[0xFFFF, 0x8000, 0x8000]));
        put_us(&mut obj, tags::SAMPLES_PER_PIXEL, 3);
        put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "YBR_FULL");
        assert_close(&rgb_image_from_dataset(&obj).unwrap().rgb, &[255, 255, 255]);
    }

    #[test]
    fn signed_rgb_is_offset_by_half_range() {
        let mut obj = rgb_dataset(1, 2, 0, &[0x80, 0x00, 0x7F, 0xFF, 0x01, 0x40]);
        put_us(&mut obj, tags::PIXEL_REPRESENTATION, 1);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![0, 128, 255, 127, 129, 192]);

        let mut obj = dataset(Some(1), Some(1), 16, u16_pixels(&[0xF800, 0x0000, 0x07FF]));
        put_us(&mut obj, tags::SAMPLES_PER_PIXEL, 3);
        put_us(&mut obj, tags::BITS_STORED, 12);
        put_us(&mut obj, tags::HIGH_BIT, 11);
        put_us(&mut obj, tags::PIXEL_REPRESENTATION, 1);
        put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "RGB");
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![0, 128, 255]);
    }

    #[test]
    fn signed_ybr_full_has_neutral_chroma_at_zero() {
        let mut obj = ybr_dataset("YBR_FULL", 1, 0, &[0x00, 0x00, 0x00]);
        put_us(&mut obj, tags::PIXEL_REPRESENTATION, 1);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![128, 128, 128]);
    }

    fn rgb_dataset(rows: u16, columns: u16, planar_configuration: u16, pixels: &[u8]) -> InMemDicomObject {
        let mut obj = dataset(Some(rows), Some(columns), 8, u8_pixels(pixels));
        put_us(&mut obj, tags::SAMPLES_PER_PIXEL, 3);
        put_us(&mut obj, tags::PLANAR_CONFIGURATION, planar_configuration);
        put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "RGB");
        obj
    }

    #[test]
    fn rgb_interleaved() {
        let obj = rgb_dataset(1, 2, 0, &[255, 0, 10, 1, 2, 3]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.color, ColorModel::Rgb);
        assert_eq!(image.to_rgb().rgb, vec![255, 0, 10, 1, 2, 3]);
    }

    #[test]
    fn rgb_planar() {
        let obj = rgb_dataset(1, 2, 1, &[255, 1, 0, 2, 10, 3]);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![255, 0, 10, 1, 2, 3]);
    }

    #[test]
    fn rgb_ignores_window() {
        let mut obj = rgb_dataset(1, 1, 0, &[200, 100, 50]);
        put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "10");
        put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "2");
        let mut image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        image.window = Window { center: 0.0, width: 1.0 };
        assert_eq!(image.to_rgb().rgb, vec![200, 100, 50]);
    }

    #[test]
    fn rgb_multi_frame_and_truncated() {
        let mut obj = rgb_dataset(1, 1, 0, &[1, 2, 3, 4, 5, 6]);
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.with_frame(PixelSource::native(&obj), 1).unwrap().to_rgb().rgb, vec![4, 5, 6]);

        let obj = rgb_dataset(1, 2, 0, &[1, 2, 3, 4]);
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: 4 pixels found, 2x1x3 expected".to_string())
        );
    }

    fn put_palette(obj: &mut InMemDicomObject, descriptor: [u16; 3], data: [PrimitiveValue; 3]) {
        put_str(obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "PALETTE COLOR");
        let descriptors = [
            tags::RED_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
            tags::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
            tags::BLUE_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR,
        ];
        let data_tags = [
            tags::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            tags::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            tags::BLUE_PALETTE_COLOR_LOOKUP_TABLE_DATA,
        ];
        for ((descriptor_tag, data_tag), data) in descriptors.into_iter().zip(data_tags).zip(data) {
            obj.put(DataElement::new(descriptor_tag, VR::US, PrimitiveValue::U16(descriptor[..].into())));
            obj.put(DataElement::new(data_tag, VR::OW, data));
        }
    }

    fn words(values: &[u16]) -> PrimitiveValue {
        PrimitiveValue::U16(values.into())
    }

    #[test]
    fn palette_16_bit_entries() {
        let mut obj = dataset(Some(1), Some(3), 8, u8_pixels(&[0, 1, 2]));
        put_palette(
            &mut obj,
            [3, 0, 16],
            [
                words(&[0x0000, 0xFFFF, 0x8080]),
                words(&[0x1234, 0x0000, 0x4000]),
                words(&[0xFF00, 0x00FF, 0x2000]),
            ],
        );
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert!(image.color.is_color());
        assert_eq!(image.to_rgb().rgb, vec![0x00, 0x12, 0xFF, 0xFF, 0x00, 0x00, 0x80, 0x40, 0x20]);
    }

    #[test]
    fn palette_8_bit_entries_packed_and_one_per_word() {
        let mut obj = dataset(Some(1), Some(3), 8, u8_pixels(&[0, 1, 2]));
        let packed = || PrimitiveValue::U8(vec![10, 20, 30, 0].into());
        put_palette(&mut obj, [3, 0, 8], [packed(), packed(), words(&[0x1428, 0x003C])]);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![10, 10, 40, 20, 20, 20, 30, 30, 60]);

        put_palette(&mut obj, [3, 0, 8], [words(&[10, 20, 30]), words(&[1, 2, 3]), words(&[7, 8, 9])]);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![10, 1, 7, 20, 2, 8, 30, 3, 9]);
    }

    #[test]
    fn palette_first_mapped_value_and_clamping() {
        let mut obj = dataset(Some(1), Some(5), 16, u16_pixels(&[0, 100, 101, 102, 4000]));
        let lut = || words(&[0x0100, 0x0200, 0x0300]);
        put_palette(&mut obj, [3, 100, 16], [lut(), lut(), lut()]);
        let gray = |g: u8| [g, g, g];
        let expected: Vec<u8> = [1, 1, 2, 3, 3].into_iter().flat_map(gray).collect();
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, expected);
    }

    #[test]
    fn palette_signed_first_mapped_value() {
        let mut obj = dataset(Some(1), Some(3), 16, u16_pixels(&[0xFFFE, 0xFFFF, 0x0005]));
        put_us(&mut obj, tags::PIXEL_REPRESENTATION, 1);
        let lut = || words(&[0x0A00, 0x1400]);
        put_palette(&mut obj, [2, (-1i16) as u16, 16], [lut(), lut(), lut()]);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![10, 10, 10, 10, 10, 10, 20, 20, 20]);
    }

    #[test]
    fn palette_with_zero_entries_has_65536_entries() {
        let mut obj = dataset(Some(1), Some(2), 16, u16_pixels(&[0, 0xFFFF]));
        let lut: Vec<u16> = (0..=0xFFFFu16).collect();
        put_palette(&mut obj, [0, 0, 16], [words(&lut), words(&lut), words(&lut)]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        let ColorModel::Palette(palette) = &image.color else {
            panic!("palette expected")
        };
        assert_eq!(palette.red.entries.len(), 65536);
        assert_eq!(image.to_rgb().rgb, vec![0, 0, 0, 255, 255, 255]);

        put_palette(&mut obj, [0, 0, 16], [words(&lut[..1000]), words(&lut), words(&lut)]);
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: Red palette color LUT data too short".to_string())
        );
    }

    #[test]
    fn palette_errors() {
        let mut obj = dataset(Some(1), Some(1), 8, u8_pixels(&[0]));
        let lut = || words(&[0, 0]);
        put_palette(&mut obj, [2, 0, 12], [lut(), lut(), lut()]);
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: palette color LUT with 12 bits per entry".to_string())
        );

        put_palette(&mut obj, [2, 0, 16], [lut(), lut(), lut()]);
        obj.remove_element(tags::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DESCRIPTOR);
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: missing Green Palette Color Lookup Table Descriptor".to_string())
        );
    }

    #[test]
    fn segmented_palette_is_not_supported() {
        let mut obj = dataset(Some(1), Some(1), 8, u8_pixels(&[0]));
        let lut = || words(&[0, 0]);
        put_palette(&mut obj, [2, 0, 16], [lut(), lut(), lut()]);
        for (data, segmented) in [
            (
                tags::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA,
                tags::SEGMENTED_RED_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            ),
            (
                tags::GREEN_PALETTE_COLOR_LOOKUP_TABLE_DATA,
                tags::SEGMENTED_GREEN_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            ),
            (
                tags::BLUE_PALETTE_COLOR_LOOKUP_TABLE_DATA,
                tags::SEGMENTED_BLUE_PALETTE_COLOR_LOOKUP_TABLE_DATA,
            ),
        ] {
            obj.remove_element(data);
            obj.put(DataElement::new(segmented, VR::OW, words(&[0, 2, 0, 0xFFFF])));
        }
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: segmented palette color LUT".to_string())
        );
    }

    #[test]
    fn palette_is_kept_across_frames() {
        let mut obj = dataset(Some(1), Some(1), 8, u8_pixels(&[0, 1]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        let lut = || words(&[0x0100, 0x0200]);
        put_palette(&mut obj, [2, 0, 16], [lut(), lut(), lut()]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        let next = image.with_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(next.color, image.color);
        assert_eq!(next.to_rgb().rgb, vec![2, 2, 2]);
    }
    #[test]
    fn bits_stored_masks_garbage_upper_bits() {
        let mut obj = dataset(Some(1), Some(2), 16, u16_pixels(&[0xF123, 0x0FFF]));
        put_us(&mut obj, tags::BITS_STORED, 12);
        put_us(&mut obj, tags::HIGH_BIT, 11);
        assert_eq!(
            decode_frame(PixelSource::native(&obj), 0).unwrap().values,
            vec![0x123 as f32, 0xFFF as f32]
        );
    }

    #[test]
    fn bits_stored_below_high_bit_is_shifted() {
        let mut obj = dataset(Some(1), Some(1), 16, u16_pixels(&[0x8ABC]));
        put_us(&mut obj, tags::BITS_STORED, 12);
        put_us(&mut obj, tags::HIGH_BIT, 15);
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![0x8AB as f32]);
    }

    #[test]
    fn signed_pixels_are_sign_extended() {
        let mut obj = dataset(Some(1), Some(3), 16, u16_pixels(&[0xF800, 0x07FF, 0x1FFF]));
        put_us(&mut obj, tags::BITS_STORED, 12);
        put_us(&mut obj, tags::HIGH_BIT, 11);
        put_us(&mut obj, tags::PIXEL_REPRESENTATION, 1);
        assert_eq!(
            decode_frame(PixelSource::native(&obj), 0).unwrap().values,
            vec![-2048.0, 2047.0, -1.0]
        );

        let mut obj = dataset(Some(1), Some(1), 16, u16_pixels(&[0xFC18]));
        put_us(&mut obj, tags::PIXEL_REPRESENTATION, 1);
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![-1000.0]);
    }

    #[test]
    fn modality_lut_slope_and_intercept() {
        let mut obj = dataset(Some(1), Some(2), 16, u16_pixels(&[0, 1000]));
        put_str(&mut obj, tags::RESCALE_SLOPE, VR::DS, "2");
        put_str(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "-1024 ");
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![-1024.0, 976.0]);
    }

    #[test]
    fn invalid_bits_stored() {
        let mut obj = dataset(Some(1), Some(1), 8, u8_pixels(&[0]));
        put_us(&mut obj, tags::BITS_STORED, 12);
        assert_eq!(
            decode_frame(PixelSource::native(&obj), 0),
            Err("Image not supported: BitsStored 12 with HighBit 11".to_string())
        );
    }

    #[test]
    fn frame_offsets() {
        let mut obj = dataset(Some(1), Some(2), 16, u16_pixels(&[1, 2, 3, 4, 5, 6]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "3");
        assert_eq!(number_of_frames(&obj), 3);
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![1.0, 2.0]);
        assert_eq!(decode_frame(PixelSource::native(&obj), 1).unwrap().values, vec![3.0, 4.0]);
        assert_eq!(decode_frame(PixelSource::native(&obj), 2).unwrap().values, vec![5.0, 6.0]);
        assert_eq!(
            decode_frame(PixelSource::native(&obj), 3),
            Err("Image not supported: frame 4 of 3 requested".to_string())
        );

        let mut obj = dataset(Some(1), Some(2), 8, u16_pixels(&[0x0201, 0x0403, 0x0605]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "3");
        assert_eq!(decode_frame(PixelSource::native(&obj), 2).unwrap().values, vec![5.0, 6.0]);
    }

    #[test]
    fn truncated_later_frame() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[1, 2, 3]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        assert_eq!(
            decode_frame(PixelSource::native(&obj), 1),
            Err("Image not supported: 3 pixels found, 4 needed for frame 2".to_string())
        );
    }

    #[test]
    fn min_max_window_of_later_frame_comes_from_frame_0() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20, 100, 200]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        let first = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        let second = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(second.frame.values, vec![100.0, 200.0]);
        assert_eq!(second.default_window, first.default_window);
        assert_eq!(second.window, first.window);
    }

    #[test]
    fn min_max_window_comes_from_requested_frame_if_frame_0_fails() {
        // Frame 0 cannot fail alone with uncompressed data (truncation hits later frames first), so the fallback is
        // tested directly.
        let frame_1 = frame(&[100.0, 200.0]);
        let from_frame_1 = window_from_min_max(&frame_1);
        let failed = || Err("Image not supported: frame 0".to_string());
        assert_eq!(min_max_fallback_window(1, &frame_1, failed), from_frame_1);
        let frame_0 = frame(&[10.0, 20.0]);
        assert_eq!(
            min_max_fallback_window(1, &frame_1, || Ok(frame_0.clone())),
            window_from_min_max(&frame_0)
        );
        assert_eq!(min_max_fallback_window(0, &frame_1, failed), from_frame_1);
    }

    #[test]
    fn with_frame_keeps_window() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20, 100, 200]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        let mut image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        image.window = Window { center: 50.0, width: 9.0 };
        let next = image.with_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(next.frame.values, vec![100.0, 200.0]);
        assert_eq!(
            (next.window, next.default_window, next.invert),
            (image.window, image.default_window, image.invert)
        );
        assert!(image.with_frame(PixelSource::native(&obj), 2).is_err());
    }

    #[test]
    fn number_of_frames_defaults_to_one() {
        let mut obj = dataset(Some(1), Some(1), 8, u8_pixels(&[0]));
        assert_eq!(number_of_frames(&obj), 1);
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "abc");
        assert_eq!(number_of_frames(&obj), 1);
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "0");
        assert_eq!(number_of_frames(&obj), 1);
    }

    #[test]
    fn window_from_multi_valued_attributes() {
        let mut obj = dataset(Some(1), Some(1), 8, u8_pixels(&[0]));
        put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "40\\400");
        put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "350\\2000");
        assert_eq!(
            window_from_dataset(&obj, VoiFunction::Linear),
            Some(Window {
                center: 40.0,
                width: 350.0
            })
        );

        obj.put(DataElement::new(
            tags::WINDOW_CENTER,
            VR::DS,
            PrimitiveValue::Strs(["-600".to_string(), "40".to_string()].into()),
        ));
        assert_eq!(
            window_from_dataset(&obj, VoiFunction::Linear),
            Some(Window {
                center: -600.0,
                width: 350.0
            })
        );
    }

    #[test]
    fn missing_window_falls_back_to_min_max() {
        let obj = dataset(Some(1), Some(3), 16, u16_pixels(&[100, 300, 200]));
        assert_eq!(window_from_dataset(&obj, VoiFunction::Linear), None);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(
            image.window,
            Window {
                center: 200.5,
                width: 201.0
            }
        );
        assert_eq!(
            apply_window(&image.frame, image.window, VoiFunction::Linear, false),
            vec![0, 255, 128]
        );
    }

    #[test]
    fn window_width_below_one_falls_back_to_min_max() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20]));
        put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "15");
        put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "0");
        assert_eq!(window_from_dataset(&obj, VoiFunction::Linear), None);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![0, 0, 0, 255, 255, 255]);
    }

    #[test]
    fn min_max_window_of_constant_frame() {
        let window = window_from_min_max(&frame(&[7.0, 7.0]));
        assert_eq!(window, Window { center: 7.5, width: 1.0 });
        assert_eq!(
            apply_window(&frame(&[6.0, 7.0, 8.0]), window, VoiFunction::Linear, false),
            vec![0, 0, 255]
        );
    }

    #[test]
    fn apply_window_edges_and_middle() {
        let window = Window {
            center: 40.0,
            width: 400.0,
        };
        let values = frame(&[-1000.0, -160.5, -159.5, 39.5, 239.0, 239.5, 3000.0]);
        assert_eq!(
            apply_window(&values, window, VoiFunction::Linear, false),
            vec![0, 0, 0, 128, 255, 255, 255]
        );
    }

    #[test]
    fn apply_window_with_width_one_is_a_threshold() {
        let window = Window { center: 10.0, width: 1.0 };
        assert_eq!(
            apply_window(&frame(&[9.0, 9.5, 9.6, 11.0]), window, VoiFunction::Linear, false),
            vec![0, 0, 255, 255]
        );
    }

    #[test]
    fn linear_exact_window() {
        let window = Window { center: 10.0, width: 4.0 };
        let values = frame(&[7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 12.5]);
        assert_eq!(
            apply_window(&values, window, VoiFunction::LinearExact, false),
            vec![0, 0, 64, 128, 191, 255, 255]
        );
        let narrow = Window { center: 10.0, width: 0.5 };
        assert_eq!(
            apply_window(&frame(&[9.75, 10.0, 10.25]), narrow, VoiFunction::LinearExact, false),
            vec![0, 128, 255]
        );
    }

    #[test]
    fn sigmoid_window() {
        let window = Window { center: 0.0, width: 4.0 };
        let values = frame(&[-1000.0, -1.0, 0.0, 1.0, 1000.0]);
        // 255 / (1 + e^-1) = 186.4
        assert_eq!(
            apply_window(&values, window, VoiFunction::Sigmoid, false),
            vec![0, 69, 128, 186, 255]
        );
    }

    #[test]
    fn voi_lut_function_from_dataset() {
        let mut obj = dataset(Some(1), Some(3), 8, u8_pixels(&[8, 10, 12]));
        put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "10");
        put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "0.5");
        assert_eq!(
            DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap().voi_function,
            VoiFunction::Linear
        );

        put_str(&mut obj, tags::VOILUT_FUNCTION, VR::CS, "LINEAR_EXACT");
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(
            (image.voi_function, image.window.width, image.note.clone()),
            (VoiFunction::LinearExact, 0.5, None)
        );
        assert_eq!(image.to_rgb().rgb, vec![0, 0, 0, 128, 128, 128, 255, 255, 255]);
        let next = image.with_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(next.voi_function, VoiFunction::LinearExact);

        put_str(&mut obj, tags::VOILUT_FUNCTION, VR::CS, "SIGMOID ");
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!((image.voi_function, image.note), (VoiFunction::Sigmoid, None));

        put_str(&mut obj, tags::VOILUT_FUNCTION, VR::CS, "CUSTOM");
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.voi_function, VoiFunction::Linear);
        assert_eq!(image.note.as_deref(), Some("VOI LUT function CUSTOM not supported, using LINEAR"));
    }

    #[test]
    fn voi_lut_function_without_window_uses_linear_min_max() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20]));
        put_str(&mut obj, tags::VOILUT_FUNCTION, VR::CS, "SIGMOID");
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.voi_function, VoiFunction::Linear);
        assert_eq!(image.to_rgb().rgb, vec![0, 0, 0, 255, 255, 255]);
    }

    fn lut_item(descriptor: [u16; 3], data: PrimitiveValue) -> InMemDicomObject {
        InMemDicomObject::from_element_iter([
            DataElement::new(tags::LUT_DESCRIPTOR, VR::US, PrimitiveValue::U16(descriptor[..].into())),
            DataElement::new(tags::LUT_DATA, VR::OW, data),
        ])
    }

    fn put_luts(obj: &mut InMemDicomObject, tag: Tag, items: Vec<InMemDicomObject>) {
        obj.put(DataElement::new(tag, VR::SQ, DataSetSequence::from(items)));
    }

    #[test]
    fn modality_lut_16_bit_replaces_rescale_and_clamps() {
        let mut obj = dataset(Some(1), Some(5), 16, u16_pixels(&[0, 100, 101, 102, 4000]));
        put_str(&mut obj, tags::RESCALE_SLOPE, VR::DS, "2");
        put_luts(
            &mut obj,
            tags::MODALITY_LUT_SEQUENCE,
            vec![lut_item([3, 100, 16], words(&[1000, 2000, 3000]))],
        );
        assert_eq!(
            decode_frame(PixelSource::native(&obj), 0).unwrap().values,
            vec![1000.0, 1000.0, 2000.0, 3000.0, 3000.0]
        );
        assert_eq!(DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap().note, None);
    }

    #[test]
    fn modality_lut_8_bit_packed_and_one_per_word() {
        let mut obj = dataset(Some(1), Some(3), 8, u8_pixels(&[0, 1, 2]));
        for data in [
            PrimitiveValue::U8(vec![10, 20, 30, 0].into()),
            words(&[0x140A, 0x001E]),
            words(&[10, 20, 30]),
        ] {
            put_luts(&mut obj, tags::MODALITY_LUT_SEQUENCE, vec![lut_item([3, 0, 8], data)]);
            assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![10.0, 20.0, 30.0]);
        }
    }

    #[test]
    fn modality_lut_signed_first_mapped_value() {
        let mut obj = dataset(Some(1), Some(4), 16, u16_pixels(&[0xFFFE, 0xFFFF, 0, 5]));
        put_us(&mut obj, tags::PIXEL_REPRESENTATION, 1);
        put_luts(
            &mut obj,
            tags::MODALITY_LUT_SEQUENCE,
            vec![lut_item([2, (-1i16) as u16, 16], words(&[7, 9]))],
        );
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![7.0, 7.0, 9.0, 9.0]);

        let mut obj = dataset(Some(1), Some(2), 16, u16_pixels(&[0, 1]));
        let mut item = lut_item([0, 0, 16], words(&[7, 9]));
        item.put(DataElement::new(
            tags::LUT_DESCRIPTOR,
            VR::SS,
            PrimitiveValue::I16([2, -1, 16][..].into()),
        ));
        put_luts(&mut obj, tags::MODALITY_LUT_SEQUENCE, vec![item]);
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![9.0, 9.0]);
    }

    #[test]
    fn modality_lut_with_zero_entries_has_65536_entries() {
        let mut obj = dataset(Some(1), Some(2), 16, u16_pixels(&[0, 0xFFFF]));
        let lut: Vec<u16> = (0..=0xFFFFu16).rev().collect();
        put_luts(&mut obj, tags::MODALITY_LUT_SEQUENCE, vec![lut_item([0, 0, 16], words(&lut))]);
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![65535.0, 0.0]);

        put_luts(
            &mut obj,
            tags::MODALITY_LUT_SEQUENCE,
            vec![lut_item([0, 0, 16], words(&lut[..1000]))],
        );
        put_str(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "5");
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.frame.values, vec![5.0, 65540.0]);
        assert_eq!(
            image.note.as_deref(),
            Some("Modality LUT not supported (LUT Data too short), using rescale slope/intercept")
        );
        assert_eq!(image.with_frame(PixelSource::native(&obj), 0).unwrap().note, image.note);
    }

    #[test]
    fn invalid_modality_lut_adds_a_note() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20]));
        put_luts(&mut obj, tags::MODALITY_LUT_SEQUENCE, vec![lut_item([2, 0, 20], words(&[0, 0]))]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.frame.values, vec![10.0, 20.0]);
        assert_eq!(
            image.note.as_deref(),
            Some("Modality LUT not supported (20 bits per entry), using rescale slope/intercept")
        );

        let mut item = lut_item([2, 0, 16], words(&[0, 0]));
        item.remove_element(tags::LUT_DATA);
        put_luts(&mut obj, tags::MODALITY_LUT_SEQUENCE, vec![item]);
        let note = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap().note;
        assert_eq!(
            note.as_deref(),
            Some("Modality LUT not supported (missing LUT Data), using rescale slope/intercept")
        );
    }

    #[test]
    fn voi_lut_is_used_without_window() {
        let mut obj = dataset(Some(1), Some(4), 8, u8_pixels(&[0, 1, 2, 3]));
        put_luts(&mut obj, tags::VOILUT_SEQUENCE, vec![lut_item([3, 1, 12], words(&[0, 2048, 4095]))]);
        let mut image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert!(image.uses_voi_lut());
        assert_eq!(image.note, None);
        assert_eq!(image.default_window, window_from_min_max(&image.frame));
        let gray = |g: u8| [g, g, g];
        let lut_rgb: Vec<u8> = [0, 0, 128, 255].into_iter().flat_map(gray).collect();
        assert_eq!(image.to_rgb().rgb, lut_rgb);

        image.window = Window { center: 3.0, width: 1.0 };
        assert!(!image.uses_voi_lut());
        assert_eq!(image.to_rgb().rgb, [0, 0, 0, 255].into_iter().flat_map(gray).collect::<Vec<_>>());
        image.window = image.default_window;
        assert_eq!(image.to_rgb().rgb, lut_rgb);

        put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME1");
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.to_rgb().rgb, [255, 255, 127, 0].into_iter().flat_map(gray).collect::<Vec<_>>());
    }

    fn voi_lut_gray(descriptor: [u16; 3], entries: &[u16]) -> Vec<u8> {
        let pixels: Vec<u16> = (0..entries.len() as u16).collect();
        let mut obj = dataset(Some(1), Some(pixels.len() as u16), 16, u16_pixels(&pixels));
        put_luts(&mut obj, tags::VOILUT_SEQUENCE, vec![lut_item(descriptor, words(entries))]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert!(image.uses_voi_lut());
        image.to_rgb().rgb.into_iter().step_by(3).collect()
    }

    #[test]
    fn voi_lut_with_unused_high_bits_uses_effective_bit_depth() {
        assert_eq!(voi_lut_gray([3, 0, 16], &[0, 2048, 4095]), vec![0, 128, 255]);
        assert_eq!(voi_lut_gray([3, 0, 16], &[0, 100, 200]), vec![0, 100, 200]);
        assert_eq!(voi_lut_gray([2, 0, 16], &[0, 0]), vec![0, 0]);
    }

    #[test]
    fn voi_lut_using_all_bits_is_unchanged() {
        assert_eq!(voi_lut_gray([3, 0, 16], &[0, 32768, 65535]), vec![0, 128, 255]);
        assert_eq!(voi_lut_gray([3, 0, 8], &[0, 64, 127]), vec![0, 64, 127]);
    }

    #[test]
    fn modality_lut_keeps_declared_bit_depth() {
        let lut = lut_item([2, 0, 16], words(&[0, 4095]));
        assert_eq!(lut_from_item(&lut, false).unwrap().bits, 16);
    }

    #[test]
    fn window_takes_precedence_over_voi_lut() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20]));
        put_luts(&mut obj, tags::VOILUT_SEQUENCE, vec![lut_item([2, 0, 8], words(&[0, 255]))]);
        put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "15");
        put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "10");
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!((image.voi_lut.as_ref(), image.uses_voi_lut()), (None, false));
        assert_eq!(image.window, Window { center: 15.0, width: 10.0 });
    }

    #[test]
    fn voi_lut_notes() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[0, 1]));
        let lut = || lut_item([2, 0, 8], words(&[0, 255]));
        put_luts(&mut obj, tags::VOILUT_SEQUENCE, vec![lut(), lut()]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert!(image.uses_voi_lut());
        assert_eq!(image.note.as_deref(), Some("2 VOI LUTs, using the first"));

        put_luts(&mut obj, tags::VOILUT_SEQUENCE, vec![lut_item([3, 0, 8], words(&[0]))]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!((image.voi_lut, image.window), (None, window_from_min_max(&image.frame)));
        assert_eq!(image.note.as_deref(), Some("VOI LUT not supported (LUT Data too short), using W/L"));

        put_luts(&mut obj, tags::VOILUT_SEQUENCE, vec![]);
        assert_eq!(DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap().note, None);
    }

    #[test]
    fn voi_lut_first_mapped_value_is_signed_for_negative_modality_values() {
        let mut obj = dataset(Some(1), Some(3), 16, u16_pixels(&[0, 1024, 2048]));
        put_str(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "-1024");
        put_luts(
            &mut obj,
            tags::VOILUT_SEQUENCE,
            vec![lut_item([2, (-1i16) as u16, 16], words(&[0, 0xFFFF]))],
        );
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.frame.values, vec![-1024.0, 0.0, 1024.0]);
        assert_eq!(image.to_rgb().rgb, vec![0, 0, 0, 255, 255, 255, 255, 255, 255]);

        obj.remove_element(tags::RESCALE_INTERCEPT);
        put_luts(
            &mut obj,
            tags::MODALITY_LUT_SEQUENCE,
            vec![lut_item([0, 0, 16], words(&[100; 65536]))],
        );
        put_luts(&mut obj, tags::VOILUT_SEQUENCE, vec![lut_item([2, 100, 8], words(&[0, 255]))]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.frame.values, vec![100.0; 3]);
        assert_eq!(image.to_rgb().rgb, vec![0; 9]);
    }

    #[test]
    fn empty_lut_sequences_do_not_hide_functional_groups() {
        let mut obj = two_frames();
        put_luts(&mut obj, tags::VOILUT_SEQUENCE, vec![]);
        put_luts(&mut obj, tags::MODALITY_LUT_SEQUENCE, vec![]);
        let mut shared = voi_group("15", "10", None);
        shared.put(DataElement::new(
            tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![item(&[(tags::RESCALE_INTERCEPT, VR::DS, "1")])]),
        ));
        put_groups(&mut obj, tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE, vec![shared]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(
            (image.window, image.frame.values.clone()),
            (Window { center: 15.0, width: 10.0 }, vec![11.0, 21.0])
        );
    }

    fn item(elements: &[(Tag, VR, &str)]) -> InMemDicomObject {
        InMemDicomObject::from_element_iter(
            elements
                .iter()
                .map(|&(tag, vr, value)| DataElement::new(tag, vr, PrimitiveValue::from(value))),
        )
    }

    fn functional_group(macros: Vec<(Tag, InMemDicomObject)>) -> InMemDicomObject {
        InMemDicomObject::from_element_iter(
            macros
                .into_iter()
                .map(|(tag, item)| DataElement::new(tag, VR::SQ, DataSetSequence::from(vec![item]))),
        )
    }

    fn put_groups(obj: &mut InMemDicomObject, tag: Tag, groups: Vec<InMemDicomObject>) {
        obj.put(DataElement::new(tag, VR::SQ, DataSetSequence::from(groups)));
    }

    fn voi_group(center: &str, width: &str, function: Option<&str>) -> InMemDicomObject {
        let mut voi = item(&[(tags::WINDOW_CENTER, VR::DS, center), (tags::WINDOW_WIDTH, VR::DS, width)]);
        if let Some(function) = function {
            put_str(&mut voi, tags::VOILUT_FUNCTION, VR::CS, function);
        }
        functional_group(vec![(tags::FRAME_VOILUT_SEQUENCE, voi)])
    }

    fn rescale_group(slope: &str, intercept: &str) -> InMemDicomObject {
        let rescale = item(&[(tags::RESCALE_SLOPE, VR::DS, slope), (tags::RESCALE_INTERCEPT, VR::DS, intercept)]);
        functional_group(vec![(tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE, rescale)])
    }

    fn two_frames() -> InMemDicomObject {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20, 100, 200]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        obj
    }

    #[test]
    fn window_and_rescale_from_shared_functional_groups() {
        let mut obj = two_frames();
        let mut shared = voi_group("40\\400", "30\\2000", Some("SIGMOID"));
        shared.put(DataElement::new(
            tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![item(&[
                (tags::RESCALE_SLOPE, VR::DS, "2"),
                (tags::RESCALE_INTERCEPT, VR::DS, "-10"),
            ])]),
        ));
        put_groups(&mut obj, tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE, vec![shared]);
        put_groups(
            &mut obj,
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            vec![voi_group("1", "1", None), voi_group("2", "2", None)],
        );

        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(image.frame.values, vec![190.0, 390.0]);
        assert_eq!(image.window, Window { center: 40.0, width: 30.0 });
        assert_eq!((image.voi_function, image.note.clone()), (VoiFunction::Sigmoid, None));
        assert_eq!(image.with_frame(PixelSource::native(&obj), 0).unwrap().window, image.window);
    }

    #[test]
    fn window_from_per_frame_functional_groups() {
        let mut obj = two_frames();
        put_groups(
            &mut obj,
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            vec![voi_group("15", "10", None), voi_group("150", "100", Some("LINEAR_EXACT"))],
        );
        let first = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(
            (first.window, first.voi_function),
            (Window { center: 15.0, width: 10.0 }, VoiFunction::Linear)
        );
        let second = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(
            (second.window, second.voi_function),
            (
                Window {
                    center: 150.0,
                    width: 100.0
                },
                VoiFunction::LinearExact
            )
        );

        let next = first.with_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(
            (next.window, next.default_window, next.voi_function),
            (second.window, second.window, second.voi_function)
        );

        let mut adjusted = first.clone();
        adjusted.window = Window { center: 50.0, width: 9.0 };
        let next = adjusted.with_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(
            (next.window, next.default_window, next.voi_function),
            (adjusted.window, second.window, VoiFunction::Linear)
        );
    }

    #[test]
    fn rescale_from_per_frame_functional_groups() {
        let mut obj = two_frames();
        put_groups(
            &mut obj,
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            vec![rescale_group("1", "0"), rescale_group("0.5", "1")],
        );
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![10.0, 20.0]);
        assert_eq!(decode_frame(PixelSource::native(&obj), 1).unwrap().values, vec![51.0, 101.0]);
    }

    #[test]
    fn top_level_attributes_take_precedence_over_functional_groups() {
        let mut obj = two_frames();
        put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "15");
        put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "10");
        put_str(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1");
        let mut shared = voi_group("150", "100", Some("SIGMOID"));
        shared.put(DataElement::new(
            tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![item(&[(tags::RESCALE_SLOPE, VR::DS, "3")])]),
        ));
        put_groups(&mut obj, tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE, vec![shared]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(image.frame.values, vec![10.0, 20.0]);
        assert_eq!(
            (image.window, image.voi_function),
            (Window { center: 15.0, width: 10.0 }, VoiFunction::Linear)
        );
    }

    #[test]
    fn missing_per_frame_group_falls_back_to_min_max() {
        let mut obj = two_frames();
        put_groups(
            &mut obj,
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            vec![voi_group("15", "10", None)],
        );
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(image.window, window_from_min_max(&frame(&[10.0, 20.0])));
        let first = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!(first.with_frame(PixelSource::native(&obj), 1).unwrap(), image);
    }

    fn three_frames_without_window_in_frame_1(frame_1_group: InMemDicomObject) -> InMemDicomObject {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20, 100, 200, 50, 60]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "3");
        put_groups(
            &mut obj,
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            vec![voi_group("15", "10", None), frame_1_group, voi_group("55", "20", None)],
        );
        obj
    }

    #[test]
    fn frame_without_window_gets_same_default_when_stepping_or_opened_directly() {
        let frame_1_groups = [
            functional_group(vec![(tags::FRAME_VOILUT_SEQUENCE, InMemDicomObject::new_empty())]),
            voi_group("0", "0", None),
            rescale_group("1", "0"),
            InMemDicomObject::new_empty(),
        ];
        for frame_1_group in frame_1_groups {
            let obj = three_frames_without_window_in_frame_1(frame_1_group);
            let direct = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 1).unwrap();
            assert_eq!(
                (direct.default_window, direct.voi_function, direct.voi_lut.clone()),
                (window_from_min_max(&frame(&[10.0, 20.0])), VoiFunction::Linear, None)
            );
            let first = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
            let stepped = first.with_frame(PixelSource::native(&obj), 1).unwrap();
            assert_eq!(
                (stepped.window, stepped.default_window, stepped.voi_function, stepped.voi_lut.clone()),
                (direct.window, direct.default_window, direct.voi_function, direct.voi_lut.clone())
            );
            let back = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 2)
                .unwrap()
                .with_frame(PixelSource::native(&obj), 1)
                .unwrap();
            assert_eq!(back.default_window, direct.default_window);
            assert_eq!(
                stepped.with_frame(PixelSource::native(&obj), 2).unwrap().window,
                Window { center: 55.0, width: 20.0 }
            );
        }
    }

    #[test]
    fn adjusted_window_is_kept_when_stepping_to_frame_without_window() {
        let obj = three_frames_without_window_in_frame_1(InMemDicomObject::new_empty());
        let mut adjusted = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        adjusted.window = Window { center: 50.0, width: 9.0 };
        let next = adjusted.with_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(
            (next.window, next.default_window),
            (
                adjusted.window,
                DecodedImage::from_dataset_frame(PixelSource::native(&obj), 1)
                    .unwrap()
                    .default_window
            )
        );
        assert_eq!(next.with_frame(PixelSource::native(&obj), 2).unwrap().window, adjusted.window);
    }

    #[test]
    fn voi_lut_is_not_kept_when_stepping_to_frame_without_voi() {
        let mut obj = two_frames();
        put_groups(
            &mut obj,
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            vec![voi_lut_group(lut_item([2, 10, 8], words(&[0, 255]))), InMemDicomObject::new_empty()],
        );
        let first = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert!(first.uses_voi_lut());
        assert_eq!(
            first.with_frame(PixelSource::native(&obj), 1).unwrap(),
            DecodedImage::from_dataset_frame(PixelSource::native(&obj), 1).unwrap()
        );
    }

    fn voi_lut_group(lut: InMemDicomObject) -> InMemDicomObject {
        let mut voi = InMemDicomObject::new_empty();
        put_luts(&mut voi, tags::VOILUT_SEQUENCE, vec![lut]);
        functional_group(vec![(tags::FRAME_VOILUT_SEQUENCE, voi)])
    }

    fn modality_lut_group(lut: InMemDicomObject) -> InMemDicomObject {
        let mut transformation = InMemDicomObject::new_empty();
        put_luts(&mut transformation, tags::MODALITY_LUT_SEQUENCE, vec![lut]);
        functional_group(vec![(tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE, transformation)])
    }

    #[test]
    fn modality_lut_from_functional_groups() {
        let mut obj = two_frames();
        let shared = modality_lut_group(lut_item([2, 10, 16], words(&[1, 2])));
        put_groups(&mut obj, tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE, vec![shared]);
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![1.0, 2.0]);
        assert_eq!(decode_frame(PixelSource::native(&obj), 1).unwrap().values, vec![2.0, 2.0]);

        let mut obj = two_frames();
        put_groups(
            &mut obj,
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            vec![rescale_group("2", "0"), modality_lut_group(lut_item([1, 0, 8], words(&[7])))],
        );
        assert_eq!(decode_frame(PixelSource::native(&obj), 0).unwrap().values, vec![20.0, 40.0]);
        assert_eq!(decode_frame(PixelSource::native(&obj), 1).unwrap().values, vec![7.0, 7.0]);
    }

    #[test]
    fn voi_lut_from_shared_functional_groups() {
        let mut obj = two_frames();
        let shared = voi_lut_group(lut_item([2, 10, 8], words(&[0, 255])));
        put_groups(&mut obj, tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE, vec![shared]);
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert!(image.uses_voi_lut());
        assert_eq!(image.to_rgb().rgb, vec![0, 0, 0, 255, 255, 255]);
        let next = image.with_frame(PixelSource::native(&obj), 1).unwrap();
        assert!(next.uses_voi_lut());
        assert_eq!(
            (next.voi_lut.clone(), next.default_window),
            (image.voi_lut.clone(), image.default_window)
        );
        assert_eq!(next.to_rgb().rgb, vec![255; 6]);
    }

    #[test]
    fn voi_lut_from_per_frame_functional_groups() {
        let mut obj = two_frames();
        let lut_0 = lut_item([2, 10, 8], words(&[0, 255]));
        let lut_1 = lut_item([2, 100, 8], words(&[255, 0]));
        put_groups(
            &mut obj,
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            vec![voi_lut_group(lut_0), voi_lut_group(lut_1)],
        );
        let first = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        let second = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 1).unwrap();
        assert!(first.uses_voi_lut() && second.uses_voi_lut());
        assert_ne!(first.voi_lut, second.voi_lut);
        assert_eq!(second.default_window, first.default_window);
        assert_eq!(second.to_rgb().rgb, vec![255, 255, 255, 0, 0, 0]);

        let next = first.with_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(next, second);

        let mut adjusted = first.clone();
        adjusted.window = Window { center: 50.0, width: 9.0 };
        let next = adjusted.with_frame(PixelSource::native(&obj), 1).unwrap();
        assert!(!next.uses_voi_lut());
        assert_eq!((next.window, next.voi_lut), (adjusted.window, second.voi_lut.clone()));

        put_groups(
            &mut obj,
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            vec![voi_group("15", "10", None), voi_lut_group(lut_item([2, 100, 8], words(&[255, 0])))],
        );
        let first = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        let next = first.with_frame(PixelSource::native(&obj), 1).unwrap();
        assert_eq!(next, DecodedImage::from_dataset_frame(PixelSource::native(&obj), 1).unwrap());
        let back = next.with_frame(PixelSource::native(&obj), 0).unwrap();
        assert_eq!((back.window, back.voi_lut.clone(), back.uses_voi_lut()), (first.window, None, false));
    }

    #[test]
    fn monochrome1_is_inverted() {
        let mut obj = dataset(Some(1), Some(3), 8, u8_pixels(&[0, 100, 200]));
        put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME1 ");
        let image = DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap();
        assert!(image.invert);
        assert_eq!(image.to_rgb().rgb, vec![255, 255, 255, 127, 127, 127, 0, 0, 0]);
    }

    fn rgb_image(width: u32, height: u32, rgb: Vec<u8>) -> RgbImage {
        RgbImage { width, height, rgb }
    }

    fn upload_chunks_with(rgb: &RgbImage, compress: bool) -> (Vec<(String, String)>, UploadStats) {
        let mut out = Vec::new();
        let stats = KittyImage::new(rgb.width, rgb.height, rgb)
            .upload(rgb, compress, &mut UploadBuffers::default(), &mut out)
            .unwrap();
        assert_eq!(stats.sent_bytes, out.len());
        assert_eq!(stats.raw_bytes, rgb.rgb.len());
        let out = String::from_utf8(out).unwrap();
        let chunks = out
            .strip_suffix("\x1b\\")
            .unwrap()
            .split("\x1b\\")
            .map(|code| {
                let (control, payload) = code.strip_prefix("\x1b_G").unwrap().split_once(';').unwrap();
                (control.to_string(), payload.to_string())
            })
            .collect();
        (chunks, stats)
    }

    fn upload_chunks(rgb: &RgbImage) -> Vec<(String, String)> {
        upload_chunks_with(rgb, false).0
    }

    fn joined_payload(chunks: &[(String, String)]) -> Vec<u8> {
        assert!(chunks.iter().all(|(_, payload)| payload.len() <= UPLOAD_CHUNK_SIZE));
        let (last, rest) = chunks.split_last().unwrap();
        assert!(last.0.ends_with("m=0"), "{:?}", last.0);
        assert!(rest.iter().all(|(control, _)| control.ends_with("m=1")));
        assert!(chunks[1..].iter().all(|(control, _)| control.starts_with("q=2,m=")));
        let payload: String = chunks.iter().map(|(_, payload)| payload.as_str()).collect();
        STANDARD.decode(payload).unwrap()
    }

    #[test]
    fn upload_is_chunked() {
        let buffer: Vec<u8> = (0..60u32 * 40 * 3).map(|i| (i % 251) as u8).collect();
        let chunks = upload_chunks(&rgb_image(60, 40, buffer.clone()));

        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].0, format!("a=t,f=24,s=60,v=40,i={IMAGE_ID},q=2,m=1"));
        assert_eq!(chunks[1].0, "q=2,m=1");
        assert_eq!(chunks[2].0, "q=2,m=0");
        assert_eq!(joined_payload(&chunks), buffer);
    }

    #[test]
    fn small_upload_is_a_single_chunk() {
        let chunks = upload_chunks(&rgb_image(1, 1, vec![1, 2, 3]));
        assert_eq!(
            chunks,
            vec![(format!("a=t,f=24,s=1,v=1,i={IMAGE_ID},q=2,m=0"), STANDARD.encode([1, 2, 3]))]
        );
    }

    #[test]
    fn upload_payload_round_trips_for_all_chunk_boundaries() {
        for len in [
            UPLOAD_CHUNK_RAW - 3,
            UPLOAD_CHUNK_RAW,
            UPLOAD_CHUNK_RAW + 3,
            2 * UPLOAD_CHUNK_RAW,
            5000 * 3,
        ] {
            let pixels = (len / 3) as u32;
            let buffer: Vec<u8> = (0..len).map(|i| (i * 7 % 256) as u8).collect();
            let chunks = upload_chunks(&rgb_image(pixels, 1, buffer.clone()));
            assert_eq!(chunks.len(), len.div_ceil(UPLOAD_CHUNK_RAW), "{len}");
            assert_eq!(joined_payload(&chunks), buffer, "{len}");
        }
    }

    fn zlib_decode(data: &[u8]) -> Vec<u8> {
        use std::io::Read;
        let mut decoded = Vec::new();
        flate2::read::ZlibDecoder::new(data).read_to_end(&mut decoded).unwrap();
        decoded
    }

    fn ct_like_rgb(width: u32, height: u32) -> RgbImage {
        let rgb = (0..width * height)
            .flat_map(|i| {
                let (x, y) = (i % width, i / width);
                let inside = x.abs_diff(width / 2).pow(2) + y.abs_diff(height / 2).pow(2) < (width / 3).pow(2);
                let gray = if inside { (100 + (x * 3 + y * 5) % 50) as u8 } else { 0 };
                [gray; 3]
            })
            .collect();
        rgb_image(width, height, rgb)
    }

    #[test]
    fn compressed_upload_round_trips() {
        let image = ct_like_rgb(128, 96);
        let (chunks, stats) = upload_chunks_with(&image, true);
        assert!(stats.compressed);
        assert!(chunks[0].0.starts_with("a=t,f=24,o=z,s=128,v=96,"), "{}", chunks[0].0);
        assert_eq!(zlib_decode(&joined_payload(&chunks)), image.rgb);
        assert!(stats.sent_bytes * 3 < image.rgb.len(), "{stats:?}");
    }

    #[test]
    fn small_images_are_not_compressed() {
        let image = ct_like_rgb(60, 40);
        assert!(image.rgb.len() < MIN_COMPRESSED_UPLOAD_BYTES);
        let (chunks, stats) = upload_chunks_with(&image, true);
        assert!(!stats.compressed);
        assert!(!chunks[0].0.contains("o=z"), "{}", chunks[0].0);
        assert_eq!(joined_payload(&chunks), image.rgb);
    }

    #[test]
    fn upload_buffers_are_reused() {
        let mut buffers = UploadBuffers::default();
        for (image, compress) in [
            (ct_like_rgb(128, 96), true),
            (ct_like_rgb(64, 64), false),
            (ct_like_rgb(100, 90), true),
        ] {
            let mut out = Vec::new();
            KittyImage::new(image.width, image.height, &image)
                .upload(&image, compress, &mut buffers, &mut out)
                .unwrap();
            let mut fresh = Vec::new();
            KittyImage::new(image.width, image.height, &image)
                .upload(&image, compress, &mut UploadBuffers::default(), &mut fresh)
                .unwrap();
            assert_eq!(out, fresh);
        }
    }

    #[test]
    fn image_transport_compression() {
        assert!(ImageTransport::default().compress());
        assert!(ImageTransport::Zlib.compress());
        assert!(!ImageTransport::Direct.compress());
    }

    #[test]
    fn fit_size_keeps_the_aspect_ratio_and_never_upscales() {
        assert_eq!(fit_size(512, 512, 256.0, 1000.0), (256, 256));
        assert_eq!(fit_size(1024, 512, 300.0, 300.0), (300, 150));
        assert_eq!(fit_size(512, 1024, 300.0, 300.0), (150, 300));
        assert_eq!(fit_size(512, 512, 2000.0, 2000.0), (512, 512));
        assert_eq!(fit_size(3000, 10, 100.0, 100.0), (100, 1));
        assert_eq!(fit_size(512, 512, 0.0, 0.0), (512, 512));
        assert_eq!(fit_size(512, 512, f64::NAN, 100.0), (512, 512));
    }

    #[test]
    fn downscale_averages_boxes() {
        let image = rgb_image(2, 2, vec![0, 0, 0, 100, 10, 0, 200, 20, 0, 100, 10, 3]);
        assert_eq!(downscale_rgb(&image, 1, 1).rgb, vec![100, 10, 1]);

        let image = rgb_image(4, 1, vec![0, 0, 0, 10, 10, 10, 100, 100, 100, 200, 200, 200]);
        assert_eq!(downscale_rgb(&image, 2, 1), rgb_image(2, 1, vec![5, 5, 5, 150, 150, 150]));
    }

    #[test]
    fn downscale_sizes_and_edge_cases() {
        let uniform = rgb_image(7, 5, [9, 99, 199].repeat(35));
        let small = downscale_rgb(&uniform, 3, 2);
        assert_eq!((small.width, small.height), (3, 2));
        assert_eq!(small.rgb, [9, 99, 199].repeat(6));

        assert_eq!(downscale_rgb(&uniform, 10, 10), uniform, "no upscaling");
        assert_eq!(downscale_rgb(&uniform, 0, 0), rgb_image(1, 1, vec![9, 99, 199]));
        let column = downscale_rgb(&rgb_image(1, 5, [1, 2, 3].repeat(5)), 1, 2);
        assert_eq!(column, rgb_image(1, 2, [1, 2, 3].repeat(2)));

        let image = ct_like_rgb(512, 384);
        let (w, h) = fit_size(512, 384, 200.0, 200.0);
        let scaled = downscale_rgb(&image, w, h);
        assert_eq!((scaled.width, scaled.height, scaled.rgb.len()), (200, 150, 200 * 150 * 3));
    }

    #[test]
    fn scaled_source_rect_stays_inside_the_uploaded_image() {
        for (logical, uploaded) in [
            ((512, 512), (200, 200)),
            ((640, 480), (333, 250)),
            ((3000, 10), (100, 1)),
            ((7, 5), (3, 2)),
        ] {
            for zoom in [1.0, 1.3, 2.0, 5.5, MAX_ZOOM] {
                for pan in [-1e6, -37.0, 0.0, 11.0, 1e6] {
                    let view = ImageView {
                        zoom,
                        pan_x: pan,
                        pan_y: -pan,
                    };
                    let p = compute_placement(logical.0, logical.1, 80, 40, 0.5, view).unwrap();
                    let scaled = scale_source_rect(p, logical, uploaded);
                    assert_eq!((scaled.col, scaled.row, scaled.c, scaled.r), (p.col, p.row, p.c, p.r));
                    assert!(scaled.w >= 1 && scaled.h >= 1, "{scaled:?}");
                    assert!(
                        scaled.x + scaled.w <= uploaded.0 && scaled.y + scaled.h <= uploaded.1,
                        "{logical:?} {view:?} {scaled:?}"
                    );
                }
            }
        }
        let p = compute_placement(
            512,
            512,
            80,
            40,
            0.5,
            ImageView {
                zoom: 2.0,
                ..ImageView::default()
            },
        )
        .unwrap();
        let scaled = scale_source_rect(p, (512, 512), (256, 256));
        assert_eq!((scaled.x, scaled.y, scaled.w, scaled.h), (64, 64, 128, 128));
        assert_eq!(scale_source_rect(p, (512, 512), (512, 512)), p);
    }

    #[test]
    fn downscaled_image_is_placed_with_the_logical_size() {
        let uploaded = rgb_image(256, 256, vec![0; 256 * 256 * 3]);
        let image = KittyImage::new(512, 512, &uploaded);
        assert!(image.is_downscaled());
        assert_eq!((image.width(), image.height()), (512, 512));
        let mut out = Vec::new();
        image
            .place(
                &mut out,
                Rect::new(0, 0, 80, 40),
                0.5,
                ImageView {
                    zoom: 2.0,
                    ..ImageView::default()
                },
            )
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("x=64,y=64,w=128,h=128,c=80,r=40"), "{out:?}");
    }

    /// Fit logic of `KittyImage::place` before zoom and pan were added: (col, row, columns, rows).
    fn previous_fit(img_w: u32, img_h: u32, cols: u16, rows: u16) -> (u16, u16, u16, u16) {
        let image_ratio = img_w as f64 / img_h as f64;
        let available_ratio = cols as f64 * 0.5 / rows as f64;
        if image_ratio > available_ratio {
            let r = (cols as f64 * 0.5 / image_ratio).round().max(1.0) as u16;
            (0, rows.saturating_sub(r) / 2, cols, r)
        } else {
            let c = (rows as f64 * image_ratio / 0.5).round().max(1.0) as u16;
            (cols.saturating_sub(c) / 2, 0, c, rows)
        }
    }

    fn zoomed(zoom: f64, pan_x: f64, pan_y: f64) -> ImageView {
        ImageView { zoom, pan_x, pan_y }
    }

    #[test]
    fn zoom_one_equals_previous_fit() {
        for (img_w, img_h, cols, rows) in [
            (512, 512, 80, 40),
            (512, 512, 100, 30),
            (640, 480, 60, 50),
            (100, 400, 90, 20),
            (3000, 10, 50, 50),
        ] {
            let p = compute_placement(img_w, img_h, cols, rows, 0.5, ImageView::default()).unwrap();
            assert_eq!(
                (p.col, p.row, p.c, p.r),
                previous_fit(img_w, img_h, cols, rows),
                "{img_w}x{img_h} in {cols}x{rows}"
            );
            assert_eq!((p.x, p.y, p.w, p.h), (0, 0, img_w, img_h));
        }
    }

    #[test]
    fn zoom_two_halves_the_source_rect() {
        let p = compute_placement(512, 512, 80, 40, 0.5, zoomed(2.0, 0.0, 0.0)).unwrap();
        assert_eq!((p.x, p.y, p.w, p.h), (128, 128, 256, 256));
        assert_eq!((p.col, p.row, p.c, p.r), (0, 0, 80, 40));
    }

    #[test]
    fn zoom_first_fills_the_free_space_of_a_letterboxed_image() {
        let p = compute_placement(512, 512, 120, 40, 0.5, zoomed(1.5, 0.0, 0.0)).unwrap();
        assert_eq!((p.x, p.w, p.c), (0, 512, 120));
        assert_eq!(p.r, 40);
        assert!(p.h < 512 && p.y > 0, "{p:?}");
    }

    #[test]
    fn pan_is_clamped_at_the_image_edges() {
        let p = compute_placement(512, 512, 80, 40, 0.5, zoomed(2.0, -1000.0, 1000.0)).unwrap();
        assert_eq!((p.x, p.y, p.w, p.h), (0, 256, 256, 256));
        assert_eq!((p.pan_x, p.pan_y), (-128.0, 128.0));

        let p = compute_placement(512, 512, 80, 40, 0.5, zoomed(1.0, 50.0, 50.0)).unwrap();
        assert_eq!((p.x, p.y, p.pan_x, p.pan_y), (0, 0, 0.0, 0.0));
    }

    #[test]
    fn zoom_preserves_aspect_ratio() {
        for zoom in [1.0, 1.25, 2.0, 3.7, 8.0] {
            for (img_w, img_h, cols, rows) in [(512, 512, 80, 40), (640, 480, 60, 50), (100, 400, 90, 20)] {
                let p = compute_placement(img_w, img_h, cols, rows, 0.5, zoomed(zoom, 0.0, 0.0)).unwrap();
                let source_ratio = p.w as f64 / p.h as f64;
                let cells_ratio = p.c as f64 * 0.5 / p.r as f64;
                assert!(
                    (source_ratio / cells_ratio - 1.0).abs() < 0.1,
                    "zoom {zoom} {img_w}x{img_h} in {cols}x{rows}: {p:?}"
                );
            }
        }
    }

    #[test]
    fn zoom_is_limited() {
        let low = compute_placement(512, 512, 80, 40, 0.5, zoomed(0.1, 0.0, 0.0)).unwrap();
        assert_eq!(low, compute_placement(512, 512, 80, 40, 0.5, ImageView::default()).unwrap());
        let high = compute_placement(512, 512, 80, 40, 0.5, zoomed(1e9, 0.0, 0.0)).unwrap();
        assert_eq!(high.w, 16);
    }

    #[test]
    fn empty_area_has_no_placement() {
        assert_eq!(compute_placement(512, 512, 0, 40, 0.5, ImageView::default()), None);
        assert_eq!(compute_placement(0, 512, 80, 40, 0.5, ImageView::default()), None);
    }

    #[test]
    fn cell_ratio_from_window_size_with_fallback() {
        use crossterm::terminal::WindowSize;
        let size = |columns, rows, width, height| WindowSize {
            columns,
            rows,
            width,
            height,
        };
        assert_eq!(cell_ratio(None), DEFAULT_CELL_WIDTH_OVER_HEIGHT);
        assert_eq!(cell_ratio(Some(size(80, 24, 0, 0))), DEFAULT_CELL_WIDTH_OVER_HEIGHT);
        assert_eq!(cell_ratio(Some(size(100, 50, 800, 1000))), 0.4);
    }

    #[test]
    fn placement_uses_source_rect_and_cells() {
        let image = KittyImage::new(2, 2, &rgb_image(2, 2, vec![0; 12]));
        let mut out = Vec::new();
        image.place(&mut out, Rect::new(10, 5, 4, 2), 0.5, ImageView::default()).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.ends_with(&format!(
                "\x1b_Ga=p,i={IMAGE_ID},p={PLACEMENT_ID},x=0,y=0,w=2,h=2,c=4,r=2,C=1,q=2\x1b\\"
            )),
            "{out:?}"
        );
    }

    fn with_fragments(
        obj: &InMemDicomObject,
        transfer_syntax: &str,
        offsets: Vec<u32>,
        fragments: Vec<Vec<u8>>,
    ) -> FileDicomObject<InMemDicomObject> {
        let mut obj = obj.clone();
        obj.put(DataElement::new(
            tags::PIXEL_DATA,
            VR::OB,
            Value::PixelSequence(PixelFragmentSequence::new(offsets, fragments)),
        ));
        obj.with_meta(
            dicom_object::meta::FileMetaTableBuilder::new()
                .transfer_syntax(transfer_syntax)
                .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.7")
                .media_storage_sop_instance_uid("2.25.1"),
        )
        .unwrap()
    }

    fn decode_file(file: &FileDicomObject<InMemDicomObject>, frame: u32) -> Result<DecodedImage, String> {
        DecodedImage::from_dataset_frame(PixelSource::file(file, None), frame)
    }

    fn image_dataset(rows: u16, columns: u16, bits_allocated: u16, photometric: &str, samples_per_pixel: u16) -> InMemDicomObject {
        let mut obj = dataset(Some(rows), Some(columns), bits_allocated, None);
        put_us(&mut obj, tags::SAMPLES_PER_PIXEL, samples_per_pixel);
        put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, photometric);
        obj
    }

    fn with_native_pixels(obj: &InMemDicomObject, samples: &[u16]) -> InMemDicomObject {
        let mut obj = obj.clone();
        let bits_allocated = optional_uint(&obj, tags::BITS_ALLOCATED);
        let value = if bits_allocated == Some(8) {
            PrimitiveValue::U8(samples.iter().map(|&v| v as u8).collect())
        } else {
            PrimitiveValue::U16(samples.into())
        };
        obj.put(DataElement::new(tags::PIXEL_DATA, VR::OW, value));
        obj
    }

    fn rle(samples: &[u16], samples_per_pixel: usize, bits_allocated: usize) -> Vec<u8> {
        crate::pixel_codec::tests::rle_encode(samples, samples_per_pixel, bits_allocated / 8)
    }

    #[test]
    fn rle_matches_native_decoding() {
        let mut signed = image_dataset(2, 3, 16, "MONOCHROME2", 1);
        put_us(&mut signed, tags::BITS_STORED, 12);
        put_us(&mut signed, tags::HIGH_BIT, 11);
        put_us(&mut signed, tags::PIXEL_REPRESENTATION, 1);
        let mut palette = image_dataset(1, 4, 8, "PALETTE COLOR", 1);
        put_palette(
            &mut palette,
            [4, 0, 8],
            [words(&[0, 10, 20, 30]), words(&[1, 11, 21, 31]), words(&[2, 12, 22, 32])],
        );
        let cases: Vec<(&str, InMemDicomObject, Vec<u16>)> = vec![
            ("8 bit", image_dataset(2, 3, 8, "MONOCHROME2", 1), vec![0, 0, 0, 0, 7, 255]),
            ("16 bit", image_dataset(2, 2, 16, "MONOCHROME1", 1), vec![0x1234, 0xFFFF, 0, 0x8000]),
            ("signed 12 bit", signed, vec![0x0FFF, 0x0800, 0x07FF, 0, 1, 0x0FFE]),
            ("rgb", image_dataset(1, 2, 8, "RGB", 3), vec![255, 0, 0, 10, 20, 30]),
            ("ybr full", image_dataset(1, 2, 8, "YBR_FULL", 3), vec![128, 128, 128, 200, 90, 160]),
            (
                "rgb 16 bit",
                image_dataset(1, 2, 16, "RGB", 3),
                vec![65535, 0, 0, 1000, 20000, 30000],
            ),
            ("palette", palette, vec![0, 1, 2, 3]),
        ];
        for (name, obj, samples) in cases {
            let samples_per_pixel = optional_uint(&obj, tags::SAMPLES_PER_PIXEL).unwrap() as usize;
            let bits_allocated = optional_uint(&obj, tags::BITS_ALLOCATED).unwrap() as usize;
            let native = with_native_pixels(&obj, &samples);
            let mut encapsulated = obj.clone();
            if samples_per_pixel == 3 {
                put_us(&mut encapsulated, tags::PLANAR_CONFIGURATION, 1);
            }
            let file = with_fragments(
                &encapsulated,
                "1.2.840.10008.1.2.5",
                vec![],
                vec![rle(&samples, samples_per_pixel, bits_allocated)],
            );
            assert_eq!(
                decode_file(&file, 0),
                DecodedImage::from_dataset_frame(PixelSource::native(&native), 0),
                "{name}"
            );
        }
    }

    #[test]
    fn rle_ybr_full_422_is_decoded_at_full_resolution() {
        let samples = [128, 128, 128, 200, 90, 160];
        let file = with_fragments(
            &image_dataset(1, 2, 8, "YBR_FULL_422", 3),
            "1.2.840.10008.1.2.5",
            vec![],
            vec![rle(&samples, 3, 8)],
        );
        let native = with_native_pixels(&image_dataset(1, 2, 8, "YBR_FULL", 3), &samples);
        assert_eq!(
            decode_file(&file, 0).unwrap().to_rgb(),
            DecodedImage::from_dataset_frame(PixelSource::native(&native), 0).unwrap().to_rgb()
        );
    }

    #[test]
    fn rle_multi_frame_with_cache() {
        let mut obj = image_dataset(1, 3, 16, "MONOCHROME2", 1);
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "3");
        let frames: Vec<Vec<u16>> = (0..3).map(|f| vec![f * 100, f * 100 + 1, 4000]).collect();
        let file = with_fragments(&obj, "1.2.840.10008.1.2.5", vec![], frames.iter().map(|f| rle(f, 1, 16)).collect());
        let native = with_native_pixels(&obj, &frames.concat());

        let cache = FrameCache::default();
        let source = PixelSource::file(&file, Some(&cache));
        let first = DecodedImage::from_dataset_frame(source, 0).unwrap();
        assert_eq!(cache.len(), 1);
        for frame in [2, 1, 2] {
            assert_eq!(
                first.with_frame(source, frame),
                first.with_frame(PixelSource::native(&native), frame),
                "frame {frame}"
            );
        }
        assert_eq!(cache.len(), 3);
        assert_eq!(
            first.with_frame(source, 3),
            Err("Image not supported: frame 4 of 3 requested".to_string())
        );

        let full = FrameCache::with_budget(10);
        let source = PixelSource::file(&file, Some(&full));
        assert_eq!(decode_file(&file, 1), DecodedImage::from_dataset_frame(source, 1));
        assert_eq!(full.len(), 1, "a 6-byte frame fits");
        assert!(DecodedImage::from_dataset_frame(source, 2).is_ok());
        assert_eq!(full.len(), 1, "the budget stops caching");
    }

    #[test]
    fn corrupt_rle_is_reported() {
        let file = with_fragments(
            &image_dataset(1, 2, 8, "MONOCHROME2", 1),
            "1.2.840.10008.1.2.5",
            vec![],
            vec![vec![1; 10]],
        );
        assert_eq!(
            decode_file(&file, 0),
            Err("RLE decode failed: fragment of 10 bytes is shorter than the header".to_string())
        );
    }

    #[test]
    fn encapsulated_uncompressed_is_native_data() {
        let mut obj = image_dataset(1, 2, 16, "MONOCHROME2", 1);
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        let samples = [1u16, 2, 300, 4000];
        let bytes: Vec<u8> = samples.iter().flat_map(|v| v.to_le_bytes()).collect();
        let file = with_fragments(
            &obj,
            "1.2.840.10008.1.2.1.98",
            vec![],
            vec![bytes[..4].to_vec(), bytes[4..].to_vec()],
        );
        let native = with_native_pixels(&obj, &samples);
        for frame in 0..2 {
            assert_eq!(
                decode_file(&file, frame),
                DecodedImage::from_dataset_frame(PixelSource::native(&native), frame)
            );
        }
    }

    fn jpeg(pixels: &[u8], width: u16, height: u16, color: jpeg_encoder::ColorType) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut out, 100);
        encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_4_4);
        encoder.encode(pixels, width, height, color).unwrap();
        out
    }

    fn gray_ramp(width: usize, height: usize, offset: usize) -> Vec<u8> {
        (0..width * height)
            .map(|i| ((i % width) * 8 + (i / width) * 4 + offset) as u8)
            .collect()
    }

    fn assert_near(actual: &[f32], expected: &[u8], tolerance: f32) {
        assert_eq!(actual.len(), expected.len());
        for (i, (&a, &e)) in actual.iter().zip(expected).enumerate() {
            assert!((a - f32::from(e)).abs() <= tolerance, "sample {i}: {a} vs {e}");
        }
    }

    #[test]
    fn jpeg_baseline_monochrome() {
        let pixels = gray_ramp(16, 8, 0);
        let file = with_fragments(
            &image_dataset(8, 16, 8, "MONOCHROME2", 1),
            "1.2.840.10008.1.2.4.50",
            vec![],
            vec![jpeg(&pixels, 16, 8, jpeg_encoder::ColorType::Luma)],
        );
        let image = decode_file(&file, 0).unwrap();
        assert_eq!(image.color, ColorModel::Monochrome);
        assert_eq!(image.note, None);
        assert_near(&image.frame.values, &pixels, 3.0);
        assert_eq!(image.window, window_from_min_max(&image.frame));
    }

    #[test]
    fn jpeg_8_bit_with_more_bits_stored_uses_the_jpeg_precision() {
        let pixels = gray_ramp(16, 8, 0);
        let mut obj = image_dataset(8, 16, 16, "MONOCHROME2", 1);
        put_us(&mut obj, tags::BITS_STORED, 12);
        let file = with_fragments(
            &obj,
            "1.2.840.10008.1.2.4.51",
            vec![],
            vec![jpeg(&pixels, 16, 8, jpeg_encoder::ColorType::Luma)],
        );
        let image = decode_file(&file, 0).unwrap();
        assert_eq!(image.note.as_deref(), Some("JPEG precision 8, BitsStored 12; using JPEG precision"));
        assert_near(&image.frame.values, &pixels, 3.0);
    }

    #[test]
    fn jpeg_color_is_converted_to_rgb() {
        let rgb: Vec<u8> = (0..16 * 8).flat_map(|i| [(i * 2) as u8, 100, 255 - i as u8]).collect();
        let fragment = jpeg(&rgb, 16, 8, jpeg_encoder::ColorType::Rgb);
        for (photometric, note) in [
            ("YBR_FULL_422", None),
            ("YBR_FULL", None),
            ("RGB", None),
            ("YBR_PARTIAL_422", Some("partial range treated as full")),
        ] {
            let file = with_fragments(
                &image_dataset(8, 16, 8, photometric, 3),
                "1.2.840.10008.1.2.4.50",
                vec![],
                vec![fragment.clone()],
            );
            let image = decode_file(&file, 0).unwrap();
            assert_eq!(image.color, ColorModel::Rgb, "{photometric}");
            assert_eq!(image.note.as_deref(), note, "{photometric}");
            assert_near(&image.frame.values, &rgb, 3.0);
        }
    }

    fn jpeg_frames() -> (InMemDicomObject, Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let mut obj = image_dataset(8, 16, 8, "MONOCHROME2", 1);
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "3");
        let pixels: Vec<Vec<u8>> = (0..3).map(|f| gray_ramp(16, 8, f * 60)).collect();
        let jpegs = pixels.iter().map(|p| jpeg(p, 16, 8, jpeg_encoder::ColorType::Luma)).collect();
        (obj, pixels, jpegs)
    }

    fn split_in_two(fragments: &[Vec<u8>]) -> Vec<Vec<u8>> {
        fragments
            .iter()
            .flat_map(|f| {
                let (a, b) = f.split_at(f.len() / 2);
                [a.to_vec(), b.to_vec()]
            })
            .collect()
    }

    #[test]
    fn jpeg_multi_frame_layouts() {
        let (obj, pixels, jpegs) = jpeg_frames();
        let split = split_in_two(&jpegs);
        let offsets: Vec<u32> = [0, 2, 4]
            .iter()
            .map(|&first| split[..first].iter().map(|f| 8 + f.len() as u32).sum())
            .collect();
        let mut extended = obj.clone();
        extended.put(DataElement::new(
            tags::EXTENDED_OFFSET_TABLE,
            VR::OV,
            PrimitiveValue::U64(offsets.iter().map(|&o| u64::from(o)).collect()),
        ));
        let files = [
            (
                "one fragment per frame",
                with_fragments(&obj, "1.2.840.10008.1.2.4.50", vec![], jpegs.clone()),
            ),
            (
                "basic offset table",
                with_fragments(&obj, "1.2.840.10008.1.2.4.50", offsets.clone(), split.clone()),
            ),
            ("split at SOI", with_fragments(&obj, "1.2.840.10008.1.2.4.50", vec![], split.clone())),
            (
                "extended offset table",
                with_fragments(&extended, "1.2.840.10008.1.2.4.50", vec![], split.clone()),
            ),
        ];
        for (name, file) in files {
            let first = decode_file(&file, 0).unwrap();
            for frame in 0..3 {
                let image = first.with_frame(PixelSource::file(&file, None), frame).unwrap();
                assert_near(&image.frame.values, &pixels[frame as usize], 3.0);
            }
            assert_eq!(
                first.with_frame(PixelSource::file(&file, None), 3),
                Err("Image not supported: frame 4 of 3 requested".to_string()),
                "{name}"
            );
        }
    }

    #[test]
    fn jpeg_size_mismatch_and_missing_frames_are_errors() {
        let (obj, _, jpegs) = jpeg_frames();
        let mut small = obj.clone();
        put_us(&mut small, tags::ROWS, 4);
        let file = with_fragments(&small, "1.2.840.10008.1.2.4.50", vec![], jpegs.clone());
        assert_eq!(decode_file(&file, 0), Err("JPEG frame is 16x8x1, header says 16x4x1".to_string()));

        let file = with_fragments(
            &obj,
            "1.2.840.10008.1.2.4.50",
            vec![],
            vec![jpegs[0].clone(), vec![0xFF, 0xD8, 0, 0]],
        );
        let first = decode_file(&file, 0).unwrap();
        let broken = first.with_frame(PixelSource::file(&file, None), 1);
        assert!(
            broken.as_ref().is_err_and(|e| e.starts_with("JPEG decode failed (frame 2): ")),
            "{broken:?}"
        );
        assert_eq!(
            first.with_frame(PixelSource::file(&file, None), 2),
            Err("Image not supported: no pixel data for frame 3".to_string())
        );
    }

    fn compressed_test_file(name: &str) -> FileDicomObject<InMemDicomObject> {
        let path = std::path::Path::new("testdata-compressed").join(name);
        crate::file_open::open_file(&path).unwrap_or_else(|err| panic!("{} (Git LFS pointer not fetched?): {err}", path.display()))
    }

    /// Pixel (x, y) of frame f is (y * 64 + x) * scale + offset + f * step, see testdata-compressed/generate.sh.
    fn generated_values(scale: f32, offset: f32, step: f32, frame: u32) -> Vec<f32> {
        (0..4096).map(|i| i as f32 * scale + offset + frame as f32 * step).collect()
    }

    #[test]
    fn jpeg_lossless_files() {
        let file = compressed_test_file("jpeg-lossless-sv1-signed16.dcm");
        let first = decode_file(&file, 0).unwrap();
        assert_eq!(first.note, None);
        assert_eq!(first.frame.values, generated_values(16.0, -32768.0, 8.0, 0));
        let second = first.with_frame(PixelSource::file(&file, None), 1).unwrap();
        assert_eq!(second.frame.values, generated_values(16.0, -32768.0, 8.0, 1));

        let file = compressed_test_file("jpeg-lossless-sv6-12bit.dcm");
        let image = decode_file(&file, 0).unwrap();
        assert_eq!(image.note, None);
        assert_eq!(image.frame.values, generated_values(1.0, 0.0, 0.0, 0));
    }

    fn put_overlay(obj: &mut InMemDicomObject, group: u16, size: (u16, u16), origin: [i16; 2], data: &[u8]) {
        put_us(obj, Tag(group, 0x0010), size.0);
        put_us(obj, Tag(group, 0x0011), size.1);
        put_str(obj, Tag(group, 0x0040), VR::CS, "G");
        obj.put(DataElement::new(Tag(group, 0x0050), VR::SS, PrimitiveValue::from(origin)));
        put_us(obj, Tag(group, 0x0100), 1);
        put_us(obj, Tag(group, 0x0102), 0);
        obj.put(DataElement::new(Tag(group, 0x3000), VR::OB, PrimitiveValue::U8(data.into())));
    }

    fn overlay_test_image(rows: u16, columns: u16, frames: usize) -> InMemDicomObject {
        let pixels: Vec<u8> = (0..usize::from(rows) * usize::from(columns) * frames)
            .map(|i| (i * 10 % 200) as u8)
            .collect();
        let mut obj = dataset(Some(rows), Some(columns), 8, u8_pixels(&pixels));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, &frames.to_string());
        obj
    }

    /// The image without overlays with `pixels` (row, column) painted in `color`.
    fn with_overlay_pixels(image: &DecodedImage, pixels: &[(u32, u32)], color: [u8; 3]) -> Vec<u8> {
        let mut rgb = image.to_rgb_with(false).rgb;
        for &(row, column) in pixels {
            let start = ((row * image.frame.width + column) * 3) as usize;
            rgb[start..start + 3].copy_from_slice(&color);
        }
        rgb
    }

    fn decoded(obj: &InMemDicomObject, frame: u32) -> DecodedImage {
        DecodedImage::from_dataset_frame(PixelSource::native(obj), frame).unwrap()
    }

    const YELLOW: [u8; 3] = [255, 255, 0];
    const CYAN: [u8; 3] = [0, 255, 255];

    #[test]
    fn overlay_is_drawn_at_its_origin() {
        let mut obj = overlay_test_image(4, 4, 1);
        put_overlay(&mut obj, 0x6000, (2, 2), [2, 3], &[0b1001]);
        let image = decoded(&obj, 0);
        assert_eq!(image.note, None);
        assert_eq!(
            image.overlays,
            vec![OverlayLayer {
                group: 0x6000,
                pixels: vec![6, 11]
            }]
        );
        assert_eq!(image.to_rgb().rgb, with_overlay_pixels(&image, &[(1, 2), (2, 3)], YELLOW));
    }

    #[test]
    fn overlay_is_clipped_to_the_image() {
        let mut obj = overlay_test_image(4, 4, 1);
        put_overlay(&mut obj, 0x6000, (3, 3), [0, -1], &[0xFF, 0x01]);
        let image = decoded(&obj, 0);
        assert_eq!(image.to_rgb().rgb, with_overlay_pixels(&image, &[(0, 0), (1, 0)], YELLOW));

        put_overlay(&mut obj, 0x6000, (3, 3), [4, 4], &[0xFF, 0x01]);
        let image = decoded(&obj, 0);
        assert_eq!(image.to_rgb().rgb, with_overlay_pixels(&image, &[(3, 3)], YELLOW));

        put_overlay(&mut obj, 0x6000, (3, 3), [9, -9], &[0xFF, 0x01]);
        assert_eq!(decoded(&obj, 0).overlays[0].pixels, Vec::<u32>::new());
    }

    #[test]
    fn overlay_data_as_words_is_packed_little_endian() {
        let mut obj = overlay_test_image(2, 8, 1);
        put_overlay(&mut obj, 0x6000, (2, 8), [1, 1], &[]);
        obj.put(DataElement::new(
            Tag(0x6000, 0x3000),
            VR::OW,
            PrimitiveValue::U16([0x8001][..].into()),
        ));
        assert_eq!(decoded(&obj, 0).overlays[0].pixels, vec![0, 15]);
    }

    #[test]
    fn two_overlay_groups_have_different_colors() {
        let mut obj = overlay_test_image(2, 2, 1);
        put_overlay(&mut obj, 0x6000, (2, 2), [1, 1], &[0b0011]);
        put_overlay(&mut obj, 0x6002, (2, 2), [1, 1], &[0b0110]);
        let image = decoded(&obj, 0);
        assert_eq!(image.overlays.len(), 2);
        let mut expected = with_overlay_pixels(&image, &[(0, 0)], YELLOW);
        for pixel in [1usize, 2] {
            expected[pixel * 3..pixel * 3 + 3].copy_from_slice(&CYAN);
        }
        assert_eq!(image.to_rgb().rgb, expected);
    }

    #[test]
    fn multi_frame_overlay_maps_to_image_frames() {
        let mut obj = overlay_test_image(2, 2, 3);
        put_overlay(&mut obj, 0x6000, (2, 2), [1, 1], &[0b0010_0001]);
        put_str(&mut obj, Tag(0x6000, 0x0015), VR::IS, "2");
        put_us(&mut obj, Tag(0x6000, 0x0051), 2);
        let first = decoded(&obj, 0);
        assert_eq!(first.overlays, vec![]);
        let source = PixelSource::native(&obj);
        assert_eq!(first.with_frame(source, 1).unwrap().overlays[0].pixels, vec![0]);
        assert_eq!(first.with_frame(source, 2).unwrap().overlays[0].pixels, vec![1]);
        assert_eq!(decoded(&obj, 2).overlays[0].pixels, vec![1]);
    }

    #[test]
    fn single_frame_overlay_without_frame_attributes_applies_to_all_frames() {
        let mut obj = overlay_test_image(2, 2, 3);
        put_overlay(&mut obj, 0x6000, (2, 2), [1, 1], &[0b1000]);
        for frame in 0..3 {
            assert_eq!(decoded(&obj, frame).overlays[0].pixels, vec![3], "frame {frame}");
        }
        put_us(&mut obj, Tag(0x6000, 0x0051), 3);
        assert_eq!(decoded(&obj, 0).overlays, vec![]);
        assert_eq!(decoded(&obj, 2).overlays[0].pixels, vec![3]);
    }

    #[test]
    fn hidden_overlays_leave_the_image_unchanged() {
        let plain = overlay_test_image(2, 2, 1);
        let mut obj = plain.clone();
        put_overlay(&mut obj, 0x6000, (2, 2), [1, 1], &[0b1111]);
        let with_overlay = decoded(&obj, 0);
        assert_ne!(with_overlay.to_rgb(), decoded(&plain, 0).to_rgb());
        assert_eq!(with_overlay.to_rgb_with(false), decoded(&plain, 0).to_rgb());
    }

    #[test]
    fn window_change_keeps_the_overlay_color() {
        let mut obj = overlay_test_image(2, 2, 1);
        put_overlay(&mut obj, 0x6000, (2, 2), [1, 1], &[0b0001]);
        let mut image = decoded(&obj, 0);
        let before = image.to_rgb().rgb;
        image.window = Window { center: 0.0, width: 1.0 };
        let after = image.to_rgb().rgb;
        assert_ne!(before[3..], after[3..]);
        assert_eq!((&before[..3], &after[..3]), (&YELLOW[..], &YELLOW[..]));
    }

    #[test]
    fn malformed_overlays_are_skipped_with_a_note() {
        let mut obj = overlay_test_image(2, 2, 1);
        put_overlay(&mut obj, 0x6000, (4, 4), [1, 1], &[0xFF]);
        put_overlay(&mut obj, 0x6002, (2, 2), [1, 1], &[0xFF]);
        obj.put(DataElement::new(Tag(0x6002, 0x0050), VR::SS, PrimitiveValue::from([1i16])));
        put_us(&mut obj, Tag(0x6004, 0x0011), 2);
        obj.put(DataElement::new(Tag(0x6004, 0x3000), VR::OB, PrimitiveValue::U8([0xFF][..].into())));
        put_overlay(&mut obj, 0x6006, (2, 2), [1, 1], &[0xFF]);
        put_str(&mut obj, Tag(0x6006, 0x0015), VR::IS, "3");
        let image = decoded(&obj, 0);
        assert_eq!(
            image.note.as_deref(),
            Some(
                "overlay 6000: OverlayData too short (1 bytes, 2 needed); overlay 6002: invalid OverlayOrigin; \
                 overlay 6004: missing OverlayRows; overlay 6006: OverlayData too short (1 bytes, 2 needed)"
            )
        );
        assert_eq!(image.overlays, vec![]);
        assert_eq!(image.to_rgb(), decoded(&overlay_test_image(2, 2, 1), 0).to_rgb());
    }

    #[test]
    fn embedded_overlay_in_unused_bits() {
        let mut obj = dataset(Some(1), Some(3), 16, u16_pixels(&[0x8100, 0x0100, 0x8FFF]));
        put_us(&mut obj, tags::BITS_STORED, 12);
        put_us(&mut obj, tags::HIGH_BIT, 11);
        put_us(&mut obj, Tag(0x6000, 0x0010), 1);
        put_us(&mut obj, Tag(0x6000, 0x0011), 3);
        put_us(&mut obj, Tag(0x6000, 0x0100), 16);
        put_us(&mut obj, Tag(0x6000, 0x0102), 15);
        let image = decoded(&obj, 0);
        assert_eq!((image.note.as_deref(), image.overlays[0].pixels.clone()), (None, vec![0, 2]));

        put_us(&mut obj, Tag(0x6000, 0x0102), 11);
        let image = decoded(&obj, 0);
        assert_eq!(image.note.as_deref(), Some("overlay 6000: embedded overlay bit 11 not supported"));
        assert_eq!(image.overlays, vec![]);

        put_us(&mut obj, Tag(0x6000, 0x0100), 1);
        assert_eq!(decoded(&obj, 0).note.as_deref(), Some("overlay 6000: missing OverlayData"));
    }

    #[test]
    fn embedded_overlay_in_compressed_pixel_data_is_not_supported() {
        let mut obj = dataset(Some(1), Some(2), 8, None);
        put_us(&mut obj, Tag(0x6000, 0x0010), 1);
        put_us(&mut obj, Tag(0x6000, 0x0011), 2);
        put_us(&mut obj, Tag(0x6000, 0x0100), 8);
        put_us(&mut obj, Tag(0x6000, 0x0102), 7);
        put_us(&mut obj, tags::BITS_STORED, 7);
        put_us(&mut obj, tags::HIGH_BIT, 6);
        let file = with_fragments(&obj, "1.2.840.10008.1.2.1.98", vec![], vec![vec![1, 2]]);
        let cache = FrameCache::default();
        let image = DecodedImage::from_dataset_frame(PixelSource::file(&file, Some(&cache)), 0).unwrap();
        assert_eq!(
            image.note.as_deref(),
            Some("overlay 6000: embedded overlay in compressed pixel data not supported")
        );
    }

    #[test]
    fn jpeg_extended_12_bit_is_not_supported() {
        let file = compressed_test_file("jpeg-extended-12bit.dcm");
        assert_eq!(decode_file(&file, 0), Err("Image not supported: 12-bit JPEG Extended".to_string()));
    }

    fn area(width: u16, height: u16) -> Rect {
        Rect::new(10, 5, width, height)
    }

    fn grid_shape(layout: &GridLayout) -> (usize, usize) {
        let rows = layout.cells.len().div_ceil(layout.columns.max(1));
        (layout.columns, rows)
    }

    #[test]
    fn grid_layout_maximizes_the_thumbnail_size() {
        let one = grid_layout(1, area(80, 40), 0.5, 128);
        assert_eq!(
            one.cells,
            [GridCell {
                image: Rect::new(10, 5, 79, 39),
                label: Rect::new(10, 44, 79, 1)
            }]
        );
        assert_eq!(one.per_page, 1);

        assert_eq!(grid_shape(&grid_layout(2, area(80, 20), 0.5, 128)), (2, 1), "wide panel");
        assert_eq!(grid_shape(&grid_layout(2, area(30, 60), 0.5, 128)), (1, 2), "tall panel");
        assert_eq!(grid_shape(&grid_layout(3, area(90, 30), 0.5, 128)), (3, 1));
        let seven = grid_layout(7, area(80, 40), 0.5, 128);
        assert_eq!(grid_shape(&seven), (3, 3));
        assert_eq!((seven.cells.len(), seven.per_page), (7, 7));
        assert_eq!(seven.pages(7), 1);
    }

    #[test]
    fn grid_layout_reserves_a_label_row_and_a_column_gap() {
        let layout = grid_layout(4, area(40, 20), 0.5, 128);
        for cell in &layout.cells {
            assert_eq!(cell.label.y, cell.image.bottom());
            assert_eq!(
                (cell.label.x, cell.label.width, cell.label.height),
                (cell.image.x, cell.image.width, 1)
            );
        }
        let (first, second) = (layout.cells[0], layout.cells[1]);
        assert_eq!(second.image.x, first.image.right() + 1);
    }

    #[test]
    fn grid_layout_pages_series_that_do_not_fit() {
        let layout = grid_layout(40, area(40, 20), 0.5, 128);
        assert_eq!(layout.cells.len(), 25, "5 x 5 cells of at least 8 x 4");
        assert_eq!(layout.per_page, 24, "the last cell is the +N more cell");
        assert_eq!(layout.pages(40), 2);
        assert!(layout.cells.iter().all(|cell| cell.image.width >= 7 && cell.image.height >= 3));

        let capped = grid_layout(300, area(400, 200), 0.5, 128);
        assert_eq!((capped.cells.len(), capped.per_page), (128, 127));
    }

    #[test]
    fn grid_layout_is_empty_for_tiny_panels_and_uses_the_fallback_ratio() {
        assert_eq!(grid_layout(3, area(7, 40), 0.5, 128), GridLayout::default());
        assert_eq!(grid_layout(3, area(40, 3), 0.5, 128), GridLayout::default());
        assert_eq!(grid_layout(0, area(40, 40), 0.5, 128), GridLayout::default());
        let tiny = grid_layout(3, area(8, 4), 0.5, 128);
        assert_eq!((tiny.cells.len(), tiny.per_page), (1, 1));
        assert_eq!(
            grid_layout(2, area(80, 20), f64::NAN, 128),
            grid_layout(2, area(80, 20), DEFAULT_CELL_WIDTH_OVER_HEIGHT, 128)
        );
    }

    #[test]
    fn thumbnail_is_downscaled_to_the_maximum_size_keeping_the_aspect() {
        let pixels: Vec<u16> = (0..512u32 * 256).map(|i| (i % 512) as u16).collect();
        let mut obj = with_native_pixels(&image_dataset(256, 512, 16, "MONOCHROME2", 1), &pixels);
        put_us(&mut obj, tags::BITS_STORED, 16);
        put_us(&mut obj, tags::HIGH_BIT, 15);
        let thumb = thumbnail(PixelSource::native(&obj), 0, 256, true).unwrap();
        assert_eq!((thumb.width, thumb.height), (256, 128));
        assert_eq!(thumb.rgb.len(), 256 * 128 * 3);

        let small = rgb_dataset(1, 2, 0, &[255, 0, 10, 1, 2, 3]);
        let thumb = thumbnail(PixelSource::native(&small), 0, 256, true).unwrap();
        assert_eq!((thumb.width, thumb.height, thumb.rgb), (2, 1, vec![255, 0, 10, 1, 2, 3]));
    }

    #[test]
    fn thumbnail_of_an_unsupported_image_is_an_error() {
        let obj = image_dataset(2, 2, 8, "MONOCHROME2", 1);
        let file = with_fragments(&obj, "1.2.840.10008.1.2.4.90", vec![], vec![vec![0; 4]]);
        let err = thumbnail(PixelSource::file(&file, None), 0, 256, true).unwrap_err();
        assert!(err.contains("not supported"), "{err}");
    }
}

#[cfg(test)]
mod frame_timing {
    use super::*;
    use std::time::{Duration, Instant};

    const BENCH_FILE_ENV: &str = "DCMTAGGER_BENCH_FILE";

    /// Prints per-frame decode, RGB conversion and upload times of a (large) multi-frame file, e.g.
    /// `DCMTAGGER_BENCH_FILE=/path/to/enhanced-ct cargo test --release frame_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a multi-frame file in DCMTAGGER_BENCH_FILE"]
    fn per_frame_timing() {
        let Some(path) = std::env::var_os(BENCH_FILE_ENV)
            .map(std::path::PathBuf::from)
            .filter(|p| p.exists())
        else {
            println!("{BENCH_FILE_ENV} not set or missing, skipping");
            return;
        };
        let start = Instant::now();
        let file = crate::file_open::open_file(&path).unwrap();
        println!("load {}: {:?}", path.display(), start.elapsed());

        let frames = number_of_frames(&file);
        let cache = FrameCache::default();
        let source = PixelSource::file(&file, Some(&cache));
        println!("transfer syntax {}", source.transfer_syntax);
        let first = DecodedImage::from_dataset_frame(source, 0).unwrap();
        println!("{frames} frames of {}x{}", first.frame.width, first.frame.height);

        let measured = frames.min(50);
        let per_frame = |d: Duration| d / measured;
        let mut rgb_frames = Vec::new();
        for pass in ["uncached", "cached"] {
            let (mut decode, mut rgb, mut upload) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
            let mut buffers = UploadBuffers::default();
            let mut out = Vec::new();
            rgb_frames.clear();
            for frame in 0..measured {
                let t = Instant::now();
                let decoded = first.with_frame(source, frame).unwrap();
                let t_rgb = Instant::now();
                let rgb_image = decoded.to_rgb();
                let t_upload = Instant::now();
                out.clear();
                KittyImage::new(rgb_image.width, rgb_image.height, &rgb_image)
                    .upload(&rgb_image, false, &mut buffers, &mut out)
                    .unwrap();
                let end = Instant::now();
                decode += t_rgb - t;
                rgb += t_upload - t_rgb;
                upload += end - t_upload;
                rgb_frames.push(rgb_image);
            }
            println!(
                "{pass} per frame: decode {:?}, rgb {:?}, direct upload (base64 + escapes to memory, {} bytes) {:?}, total {:?}",
                per_frame(decode),
                per_frame(rgb),
                out.len(),
                per_frame(upload),
                per_frame(decode + rgb + upload)
            );
        }

        let raw: usize = rgb_frames.iter().map(|image| image.rgb.len()).sum();
        println!("raw RGB per frame: {} bytes", raw / rgb_frames.len());
        for level in [1, 6] {
            let (mut bytes, mut elapsed) = (0, Duration::ZERO);
            for image in &rgb_frames {
                let t = Instant::now();
                let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(level));
                encoder.write_all(&image.rgb).unwrap();
                bytes += encoder.finish().unwrap().len();
                elapsed += t.elapsed();
            }
            println!(
                "zlib level {level} per frame: {} bytes ({:.1}x smaller), {:?}",
                bytes / rgb_frames.len(),
                raw as f64 / bytes as f64,
                per_frame(elapsed)
            );
        }
        let (mut buffers, mut out, mut upload, mut sent) = (UploadBuffers::default(), Vec::new(), Duration::ZERO, 0);
        for image in &rgb_frames {
            out.clear();
            let stats = KittyImage::new(image.width, image.height, image)
                .upload(image, true, &mut buffers, &mut out)
                .unwrap();
            upload += stats.prepare;
            sent += stats.sent_bytes;
        }
        println!(
            "zlib upload (level 1 + base64 + escapes) per frame: {} bytes, {:?}",
            sent / rgb_frames.len(),
            per_frame(upload)
        );

        for target in [1024.0, 512.0, 256.0] {
            let (mut bytes, mut sent, mut scale, mut compress) = (0, 0, Duration::ZERO, Duration::ZERO);
            let mut size = (0, 0);
            for image in &rgb_frames {
                let t = Instant::now();
                size = fit_size(image.width, image.height, target, target);
                let scaled = downscale_rgb(image, size.0, size.1);
                let t_upload = Instant::now();
                out.clear();
                let stats = KittyImage::new(image.width, image.height, &scaled)
                    .upload(&scaled, true, &mut buffers, &mut out)
                    .unwrap();
                scale += t_upload - t;
                compress += stats.prepare;
                bytes += stats.raw_bytes;
                sent += stats.sent_bytes;
            }
            println!(
                "downscale to {target} px ({}x{}) per frame: {} raw bytes in {:?}, zlib upload {} bytes in {:?}",
                size.0,
                size.1,
                bytes / rgb_frames.len(),
                per_frame(scale),
                sent / rgb_frames.len(),
                per_frame(compress)
            );
        }
    }
}
