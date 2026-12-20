use std::io::{self, Write};
use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use crossterm::{cursor::MoveTo, execute};
use dicom_core::{PrimitiveValue, Tag, value::Value};
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use ratatui::layout::Rect;

const IMAGE_ID: u32 = 100;
const PLACEMENT_ID: u32 = 100;
const UPLOAD_CHUNK_SIZE: usize = 4096;

#[derive(Debug, Default)]
pub struct KittyImage {
    data: String,
    width: u32,
    height: u32,
}

impl KittyImage {
    pub fn new(width: u32, height: u32, buffer: &[u8]) -> Self {
        assert!(buffer.len() == (width * height * 3) as usize);
        Self {
            data: STANDARD.encode(buffer),
            width,
            height,
        }
    }

    /// Transmits the image in chunks; the Kitty graphics protocol limits each escape code's payload to 4096 bytes
    /// and allows only the `m` and `q` keys after the first chunk.
    pub fn upload(&self, out: &mut impl Write) -> io::Result<()> {
        let mut chunks = self.data.as_bytes().chunks(UPLOAD_CHUNK_SIZE).peekable();
        let mut first = true;
        loop {
            let chunk = chunks.next().unwrap_or_default();
            let more = u8::from(chunks.peek().is_some());
            if first {
                write!(out, "\x1b_Ga=t,f=24,s={},v={},i={},q=2,m={more};", self.width, self.height, IMAGE_ID)?;
                first = false;
            } else {
                write!(out, "\x1b_Gq=2,m={more};")?;
            }
            out.write_all(chunk)?;
            out.write_all(b"\x1b\\")?;
            if more == 0 {
                break;
            }
        }

        out.flush()
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Re-sending a placement with the same image and placement id replaces the previous one, so zoom and pan
    /// only need a new source rectangle and no re-upload.
    pub fn place(&self, out: &mut impl Write, area: Rect, cell_ratio: f64, view: ImageView) -> io::Result<()> {
        let Some(p) = compute_placement(self.width, self.height, area.width, area.height, cell_ratio, view) else {
            return Ok(());
        };

        execute!(out, MoveTo(area.x + p.col, area.y + p.row))?;
        write!(
            out,
            "\x1b_Ga=p,i={IMAGE_ID},p={PLACEMENT_ID},x={},y={},w={},h={},c={},r={},C=1,q=2\x1b\\",
            p.x, p.y, p.w, p.h, p.c, p.r,
        )?;

        out.flush()
    }

    pub fn hide(&self, out: &mut impl Write) -> io::Result<()> {
        write!(out, "\x1b_Ga=d,d=i,i={},p={}\x1b\\", IMAGE_ID, PLACEMENT_ID,)?;
        out.flush()
    }

    pub fn delete(&self, out: &mut impl Write) -> io::Result<()> {
        write!(out, "\x1b_Ga=d,d=I,i={}\x1b\\", IMAGE_ID)?;

        out.flush()
    }
}

/// Terminal cells are taller than wide; used when the terminal does not report its pixel size.
pub const DEFAULT_CELL_WIDTH_OVER_HEIGHT: f64 = 0.5;
pub const MAX_ZOOM: f64 = 32.0;

/// Width over height of one terminal cell, from the reported window pixel size if available.
pub fn cell_ratio(size: Option<crossterm::terminal::WindowSize>) -> f64 {
    size.filter(|s| s.width > 0 && s.height > 0 && s.columns > 0 && s.rows > 0)
        .map(|s| (f64::from(s.width) / f64::from(s.columns)) / (f64::from(s.height) / f64::from(s.rows)))
        .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
        .unwrap_or(DEFAULT_CELL_WIDTH_OVER_HEIGHT)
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

/// Modality values (after Rescale Slope/Intercept) of one monochrome frame; for palette color images the stored
/// pixel values and for RGB images the interleaved samples scaled to 8 bit.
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
        let last = self.entries.len() as i64 - 1;
        let index = (value as i64 - i64::from(self.first_mapped)).clamp(0, last);
        self.entries[index as usize]
    }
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
    /// Dataset features that are ignored, e.g. a VOI LUT Sequence; the image is shown anyway.
    pub note: Option<String>,
}

