use std::borrow::Cow;
use std::ops::Range;

use dicom_core::value::PixelFragmentSequence;
use dicom_dictionary_std::uids;
use dicom_encoding::TransferSyntaxIndex;
use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
use jpeg_decoder::{ColorTransform, Decoder, Error as JpegError, PixelFormat, UnsupportedFeature};

/// Decompressor for encapsulated pixel data.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Codec {
    /// Fragments hold native little endian samples.
    EncapsulatedUncompressed,
    Rle,
    JpegLossy,
    JpegLossless,
}

impl Codec {
    /// Lossy JPEG color frames are converted to RGB by the decoder.
    pub fn converts_to_rgb(self, samples_per_pixel: u32) -> bool {
        self == Codec::JpegLossy && samples_per_pixel == 3
    }

    fn is_jpeg(self) -> bool {
        matches!(self, Codec::JpegLossy | Codec::JpegLossless)
    }
}

pub fn codec_for(transfer_syntax: &str) -> Result<Codec, String> {
    match transfer_syntax.trim_end_matches(['\0', ' ']) {
        uids::ENCAPSULATED_UNCOMPRESSED_EXPLICIT_VR_LITTLE_ENDIAN => Ok(Codec::EncapsulatedUncompressed),
        uids::RLE_LOSSLESS => Ok(Codec::Rle),
        uids::JPEG_BASELINE8_BIT | uids::JPEG_EXTENDED12_BIT => Ok(Codec::JpegLossy),
        uids::JPEG_LOSSLESS | uids::JPEG_LOSSLESS_SV1 => Ok(Codec::JpegLossless),
        other => Err(format!("Image not supported: {}", transfer_syntax_name(other))),
    }
}

/// "<name> (<uid>)", or only the UID if the registry does not know it.
pub fn transfer_syntax_name(uid: &str) -> String {
    let uid = uid.trim_end_matches(['\0', ' ']);
    match TransferSyntaxRegistry.get(uid) {
        Some(ts) => format!("{} ({uid})", ts.name()),
        None => format!("transfer syntax {uid}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FrameColor {
    AsStored,
    Rgb,
}

/// One decompressed frame: interleaved samples at full resolution.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedFrame {
    pub samples: Vec<u16>,
    pub width: u32,
    pub height: u32,
    pub samples_per_pixel: u32,
    /// Sample precision of a JPEG frame.
    pub precision: Option<u8>,
    pub color: FrameColor,
}

impl DecodedFrame {
    pub fn byte_size(&self) -> usize {
        self.samples.len() * size_of::<u16>()
    }
}

/// Image attributes from the dataset that a frame must match.
#[derive(Debug, Clone, Copy)]
pub struct FrameLayout<'a> {
    pub width: u32,
    pub height: u32,
    pub samples_per_pixel: u32,
    pub bits_allocated: u32,
    pub photometric: Option<&'a str>,
}

/// The compressed bytes of frame `frame_index`, borrowed if the frame is a single fragment. Frames are located by the
/// Extended Offset Table, the Basic Offset Table, one fragment per frame, all fragments for a single frame or, for
/// JPEG, by the SOI marker at the start of a fragment.
pub fn frame_data<'a>(
    pixels: &'a PixelFragmentSequence<Vec<u8>>,
    extended_offsets: Option<&[u64]>,
    frames: u32,
    codec: Codec,
    frame_index: u32,
) -> Result<Cow<'a, [u8]>, String> {
    let fragments = pixels.fragments();
    let frames = frames as usize;
    let basic_offsets: Vec<u64> = pixels.offset_table().iter().map(|&o| u64::from(o)).collect();
    let ranges = extended_offsets
        .and_then(|offsets| ranges_from_offsets(fragments, offsets, frames))
        .or_else(|| ranges_from_offsets(fragments, &basic_offsets, frames))
        .or_else(|| (fragments.len() == frames).then(|| (0..frames).map(|i| i..i + 1).collect()))
        .or_else(|| (frames == 1).then(|| ranges_from_starts(&[0], fragments.len())))
        .or_else(|| codec.is_jpeg().then(|| ranges_from_soi(fragments)));
    let Some(ranges) = ranges else {
        let name = if codec == Codec::Rle { "RLE" } else { "Encapsulated pixel data" };
        return Err(format!(
            "Image not supported: {name} with {} fragments for {frames} frames",
            fragments.len()
        ));
    };
    let data = match ranges.get(frame_index as usize).map(|range| &fragments[range.clone()]) {
        Some([single]) => Cow::Borrowed(single.as_slice()),
        Some(several) => Cow::Owned(several.concat()),
        None => Cow::Borrowed(&[][..]),
    };
    if data.is_empty() {
        return Err(format!("Image not supported: no pixel data for frame {}", frame_index + 1));
    }
    Ok(data)
}

