use std::io::{self, Write};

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
    pub fn new_dummy(width: u32, height: u32) -> Self {
        let buffer = vec![128u8; (width * height * 3) as usize];

        Self {
            data: STANDARD.encode(&buffer),
            width,
            height,
        }
    }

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

/// Modality values (after Rescale Slope/Intercept) of one frame.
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

/// A decoded frame together with the presentation state needed to re-window it without decoding again.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedImage {
    pub frame: RawFrame,
    pub window: Window,
    /// Window from the dataset or, if missing, from the frame's min/max.
    pub default_window: Window,
    pub invert: bool,
}

impl DecodedImage {
    /// The min/max fallback window always comes from frame 0 so it stays the same for every frame of a file.
    pub fn from_dataset_frame(dataset: &InMemDicomObject, frame_index: u32) -> Result<Self, String> {
        let frame = decode_frame(dataset, frame_index)?;
        let window = match window_from_dataset(dataset) {
            Some(window) => window,
            None if frame_index == 0 => window_from_min_max(&frame),
            None => window_from_min_max(&decode_frame(dataset, 0)?),
        };
        Ok(Self {
            frame,
            window,
            default_window: window,
            invert: is_monochrome1(dataset),
        })
    }

    /// Decodes another frame of the same dataset and keeps the current and default window.
    pub fn with_frame(&self, dataset: &InMemDicomObject, frame_index: u32) -> Result<Self, String> {
        Ok(Self {
            frame: decode_frame(dataset, frame_index)?,
            window: self.window,
            default_window: self.default_window,
            invert: self.invert,
        })
    }

    pub fn to_rgb(&self) -> RgbImage {
        let rgb = apply_window(&self.frame, self.window, self.invert)
            .into_iter()
            .flat_map(|g| [g, g, g])
            .collect();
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

/// First value of a possibly multi-valued DS element such as Window Center.
fn first_float(dataset: &InMemDicomObject, tag: Tag) -> Option<f64> {
    let text = dataset.element(tag).ok()?.to_str().ok()?;
    text.split('\\').next()?.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

pub fn number_of_frames(dataset: &InMemDicomObject) -> u32 {
    optional_uint(dataset, tags::NUMBER_OF_FRAMES).filter(|&n| n >= 1).unwrap_or(1)
}

fn is_monochrome1(dataset: &InMemDicomObject) -> bool {
    dataset
        .element(tags::PHOTOMETRIC_INTERPRETATION)
        .ok()
        .and_then(|e| e.to_str().ok().map(|s| s.trim() == "MONOCHROME1"))
        .unwrap_or(false)
}

/// Decodes one frame of uncompressed monochrome pixel data into modality values.
pub fn decode_frame(dataset: &InMemDicomObject, frame_index: u32) -> Result<RawFrame, String> {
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
    if samples_per_pixel != 1 {
        return Err(format!("Image not supported: {samples_per_pixel} samples per pixel"));
    }
    if width == 0 || height == 0 {
        return Err("Image not supported: empty image".to_string());
    }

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

    let frame_len = width as usize * height as usize;
    let start = frame_index as usize * frame_len;
    let end = start + frame_len;
    if available < end {
        return Err(if frame_index == 0 {
            format!("Image not supported: {available} pixels found, {width}x{height} expected")
        } else {
            format!(
                "Image not supported: {available} pixels found, {end} needed for frame {}",
                frame_index + 1
            )
        });
    }

    let raw: Vec<u16> = match pixels {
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

    let signed = optional_uint(dataset, tags::PIXEL_REPRESENTATION) == Some(1);
    let slope = optional_float(dataset, tags::RESCALE_SLOPE).unwrap_or(1.0);
    let intercept = optional_float(dataset, tags::RESCALE_INTERCEPT).unwrap_or(0.0);
    let values = raw
        .into_iter()
        .map(|r| (f64::from(stored_value(r, bits_stored, high_bit, signed)) * slope + intercept) as f32)
        .collect();

    Ok(RawFrame { width, height, values })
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

/// VOI LUT Sequence, Modality LUT Sequence and VOI LUT Functions other than LINEAR are not supported;
/// those images fall back to Rescale Slope/Intercept and the linear window.
pub fn window_from_dataset(dataset: &InMemDicomObject) -> Option<Window> {
    let center = first_float(dataset, tags::WINDOW_CENTER)?;
    let width = first_float(dataset, tags::WINDOW_WIDTH)?;
    (width >= 1.0).then_some(Window { center, width })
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

/// Linear VOI function from PS3.3 C.11.2.1.2.1 mapped to 8-bit gray.
pub fn apply_window(frame: &RawFrame, window: Window, invert: bool) -> Vec<u8> {
    let width = window.width.max(1.0);
    let center = window.center - 0.5;
    let lower = center - (width - 1.0) / 2.0;
    let upper = center + (width - 1.0) / 2.0;
    frame
        .values
        .iter()
        .map(|&v| {
            let x = f64::from(v);
            let y = if x <= lower {
                0.0
            } else if x > upper {
                255.0
            } else {
                ((x - center) / (width - 1.0) + 0.5) * 255.0
            };
            let gray = y.round().clamp(0.0, 255.0) as u8;
            if invert { 255 - gray } else { gray }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{DataElement, VR, value::PixelFragmentSequence};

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
        let mut obj = dataset(Some(1), Some(1), 8, u8_pixels(&[0, 0, 0]));
        obj.put(DataElement::new(tags::SAMPLES_PER_PIXEL, VR::US, PrimitiveValue::from(3u16)));
        assert_eq!(
            rgb_image_from_dataset(&obj),
            Err("Image not supported: 3 samples per pixel".to_string())
        );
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
            window_from_dataset(&obj),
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
            window_from_dataset(&obj),
            Some(Window {
                center: -600.0,
                width: 350.0
            })
        );
    }

    #[test]
    fn missing_window_falls_back_to_min_max() {
        let obj = dataset(Some(1), Some(3), 16, u16_pixels(&[100, 300, 200]));
        assert_eq!(window_from_dataset(&obj), None);
        let image = DecodedImage::from_dataset_frame(&obj, 0).unwrap();
        assert_eq!(
            image.window,
            Window {
                center: 200.5,
                width: 201.0
            }
        );
        assert_eq!(apply_window(&image.frame, image.window, false), vec![0, 255, 128]);
    }

    #[test]
    fn window_width_below_one_falls_back_to_min_max() {
        let mut obj = dataset(Some(1), Some(2), 8, u8_pixels(&[10, 20]));
        put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "15");
        put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "0");
        assert_eq!(window_from_dataset(&obj), None);
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![0, 0, 0, 255, 255, 255]);
    }

    #[test]
    fn min_max_window_of_constant_frame() {
        let window = window_from_min_max(&frame(&[7.0, 7.0]));
        assert_eq!(window, Window { center: 7.5, width: 1.0 });
        assert_eq!(apply_window(&frame(&[6.0, 7.0, 8.0]), window, false), vec![0, 0, 255]);
    }

    #[test]
    fn apply_window_edges_and_middle() {
        let window = Window {
            center: 40.0,
            width: 400.0,
        };
        let values = frame(&[-1000.0, -160.5, -159.5, 39.5, 239.0, 239.5, 3000.0]);
        assert_eq!(apply_window(&values, window, false), vec![0, 0, 0, 128, 255, 255, 255]);
    }

    #[test]
    fn apply_window_with_width_one_is_a_threshold() {
        let window = Window { center: 10.0, width: 1.0 };
        assert_eq!(apply_window(&frame(&[9.0, 9.5, 9.6, 11.0]), window, false), vec![0, 0, 255, 255]);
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