impl DecodedImage {
    pub fn from_dataset_frame(dataset: &InMemDicomObject, frame_index: u32) -> Result<Self, String> {
        let color = color_model(dataset)?;
        let frame = decode_frame_for(dataset, frame_index, &color)?;
        if color.is_color() {
            return Ok(Self {
                frame,
                window: COLOR_WINDOW,
                default_window: COLOR_WINDOW,
                invert: false,
                color,
                voi_function: VoiFunction::Linear,
                note: None,
            });
        }

        let mut notes = Vec::new();
        if has_items(dataset, tags::MODALITY_LUT_SEQUENCE) {
            notes.push("Modality LUT sequence not supported, using rescale slope/intercept".to_string());
        }
        if has_items(dataset, tags::VOILUT_SEQUENCE) {
            notes.push("VOI LUT sequence not supported, using W/L".to_string());
        }
        let (voi, _) = voi_source(dataset, frame_index);
        let (window, voi_function) = match voi_from(voi, &mut notes) {
            Some(voi) => voi,
            None => (
                min_max_fallback_window(frame_index, &frame, || decode_frame(dataset, 0)),
                VoiFunction::Linear,
            ),
        };
        Ok(Self {
            frame,
            window,
            default_window: window,
            invert: is_monochrome1(dataset),
            color,
            voi_function,
            note: (!notes.is_empty()).then(|| notes.join("; ")),
        })
    }

    /// Decodes another frame of the same dataset and keeps the current and default window, unless the window comes
    /// from the per-frame functional groups: then the frame's window becomes the default and, if the window was not
    /// adjusted, also the current one.
    pub fn with_frame(&self, dataset: &InMemDicomObject, frame_index: u32) -> Result<Self, String> {
        let mut next = Self {
            frame: decode_frame_for(dataset, frame_index, &self.color)?,
            window: self.window,
            default_window: self.default_window,
            invert: self.invert,
            color: self.color.clone(),
            voi_function: self.voi_function,
            note: self.note.clone(),
        };
        if !self.color.is_color()
            && let (voi, true) = voi_source(dataset, frame_index)
            && let Some((window, voi_function)) = voi_from(voi, &mut Vec::new())
        {
            if self.window == self.default_window {
                next.window = window;
                next.voi_function = voi_function;
            }
            next.default_window = window;
        }
        Ok(next)
    }