/// Offsets count from the first fragment's item tag, each item taking 8 header bytes (PS3.5 A.4). `None` unless every
/// offset starts a fragment and they increase.
fn ranges_from_offsets(fragments: &[Vec<u8>], offsets: &[u64], frames: usize) -> Option<Vec<Range<usize>>> {
    if offsets.len() != frames || frames == 0 {
        return None;
    }
    let mut starts = Vec::with_capacity(frames);
    let (mut position, mut fragment) = (0u64, 0usize);
    for &offset in offsets {
        while position < offset && fragment < fragments.len() {
            position += 8 + fragments[fragment].len() as u64;
            fragment += 1;
        }
        if position != offset || fragment >= fragments.len() || starts.last() == Some(&fragment) {
            return None;
        }
        starts.push(fragment);
    }
    Some(ranges_from_starts(&starts, fragments.len()))
}

fn ranges_from_soi(fragments: &[Vec<u8>]) -> Vec<Range<usize>> {
    let starts: Vec<usize> = (0..fragments.len())
        .filter(|&i| i == 0 || fragments[i].starts_with(&[0xFF, 0xD8]))
        .collect();
    ranges_from_starts(&starts, fragments.len())
}

fn ranges_from_starts(starts: &[usize], end: usize) -> Vec<Range<usize>> {
    starts
        .iter()
        .enumerate()
        .map(|(i, &start)| start..starts.get(i + 1).copied().unwrap_or(end))
        .collect()
}

/// Decompresses one RLE or JPEG frame; `EncapsulatedUncompressed` frames are native data and not handled here.
pub fn decode_frame(codec: Codec, data: &[u8], layout: &FrameLayout, frame_index: u32) -> Result<DecodedFrame, String> {
    match codec {
        Codec::Rle => decode_rle(data, layout),
        Codec::JpegLossy | Codec::JpegLossless => decode_jpeg(data, layout, codec, frame_index),
        Codec::EncapsulatedUncompressed => Err("Image not supported: uncompressed frame passed to the decoder".to_string()),
    }
}

/// PS3.5 Annex G: a 64-byte header with the segment count and offsets, then one PackBits segment per sample byte,
/// most significant byte first, each holding that byte of every pixel.
fn decode_rle(data: &[u8], layout: &FrameLayout) -> Result<DecodedFrame, String> {
    let fail = |reason: String| format!("RLE decode failed: {reason}");
    let header = data
        .get(..64)
        .ok_or_else(|| fail(format!("fragment of {} bytes is shorter than the header", data.len())))?;
    let words: Vec<usize> = header.as_chunks::<4>().0.iter().map(|&w| u32::from_le_bytes(w) as usize).collect();
    let count = words[0];
    let bytes_per_sample = (layout.bits_allocated / 8) as usize;
    let samples_per_pixel = layout.samples_per_pixel as usize;
    let expected = samples_per_pixel * bytes_per_sample;
    if count == 0 || count > 15 {
        return Err(fail(format!("invalid segment count {count}")));
    }
    if count != expected {
        return Err(fail(format!("{count} segments, {expected} expected")));
    }

    let pixel_count = layout.width as usize * layout.height as usize;
    let mut samples = vec![0u16; pixel_count * samples_per_pixel];
    let mut segment = Vec::with_capacity(pixel_count);
    for index in 0..count {
        let start = words[1 + index];
        let end = if index + 1 < count { words[2 + index] } else { data.len() };
        let bytes = data
            .get(start..end)
            .filter(|_| start >= 64)
            .ok_or_else(|| fail(format!("segment {} offset {start} out of range", index + 1)))?;
        unpack_bits(bytes, pixel_count, &mut segment).ok_or_else(|| fail(format!("segment {} is truncated", index + 1)))?;
        let sample = index / bytes_per_sample;
        let shift = 8 * (bytes_per_sample - 1 - index % bytes_per_sample);
        for (pixel, &byte) in segment.iter().enumerate() {
            samples[pixel * samples_per_pixel + sample] |= u16::from(byte) << shift;
        }
    }
    Ok(DecodedFrame {
        samples,
        width: layout.width,
        height: layout.height,
        samples_per_pixel: layout.samples_per_pixel,
        precision: None,
        color: FrameColor::AsStored,
    })
}

