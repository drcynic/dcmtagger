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

    pub fn place(&self, out: &mut impl Write, area: Rect) -> io::Result<()> {
        if area.width == 0 || area.height == 0 {
            return Ok(());
        }

        let image_ratio = self.width as f64 / self.height as f64;

        // Account for the fact that terminal cells are taller
        // than they are wide.
        //
        // WezTerm's actual cell ratio is preferable to a hardcoded
        // value; this is a reasonable default.
        const CELL_WIDTH_OVER_HEIGHT: f64 = 0.5;

        let available_ratio = area.width as f64 * CELL_WIDTH_OVER_HEIGHT / area.height as f64;

        let (x, y, columns, rows) = if image_ratio > available_ratio {
            // Width is the limiting dimension.
            let columns = area.width;
            let rows = (columns as f64 * CELL_WIDTH_OVER_HEIGHT / image_ratio).round().max(1.0) as u16;
            let y = area.y + area.height.saturating_sub(rows) / 2;

            (area.x, y, columns, rows)
        } else {
            // Height is the limiting dimension.
            let rows = area.height;
            let columns = (rows as f64 * image_ratio / CELL_WIDTH_OVER_HEIGHT).round().max(1.0) as u16;
            let x = area.x + area.width.saturating_sub(columns) / 2;

            (x, area.y, columns, rows)
        };

        execute!(out, MoveTo(x, y))?;

        write!(
            out,
            "\x1b_Ga=p,i={},p={},c={},r={},C=1,q=2\x1b\\",
            IMAGE_ID, PLACEMENT_ID, columns, rows,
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
    pub invert: bool,
}

impl DecodedImage {
    pub fn from_dataset(dataset: &InMemDicomObject) -> Result<Self, String> {
        let frame = decode_frame(dataset, 0)?;
        let window = window_from_dataset(dataset).unwrap_or_else(|| window_from_min_max(&frame));
        Ok(Self {
            frame,
            window,
            invert: is_monochrome1(dataset),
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
        DecodedImage::from_dataset(obj).map(|image| image.to_rgb())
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
        let image = DecodedImage::from_dataset(&obj).unwrap();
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
        let image = DecodedImage::from_dataset(&obj).unwrap();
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
}