    pub fn to_rgb(&self) -> RgbImage {
        let rgb = match &self.color {
            ColorModel::Monochrome => apply_window(&self.frame, self.window, self.voi_function, self.invert)
                .into_iter()
                .flat_map(|g| [g, g, g])
                .collect(),
            ColorModel::Palette(lut) => self
                .frame
                .values
                .iter()
                .flat_map(|&v| [lut.red.lookup(v), lut.green.lookup(v), lut.blue.lookup(v)])
                .collect(),
            ColorModel::Rgb | ColorModel::YbrFull => self.frame.values.iter().map(|&v| v.clamp(0.0, 255.0) as u8).collect(),
        };
        RgbImage {
            width: self.frame.width,
            height: self.frame.height,
            rgb,
        }
    }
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
/// Returns the item holding them and whether it is per-frame.
fn attribute_source(dataset: &InMemDicomObject, top_level: [Tag; 2], macro_tag: Tag, frame_index: u32) -> (&InMemDicomObject, bool) {
    if top_level.iter().any(|&tag| dataset.element(tag).is_ok()) {
        return (dataset, false);
    }
    if let Some(item) = first_item(dataset, tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE).and_then(|group| first_item(group, macro_tag)) {
        return (item, false);
    }
    dataset
        .element(tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE)
        .ok()
        .and_then(|e| e.items())
        .and_then(|groups| groups.get(frame_index as usize))
        .and_then(|group| first_item(group, macro_tag))
        .map_or((dataset, false), |item| (item, true))
}

fn voi_source(dataset: &InMemDicomObject, frame_index: u32) -> (&InMemDicomObject, bool) {
    attribute_source(
        dataset,
        [tags::WINDOW_CENTER, tags::WINDOW_WIDTH],
        tags::FRAME_VOILUT_SEQUENCE,
        frame_index,
    )
}

fn rescale_source(dataset: &InMemDicomObject, frame_index: u32) -> &InMemDicomObject {
    let top_level = [tags::RESCALE_SLOPE, tags::RESCALE_INTERCEPT];
    attribute_source(dataset, top_level, tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE, frame_index).0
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

pub fn color_model(dataset: &InMemDicomObject) -> Result<ColorModel, String> {
    let samples_per_pixel = optional_uint(dataset, tags::SAMPLES_PER_PIXEL).unwrap_or(1);
    let photometric = optional_str(dataset, tags::PHOTOMETRIC_INTERPRETATION);
    match (samples_per_pixel, photometric.as_deref()) {
        (1, Some("PALETTE COLOR")) => Ok(ColorModel::Palette(Arc::new(palette_from_dataset(dataset)?))),
        (1, _) => Ok(ColorModel::Monochrome),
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

    let len = if descriptor[0] == 0 { 65536 } else { usize::from(descriptor[0]) };
    let first_mapped = if signed {
        i32::from(descriptor[1] as i16)
    } else {
        i32::from(descriptor[1])
    };
    let entries: Vec<u8> = match descriptor[2] {
        16 => u16_words(data).iter().take(len).map(|&w| (w >> 8) as u8).collect(),
        8 => {
            let bytes: Vec<u8> = match data {
                PrimitiveValue::U8(b) => b.to_vec(),
                other => u16_words(other).iter().flat_map(|w| w.to_le_bytes()).collect(),
            };
            // Some writers store one 8-bit entry per 16-bit word instead of packing two per word.
            if bytes.len() >= 2 * len {
                bytes.iter().step_by(2).take(len).copied().collect()
            } else {
                bytes.into_iter().take(len).collect()
            }
        }
        bits => return Err(format!("Image not supported: palette color LUT with {bits} bits per entry")),
    };
    if entries.len() < len {
        return Err(format!("Image not supported: {name} palette color LUT data too short"));
    }
    Ok(Lut { first_mapped, entries })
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

fn decode_frame_for(dataset: &InMemDicomObject, frame_index: u32, color: &ColorModel) -> Result<RawFrame, String> {
    if !color.is_color() {
        return decode_frame(dataset, frame_index);
    }
    let stored = decode_stored_frame(dataset, frame_index)?;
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

/// Decodes one frame of uncompressed monochrome pixel data into modality values.
pub fn decode_frame(dataset: &InMemDicomObject, frame_index: u32) -> Result<RawFrame, String> {
    let stored = decode_stored_frame(dataset, frame_index)?;
    if stored.samples_per_pixel != 1 {
        return Err(format!("Image not supported: {} samples per pixel", stored.samples_per_pixel));
    }
    let rescale = rescale_source(dataset, frame_index);
    let slope = optional_float(rescale, tags::RESCALE_SLOPE).unwrap_or(1.0);
    let intercept = optional_float(rescale, tags::RESCALE_INTERCEPT).unwrap_or(0.0);
    let values = stored
        .values
        .into_iter()
        .map(|v| (f64::from(v) * slope + intercept) as f32)
        .collect();
    Ok(RawFrame {
        width: stored.width,
        height: stored.height,
        values,
    })
}

fn decode_stored_frame(dataset: &InMemDicomObject, frame_index: u32) -> Result<StoredFrame, String> {
    let uint_attr = |tag: Tag, name: &str| -> Result<u32, String> {
        optional_uint(dataset, tag).ok_or_else(|| format!("Image not supported: missing {name}"))
    };

    let pixel_data = dataset.element(tags::PIXEL_DATA).map_err(|_| "No pixel data".to_string())?;
    let pixels = match pixel_data.value() {
        Value::Primitive(p) => p,
        Value::PixelSequence(_) => return Err("Image not supported: compressed transfer syntax".to_string()),
        Value::Sequence(_) => return Err("Image not supported: invalid pixel data".to_string()),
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
        (16 | 8, _) => return Err("Image not supported: unexpected pixel data type".to_string()),
        _ => return Err(format!("Image not supported: {bits_allocated} bits allocated")),
    };

    let bits_stored = optional_uint(dataset, tags::BITS_STORED).unwrap_or(bits_allocated);
    let high_bit = optional_uint(dataset, tags::HIGH_BIT).unwrap_or(bits_stored.saturating_sub(1));
    if bits_stored == 0 || bits_stored > bits_allocated || high_bit + 1 < bits_stored || high_bit >= bits_allocated {
        return Err(format!("Image not supported: BitsStored {bits_stored} with HighBit {high_bit}"));
    }

    let frames = number_of_frames(dataset);
    if frame_index >= frames {
        return Err(format!("Image not supported: frame {} of {frames} requested", frame_index + 1));
    }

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

    let signed = is_signed(dataset);
    let values = raw.into_iter().map(|r| stored_value(r, bits_stored, high_bit, signed)).collect();
    Ok(StoredFrame {
        width,
        height,
        samples_per_pixel,
        bits_stored,
        signed,
        values,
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
        DecodedImage::from_dataset_frame(obj, 0).map(|image| image.to_rgb())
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
    fn compressed_pixel_data() {
        let fragments = PixelFragmentSequence::new(vec![], vec![vec![1u8, 2, 3, 4]]);
        let obj = dataset(Some(1), Some(2), 16, Some(Value::PixelSequence(fragments)));
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: compressed transfer syntax".to_string())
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
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![4080.0, 256.0]);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![0xFF, 0xFF, 0xFF, 0, 0, 0]);
    }

    #[test]
    fn image_8_bit() {
        let obj = dataset(Some(2), Some(1), 8, u8_pixels(&[7, 200]));
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![7.0, 200.0]);
        let image = rgb_image_from_dataset(&obj).unwrap();
        assert_eq!((image.width, image.height), (1, 2));
        assert_eq!(image.rgb, vec![0, 0, 0, 255, 255, 255]);
    }

    #[test]
    fn image_8_bit_stored_as_words() {
        let obj = dataset(Some(1), Some(2), 8, u16_pixels(&[0xC807]));
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![7.0, 200.0]);
    }

    #[test]
    fn multi_frame_uses_first_frame() {
        let obj = dataset(Some(1), Some(1), 8, u8_pixels(&[1, 2, 3]));
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![1.0]);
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
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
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
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!(image.color, ColorModel::YbrFull);
        assert_close(&image.to_rgb().rgb, &[255, 0, 0, 255, 0, 0, 50, 50, 50, 150, 150, 150]);
    }

    #[test]
    fn ybr_full_422_multi_frame_and_truncated() {
        let mut obj = ybr_dataset("YBR_FULL_422", 2, 0, &[1, 2, 128, 128, 3, 4, 128, 128]);
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!(image.with_frame(&obj, 1).unwrap().to_rgb().rgb, vec![3, 3, 3, 4, 4, 4]);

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
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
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
        let mut image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        image.window = Window { center: 0.0, width: 1.0 };
        assert_eq!(image.to_rgb().rgb, vec![200, 100, 50]);
    }

    #[test]
    fn rgb_multi_frame_and_truncated() {
        let mut obj = rgb_dataset(1, 1, 0, &[1, 2, 3, 4, 5, 6]);
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!(image.with_frame(&obj, 1).unwrap().to_rgb().rgb, vec![4, 5, 6]);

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
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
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
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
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
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        let next = image.with_frame(&obj, 1).unwrap();
        assert_eq!(next.color, image.color);
        assert_eq!(next.to_rgb().rgb, vec![2, 2, 2]);
    }
    #[test]
    fn bits_stored_masks_garbage_upper_bits() {
        let mut obj = dataset(Some(1), Some(2), 16, u16_pixels(&[0xF123, 0x0FFF]));
        put_us(&mut obj, tags::BITS_STORED, 12);
        put_us(&mut obj, tags::HIGH_BIT, 11);
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![0x123 as f32, 0xFFF as f32]);
    }

    #[test]
    fn bits_stored_below_high_bit_is_shifted() {
        let mut obj = dataset(Some(1), Some(1), 16, u16_pixels(&[0x8ABC]));
        put_us(&mut obj, tags::BITS_STORED, 12);
        put_us(&mut obj, tags::HIGH_BIT, 15);
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![0x8AB as f32]);
    }