/// PackBits: a header byte n of 0..=127 copies the next n + 1 bytes, -127..=-1 repeats the next byte 1 - n times and
/// -128 is a no-op. Output beyond `len` (e.g. a padding run) is dropped.
fn unpack_bits(src: &[u8], len: usize, out: &mut Vec<u8>) -> Option<()> {
    out.clear();
    let mut i = 0;
    while out.len() < len {
        let header = *src.get(i)? as i8;
        i += 1;
        match header {
            0..=127 => {
                let count = header as usize + 1;
                out.extend_from_slice(src.get(i..i + count)?);
                i += count;
            }
            -127..=-1 => {
                let byte = *src.get(i)?;
                i += 1;
                out.resize(out.len() + (1 - isize::from(header)) as usize, byte);
            }
            -128 => {}
        }
    }
    out.truncate(len);
    Some(())
}

fn decode_jpeg(data: &[u8], layout: &FrameLayout, codec: Codec, frame_index: u32) -> Result<DecodedFrame, String> {
    let fail = |err: JpegError| jpeg_error(err, frame_index);
    let mut decoder = Decoder::new(data);
    if codec.converts_to_rgb(layout.samples_per_pixel) && layout.photometric.is_some_and(|p| p.starts_with("YBR")) {
        decoder.set_color_transform(ColorTransform::YCbCr);
    }
    decoder.read_info().map_err(fail)?;
    let info = decoder
        .info()
        .ok_or_else(|| format!("JPEG decode failed (frame {}): no frame header", frame_index + 1))?;
    let components = match info.pixel_format {
        PixelFormat::L8 | PixelFormat::L16 => 1,
        PixelFormat::RGB24 => 3,
        PixelFormat::CMYK32 => return Err("Image not supported: CMYK JPEG".to_string()),
    };
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    if (width, height, components) != (layout.width, layout.height, layout.samples_per_pixel) {
        return Err(format!(
            "JPEG frame is {width}x{height}x{components}, header says {}x{}x{}",
            layout.width, layout.height, layout.samples_per_pixel
        ));
    }
    let pixels = decoder.decode().map_err(fail)?;
    let count = width as usize * height as usize * components as usize;
    let samples: Vec<u16> = if pixels.len() == count {
        pixels.into_iter().map(u16::from).collect()
    } else if pixels.len() == 2 * count {
        pixels.as_chunks::<2>().0.iter().map(|&c| u16::from_ne_bytes(c)).collect()
    } else {
        return Err(format!(
            "JPEG decode failed (frame {}): {} bytes decoded for {count} samples",
            frame_index + 1,
            pixels.len()
        ));
    };
    Ok(DecodedFrame {
        samples,
        width,
        height,
        samples_per_pixel: components,
        precision: sof_precision(data),
        color: if codec.converts_to_rgb(components) {
            FrameColor::Rgb
        } else {
            FrameColor::AsStored
        },
    })
}

