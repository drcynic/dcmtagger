use std::io::{self, Write};

use base64::{Engine, engine::general_purpose::STANDARD};
use crossterm::{cursor::MoveTo, execute};
use dicom_core::{PrimitiveValue, Tag, value::Value};
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use ratatui::layout::Rect;

const IMAGE_ID: u32 = 100;
const PLACEMENT_ID: u32 = 100;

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

    pub fn upload(&self, out: &mut impl Write) -> io::Result<()> {
        write!(
            out,
            "\x1b_Ga=t,f=24,s={},v={},i={},q=2,m=0;{}\x1b\\",
            self.width, self.height, IMAGE_ID, self.data
        )?;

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

/// Converts the first frame of uncompressed monochrome pixel data into an 8-bit RGB buffer.
pub fn rgb_image_from_dataset(dataset: &InMemDicomObject) -> Result<RgbImage, String> {
    let uint_attr = |tag: Tag, name: &str| -> Result<u32, String> {
        dataset
            .element(tag)
            .ok()
            .and_then(|e| e.to_int::<u32>().ok())
            .ok_or_else(|| format!("Image not supported: missing {name}"))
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
    let samples_per_pixel = dataset
        .element(tags::SAMPLES_PER_PIXEL)
        .ok()
        .and_then(|e| e.to_int::<u32>().ok())
        .unwrap_or(1);
    if samples_per_pixel != 1 {
        return Err(format!("Image not supported: {samples_per_pixel} samples per pixel"));
    }
    if width == 0 || height == 0 {
        return Err("Image not supported: empty image".to_string());
    }

    let gray: Vec<u8> = match (bits_allocated, pixels) {
        (16, PrimitiveValue::U16(v)) => v.iter().map(|&v| reduce_to_8_bit(v)).collect(),
        (16, PrimitiveValue::U8(b)) => b
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| reduce_to_8_bit(u16::from_le_bytes(c)))
            .collect(),
        (8, PrimitiveValue::U8(b)) => b.to_vec(),
        (8, PrimitiveValue::U16(v)) => v.iter().flat_map(|v| v.to_le_bytes()).collect(),
        (16 | 8, _) => return Err("Image not supported: unexpected pixel data type".to_string()),
        _ => return Err(format!("Image not supported: {bits_allocated} bits allocated")),
    };

    let frame_len = width as usize * height as usize;
    if gray.len() < frame_len {
        return Err(format!(
            "Image not supported: {} pixels found, {width}x{height} expected",
            gray.len()
        ));
    }

    let rgb = gray[..frame_len].iter().flat_map(|&g| [g, g, g]).collect();
    Ok(RgbImage { width, height, rgb })
}

fn reduce_to_8_bit(value: u16) -> u8 {
    ((value / 16) & 0xFF) as u8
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
        assert_eq!(image.rgb, vec![0xFF, 0xFF, 0xFF, 0x10, 0x10, 0x10]);
    }

    #[test]
    fn image_16_bit_from_bytes() {
        let obj = dataset(Some(1), Some(1), 16, u8_pixels(&[0xF0, 0x0F]));
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn image_8_bit() {
        let obj = dataset(Some(2), Some(1), 8, u8_pixels(&[7, 200]));
        let image = rgb_image_from_dataset(&obj).unwrap();
        assert_eq!((image.width, image.height), (1, 2));
        assert_eq!(image.rgb, vec![7, 7, 7, 200, 200, 200]);
    }

    #[test]
    fn image_8_bit_stored_as_words() {
        let obj = dataset(Some(1), Some(2), 8, u16_pixels(&[0xC807]));
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![7, 7, 7, 200, 200, 200]);
    }

    #[test]
    fn multi_frame_uses_first_frame() {
        let obj = dataset(Some(1), Some(1), 8, u8_pixels(&[1, 2, 3]));
        assert_eq!(rgb_image_from_dataset(&obj).unwrap().rgb, vec![1, 1, 1]);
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
}