    #[test]
    fn signed_pixels_are_sign_extended() {
        let mut obj = dataset(Some(1), Some(3), 16, u16_pixels(&[0xF800, 0x07FF, 0x1FFF]));
        put_us(&mut obj, tags::BITS_STORED, 12);
        put_us(&mut obj, tags::HIGH_BIT, 11);
        put_us(&mut obj, tags::PIXEL_REPRESENTATION, 1);
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![-2048.0, 2047.0, -1.0]);

        let mut obj = dataset(Some(1), Some(1), 16, u16_pixels(&[0xFC18]));
        put_us(&mut obj, tags::PIXEL_REPRESENTATION, 1);
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![-1000.0]);
    }

    #[test]
    fn modality_lut_slope_and_intercept() {
        let mut obj = dataset(Some(1), Some(2), 16, u16_pixels(&[0, 1000]));
        put_str(&mut obj, tags::RESCALE_SLOPE, VR::DS, "2");
        put_str(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "-1024 ");
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![-1024.0, 976.0]);
    }

    #[test]
    fn invalid_bits_stored() {
        let mut obj = dataset(Some(1), Some(1), 8, u8_pixels(&[0]));
        put_us(&mut obj, tags::BITS_STORED, 12);
        assert_eq!(
            decode_frame(&obj, 0),
            Err("Image not supported: BitsStored 12 with HighBit 11".to_string())
        );
    }

    #[test]
    fn frame_offsets() {
        let mut obj = dataset(Some(1), Some(2), 16, u16_pixels(&[1, 2, 3, 4, 5, 6]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "3");
        assert_eq!(number_of_frames(&obj), 3);
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![1.0, 2.0]);
        assert_eq!(decode_frame(&obj, 1).unwrap().values, vec![3.0, 4.0]);
        assert_eq!(decode_frame(&obj, 2).unwrap().values, vec![5.0, 6.0]);
        assert_eq!(decode_frame(&obj, 3), Err("Image not supported: frame 4 of 3 requested".to_string()));

        let mut obj = dataset(Some(1), Some(2), 8, u16_pixels(&[0x0201, 0x0403, 0x0605]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "3");
        assert_eq!(decode_frame(&obj, 2).unwrap().values, vec![5.0, 6.0]);
    }

    #[test]
    fn truncated_later_frame() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[1, 2, 3]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        assert_eq!(
            decode_frame(&obj, 1),
            Err("Image not supported: 3 pixels found, 4 needed for frame 2".to_string())
        );
    }

    #[test]
    fn min_max_window_of_later_frame_comes_from_frame_0() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20, 100, 200]));
        put_str(&mut obj, tags::NUMBER_OF_FRAMES, VR::IS, "2");
        let first = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        let second = DecodedImage::from_dataset_frame(&obj, 1).unwrap();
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
        let mut image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        image.window = Window { center: 50.0, width: 9.0 };
        let next = image.with_frame(&obj, 1).unwrap();
        assert_eq!(next.frame.values, vec![100.0, 200.0]);
        assert_eq!(
            (next.window, next.default_window, next.invert),
            (image.window, image.default_window, image.invert)
        );
        assert!(image.with_frame(&obj, 2).is_err());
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
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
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
        assert_eq!(DecodedImage::from_dataset_frame(&obj, 0).unwrap().voi_function, VoiFunction::Linear);

        put_str(&mut obj, tags::VOILUT_FUNCTION, VR::CS, "LINEAR_EXACT");
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!(
            (image.voi_function, image.window.width, image.note.clone()),
            (VoiFunction::LinearExact, 0.5, None)
        );
        assert_eq!(image.to_rgb().rgb, vec![0, 0, 0, 128, 128, 128, 255, 255, 255]);
        let next = image.with_frame(&obj, 0).unwrap();
        assert_eq!(next.voi_function, VoiFunction::LinearExact);

        put_str(&mut obj, tags::VOILUT_FUNCTION, VR::CS, "SIGMOID ");
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!((image.voi_function, image.note), (VoiFunction::Sigmoid, None));

        put_str(&mut obj, tags::VOILUT_FUNCTION, VR::CS, "CUSTOM");
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!(image.voi_function, VoiFunction::Linear);
        assert_eq!(image.note.as_deref(), Some("VOI LUT function CUSTOM not supported, using LINEAR"));
    }

    #[test]
    fn voi_lut_function_without_window_uses_linear_min_max() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20]));
        put_str(&mut obj, tags::VOILUT_FUNCTION, VR::CS, "SIGMOID");
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!(image.voi_function, VoiFunction::Linear);
        assert_eq!(image.to_rgb().rgb, vec![0, 0, 0, 255, 255, 255]);
    }

    fn put_sequence(obj: &mut InMemDicomObject, tag: Tag) {
        let item = InMemDicomObject::from_element_iter([DataElement::new(
            tags::LUT_DESCRIPTOR,
            VR::US,
            PrimitiveValue::U16([2, 0, 8][..].into()),
        )]);
        obj.put(DataElement::new(tag, VR::SQ, DataSetSequence::from(vec![item])));
    }

    #[test]
    fn lut_sequences_add_a_note() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20]));
        assert_eq!(DecodedImage::from_dataset_frame(&obj, 0).unwrap().note, None);

        put_sequence(&mut obj, tags::VOILUT_SEQUENCE);
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!(image.note.as_deref(), Some("VOI LUT sequence not supported, using W/L"));
        assert_eq!(image.to_rgb().rgb, vec![0, 0, 0, 255, 255, 255]);
        assert_eq!(image.with_frame(&obj, 0).unwrap().note, image.note);

        put_sequence(&mut obj, tags::MODALITY_LUT_SEQUENCE);
        assert_eq!(
            DecodedImage::from_dataset_frame(&obj, 0).unwrap().note.as_deref(),
            Some("Modality LUT sequence not supported, using rescale slope/intercept; VOI LUT sequence not supported, using W/L")
        );

        obj.put(DataElement::new(
            tags::VOILUT_SEQUENCE,
            VR::SQ,
            DataSetSequence::<InMemDicomObject>::empty(),
        ));
        obj.remove_element(tags::MODALITY_LUT_SEQUENCE);
        assert_eq!(DecodedImage::from_dataset_frame(&obj, 0).unwrap().note, None);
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

        let image = DecodedImage::from_dataset_frame(&obj, 1).unwrap();
        assert_eq!(image.frame.values, vec![190.0, 390.0]);
        assert_eq!(image.window, Window { center: 40.0, width: 30.0 });
        assert_eq!((image.voi_function, image.note.clone()), (VoiFunction::Sigmoid, None));
        assert_eq!(image.with_frame(&obj, 0).unwrap().window, image.window);
    }

    #[test]
    fn window_from_per_frame_functional_groups() {
        let mut obj = two_frames();
        put_groups(
            &mut obj,
            tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
            vec![voi_group("15", "10", None), voi_group("150", "100", Some("LINEAR_EXACT"))],
        );
        let first = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!(
            (first.window, first.voi_function),
            (Window { center: 15.0, width: 10.0 }, VoiFunction::Linear)
        );
        let second = DecodedImage::from_dataset_frame(&obj, 1).unwrap();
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

        let next = first.with_frame(&obj, 1).unwrap();
        assert_eq!(
            (next.window, next.default_window, next.voi_function),
            (second.window, second.window, second.voi_function)
        );

        let mut adjusted = first.clone();
        adjusted.window = Window { center: 50.0, width: 9.0 };
        let next = adjusted.with_frame(&obj, 1).unwrap();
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
        assert_eq!(decode_frame(&obj, 0).unwrap().values, vec![10.0, 20.0]);
        assert_eq!(decode_frame(&obj, 1).unwrap().values, vec![51.0, 101.0]);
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
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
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
        let image = DecodedImage::from_dataset_frame(&obj, 1).unwrap();
        assert_eq!(image.window, window_from_min_max(&frame(&[10.0, 20.0])));
        let first = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!(first.with_frame(&obj, 1).unwrap().default_window, first.default_window);
    }

    #[test]
    fn monochrome1_is_inverted() {
        let mut obj = dataset(Some(1), Some(3), 8, u8_pixels(&[0, 100, 200]));
        put_str(&mut obj, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME1 ");
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert!(image.invert);
        assert_eq!(image.to_rgb().rgb, vec![255, 255, 255, 127, 127, 127, 0, 0, 0]);
    }

    fn upload_chunks(image: &KittyImage) -> Vec<(String, String)> {
        let mut out = Vec::new();
        image.upload(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        out.strip_suffix("\x1b\\")
            .unwrap()
            .split("\x1b\\")
            .map(|code| {
                let (control, payload) = code.strip_prefix("\x1b_G").unwrap().split_once(';').unwrap();
                (control.to_string(), payload.to_string())
            })
            .collect()
    }

    #[test]
    fn upload_is_chunked() {
        let buffer: Vec<u8> = (0..60u32 * 40 * 3).map(|i| (i % 251) as u8).collect();
        let image = KittyImage::new(60, 40, &buffer);
        let chunks = upload_chunks(&image);

        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].0, format!("a=t,f=24,s=60,v=40,i={IMAGE_ID},q=2,m=1"));
        assert_eq!(chunks[1].0, "q=2,m=1");
        assert_eq!(chunks[2].0, "q=2,m=0");
        assert!(chunks.iter().all(|(_, payload)| payload.len() <= UPLOAD_CHUNK_SIZE));
        let payload: String = chunks.iter().map(|(_, payload)| payload.as_str()).collect();
        assert_eq!(STANDARD.decode(payload).unwrap(), buffer);
    }

    #[test]
    fn small_upload_is_a_single_chunk() {
        let image = KittyImage::new(1, 1, &[1, 2, 3]);
        let chunks = upload_chunks(&image);
        assert_eq!(
            chunks,
            vec![(format!("a=t,f=24,s=1,v=1,i={IMAGE_ID},q=2,m=0"), STANDARD.encode([1, 2, 3]))]
        );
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
        let image = KittyImage::new(2, 2, &[0; 12]);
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
        let file = dicom_object::open_file(&path).unwrap();
        println!("load {}: {:?}", path.display(), start.elapsed());

        let frames = number_of_frames(&file);
        let first = DecodedImage::from_dataset_frame(&file, 0).unwrap();
        println!("{frames} frames of {}x{}", first.frame.width, first.frame.height);

        let measured = frames.min(50);
        let (mut decode, mut rgb, mut encode, mut upload) = (Duration::ZERO, Duration::ZERO, Duration::ZERO, Duration::ZERO);
        let mut out = Vec::new();
        for frame in 0..measured {
            let t = Instant::now();
            let decoded = first.with_frame(&file, frame).unwrap();
            let t_rgb = Instant::now();
            let rgb_image = decoded.to_rgb();
            let t_encode = Instant::now();
            let image = KittyImage::new(rgb_image.width, rgb_image.height, &rgb_image.rgb);
            let t_upload = Instant::now();
            out.clear();
            image.upload(&mut out).unwrap();
            let end = Instant::now();
            decode += t_rgb - t;
            rgb += t_encode - t_rgb;
            encode += t_upload - t_encode;
            upload += end - t_upload;
        }
        let per_frame = |d: Duration| d / measured;
        println!(
            "per frame: decode {:?}, rgb {:?}, base64 {:?}, upload (to memory, {} bytes) {:?}, total {:?}",
            per_frame(decode),
            per_frame(rgb),
            per_frame(encode),
            out.len(),
            per_frame(upload),
            per_frame(decode + rgb + encode + upload)
        );
    }
}