fn jpeg_error(err: JpegError, frame_index: u32) -> String {
    match err {
        JpegError::Unsupported(UnsupportedFeature::SamplePrecision(bits)) => format!("Image not supported: {bits}-bit JPEG Extended"),
        JpegError::Unsupported(UnsupportedFeature::ArithmeticEntropyCoding) => "Image not supported: arithmetic-coded JPEG".to_string(),
        JpegError::Unsupported(UnsupportedFeature::Hierarchical) => "Image not supported: hierarchical JPEG".to_string(),
        err => format!("JPEG decode failed (frame {}): {err}", frame_index + 1),
    }
}

/// Sample precision from the first SOFn marker segment (ITU-T T.81 B.2.2).
fn sof_precision(data: &[u8]) -> Option<u8> {
    let mut i = 2;
    loop {
        if *data.get(i)? != 0xFF {
            return None;
        }
        let marker = *data.get(i + 1)?;
        match marker {
            0xFF => i += 1,
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => return data.get(i + 4).copied(),
            0xD0..=0xD9 | 0x01 => i += 2,
            _ => i += 2 + usize::from(u16::from_be_bytes([*data.get(i + 2)?, *data.get(i + 3)?])),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// PackBits with one replicate run for repeated bytes and literal runs otherwise.
    fn pack_bits(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let run = bytes[i..].iter().take(128).take_while(|&&b| b == bytes[i]).count();
            if run >= 3 {
                out.extend([(1 - run as isize) as u8, bytes[i]]);
                i += run;
            } else {
                let literal = bytes[i..].len().min(128);
                let literal = (1..literal)
                    .find(|&n| bytes[i + n..].iter().take(3).filter(|&&b| b == bytes[i + n]).count() == 3)
                    .unwrap_or(literal);
                out.push((literal - 1) as u8);
                out.extend_from_slice(&bytes[i..i + literal]);
                i += literal;
            }
        }
        out
    }

    /// An RLE frame of interleaved `samples` with one segment per sample byte, most significant byte first.
    pub fn rle_encode(samples: &[u16], samples_per_pixel: usize, bytes_per_sample: usize) -> Vec<u8> {
        let segments: Vec<Vec<u8>> = (0..samples_per_pixel)
            .flat_map(|sample| (0..bytes_per_sample).rev().map(move |byte| (sample, byte)))
            .map(|(sample, byte)| {
                let plane: Vec<u8> = samples
                    .iter()
                    .skip(sample)
                    .step_by(samples_per_pixel)
                    .map(|&v| (v >> (8 * byte)) as u8)
                    .collect();
                let mut packed = pack_bits(&plane);
                if !packed.len().is_multiple_of(2) {
                    packed.push(0x80);
                }
                packed
            })
            .collect();
        let mut header = vec![segments.len() as u32];
        let mut offset = 64;
        for segment in &segments {
            header.push(offset);
            offset += segment.len() as u32;
        }
        header.resize(16, 0);
        let mut out: Vec<u8> = header.iter().flat_map(|w| w.to_le_bytes()).collect();
        segments.iter().for_each(|s| out.extend_from_slice(s));
        out
    }

    fn layout(width: u32, height: u32, samples_per_pixel: u32, bits_allocated: u32) -> FrameLayout<'static> {
        FrameLayout {
            width,
            height,
            samples_per_pixel,
            bits_allocated,
            photometric: None,
        }
    }

    #[test]
    fn pack_bits_round_trip_uses_both_run_kinds() {
        let bytes: Vec<u8> = [1, 2, 3].into_iter().chain([7; 200]).chain([4, 5]).collect();
        let packed = pack_bits(&bytes);
        assert!(packed.iter().any(|&b| (b as i8) < 0), "{packed:?}");
        let mut out = Vec::new();
        unpack_bits(&packed, bytes.len(), &mut out).unwrap();
        assert_eq!(out, bytes);
    }

    #[test]
    fn rle_8_and_16_bit() {
        let samples8: Vec<u16> = (0..12).map(|i| [0, 0, 0, 0, 9, 200][i % 6]).collect();
        let decoded = decode_rle(&rle_encode(&samples8, 1, 1), &layout(4, 3, 1, 8)).unwrap();
        assert_eq!(decoded.samples, samples8);

        let samples16: Vec<u16> = vec![0x0102, 0xFF00, 0xFF00, 0xFF00, 0x00FF, 0x8001];
        let decoded = decode_rle(&rle_encode(&samples16, 1, 2), &layout(3, 2, 1, 16)).unwrap();
        assert_eq!(decoded.samples, samples16);
        assert_eq!((decoded.width, decoded.height, decoded.precision), (3, 2, None));
    }

    #[test]
    fn rle_color_is_interleaved() {
        let samples: Vec<u16> = vec![10, 20, 30, 11, 21, 31];
        let decoded = decode_rle(&rle_encode(&samples, 3, 1), &layout(2, 1, 3, 8)).unwrap();
        assert_eq!(decoded.samples, samples);
        let wide: Vec<u16> = vec![1000, 2000, 3000, 1001, 2001, 3001];
        let decoded = decode_rle(&rle_encode(&wide, 3, 2), &layout(2, 1, 3, 16)).unwrap();
        assert_eq!(decoded.samples, wide);
    }

    #[test]
    fn rle_ignores_trailing_bytes_and_padding_runs() {
        let mut data = rle_encode(&[5, 6], 1, 1);
        data.extend([0xFE, 9, 0, 0]);
        assert_eq!(decode_rle(&data, &layout(2, 1, 1, 8)).unwrap().samples, vec![5, 6]);
    }

    #[test]
    fn corrupt_rle_is_an_error() {
        let valid = rle_encode(&[1, 2, 3, 4], 1, 1);
        let with_word = |index: usize, value: u32| {
            let mut data = valid.clone();
            data[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
            data
        };
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (
                valid[..40].to_vec(),
                "RLE decode failed: fragment of 40 bytes is shorter than the header",
            ),
            (with_word(0, 0), "RLE decode failed: invalid segment count 0"),
            (with_word(0, 16), "RLE decode failed: invalid segment count 16"),
            (with_word(0, 2), "RLE decode failed: 2 segments, 1 expected"),
            (with_word(1, 1000), "RLE decode failed: segment 1 offset 1000 out of range"),
            (with_word(1, 8), "RLE decode failed: segment 1 offset 8 out of range"),
            (valid[..valid.len() - 2].to_vec(), "RLE decode failed: segment 1 is truncated"),
        ];
        for (data, expected) in cases {
            assert_eq!(decode_rle(&data, &layout(2, 2, 1, 8)), Err(expected.to_string()));
        }

        let mut two = rle_encode(&[1, 2, 3, 4, 5, 6], 3, 1);
        two[8..12].copy_from_slice(&60u32.to_le_bytes());
        assert_eq!(
            decode_rle(&two, &layout(2, 1, 3, 8)),
            Err("RLE decode failed: segment 1 offset 64 out of range".to_string()),
            "decreasing offsets"
        );
    }

    fn fragments(offsets: Vec<u32>, fragments: Vec<Vec<u8>>) -> PixelFragmentSequence<Vec<u8>> {
        PixelFragmentSequence::new(offsets, fragments)
    }

    fn jpeg_like(id: u8, len: usize) -> Vec<u8> {
        let mut fragment = vec![0xFF, 0xD8];
        fragment.resize(len, id);
        fragment
    }

    #[test]
    fn frames_from_basic_offset_table() {
        let pixels = fragments(vec![0, 36], vec![vec![1; 10], vec![2; 10], vec![3; 6]]);
        assert_eq!(
            frame_data(&pixels, None, 2, Codec::Rle, 0).unwrap().as_ref(),
            [[1; 10], [2; 10]].concat()
        );
        assert_eq!(frame_data(&pixels, None, 2, Codec::Rle, 1).unwrap().as_ref(), [3; 6]);
        assert!(matches!(frame_data(&pixels, None, 2, Codec::Rle, 1).unwrap(), Cow::Borrowed(_)));
    }

    #[test]
    fn frames_from_extended_offset_table_take_precedence() {
        let pixels = fragments(vec![0, 999], vec![vec![1; 4], vec![2; 4], vec![3; 4]]);
        assert_eq!(
            frame_data(&pixels, Some(&[0, 12]), 2, Codec::Rle, 1).unwrap().as_ref(),
            [[2; 4], [3; 4]].concat()
        );
    }

    #[test]
    fn invalid_offsets_fall_back() {
        let one_per_frame = fragments(vec![0, 5], vec![vec![1; 4], vec![2; 4]]);
        assert_eq!(frame_data(&one_per_frame, None, 2, Codec::Rle, 1).unwrap().as_ref(), [2; 4]);
        let decreasing = fragments(vec![12, 0], vec![vec![1; 4], vec![2; 4]]);
        assert_eq!(frame_data(&decreasing, None, 2, Codec::Rle, 0).unwrap().as_ref(), [1; 4]);
        let single_frame = fragments(vec![], vec![vec![1; 4], vec![2; 4]]);
        assert_eq!(
            frame_data(&single_frame, None, 1, Codec::Rle, 0).unwrap().as_ref(),
            [[1; 4], [2; 4]].concat()
        );
    }

    #[test]
    fn jpeg_frames_split_at_soi() {
        let pixels = fragments(vec![], vec![jpeg_like(1, 6), vec![9; 4], jpeg_like(2, 6), vec![8; 4]]);
        assert_eq!(
            frame_data(&pixels, None, 2, Codec::JpegLossy, 0).unwrap().as_ref(),
            [jpeg_like(1, 6), vec![9; 4]].concat()
        );
        assert_eq!(
            frame_data(&pixels, None, 2, Codec::JpegLossy, 1).unwrap().as_ref(),
            [jpeg_like(2, 6), vec![8; 4]].concat()
        );
        assert_eq!(
            frame_data(&pixels, None, 3, Codec::JpegLossy, 2),
            Err("Image not supported: no pixel data for frame 3".to_string())
        );
        assert_eq!(
            frame_data(&pixels, None, 2, Codec::Rle, 0),
            Err("Image not supported: RLE with 4 fragments for 2 frames".to_string())
        );
    }

    #[test]
    fn empty_frame_is_an_error() {
        let pixels = fragments(vec![], vec![vec![1; 4], vec![]]);
        assert_eq!(
            frame_data(&pixels, None, 2, Codec::Rle, 1),
            Err("Image not supported: no pixel data for frame 2".to_string())
        );
    }

    #[test]
    fn codecs_and_names() {
        assert_eq!(codec_for("1.2.840.10008.1.2.5\0"), Ok(Codec::Rle));
        assert_eq!(codec_for(uids::JPEG_LOSSLESS_SV1), Ok(Codec::JpegLossless));
        assert_eq!(codec_for(uids::JPEG_BASELINE8_BIT), Ok(Codec::JpegLossy));
        assert_eq!(
            codec_for("1.2.840.10008.1.2.4.91"),
            Err("Image not supported: JPEG 2000 Image Compression (1.2.840.10008.1.2.4.91)".to_string())
        );
        assert_eq!(codec_for("1.2.3"), Err("Image not supported: transfer syntax 1.2.3".to_string()));
    }

    #[test]
    fn sof_precision_skips_marker_segments() {
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC3, 0x00, 0x0B, 0x0C, 0x00];
        assert_eq!(sof_precision(&jpeg), Some(12));
        assert_eq!(sof_precision(&jpeg[..9]), None);
        assert_eq!(sof_precision(&[0xFF, 0xD8, 0x00]), None);
    }

    #[test]
    fn garbage_jpeg_is_an_error() {
        let result = decode_jpeg(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00], &layout(1, 1, 1, 8), Codec::JpegLossy, 2);
        assert!(
            result.as_ref().is_err_and(|e| e.starts_with("JPEG decode failed (frame 3): ")),
            "{result:?}"
        );
    }
}
