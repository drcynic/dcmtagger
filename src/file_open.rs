//! Opening DICOM files. Since 0.10, dicom-object rejects files whose file meta UIDs contain characters other than
//! digits and dots; such files are read with the offending characters masked and the original values restored.

use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::Path;

use anyhow::{Context, Result, bail};
use dicom_core::Tag;
use dicom_dictionary_std::tags;
use dicom_object::file::ReadPreamble;
use dicom_object::{DefaultDicomObject, FileMetaTable, OpenFileOptions, ReadError, meta};

const MAX_META_LEN: u64 = 64 * 1024;
const PREAMBLE_LEN: usize = 128;
const MAGIC: &[u8] = b"DICM";
/// Explicit VR little endian VRs with a reserved field and a 4-byte length (PS3.5 7.1.2).
const LONG_LENGTH_VRS: [&[u8]; 13] = [
    b"OB", b"OD", b"OF", b"OL", b"OV", b"OW", b"SQ", b"SV", b"UC", b"UN", b"UR", b"UT", b"UV",
];

/// The whole file at `path`.
pub fn open_file(path: impl AsRef<Path>) -> Result<DefaultDicomObject> {
    open(path.as_ref(), None)
}

/// The file at `path` up to, excluding, PixelData.
pub fn open_header(path: impl AsRef<Path>) -> Result<DefaultDicomObject> {
    open(path.as_ref(), Some(tags::PIXEL_DATA))
}

fn options(read_until: Option<Tag>) -> OpenFileOptions {
    match read_until {
        Some(tag) => OpenFileOptions::new().read_until(tag),
        None => OpenFileOptions::new(),
    }
}

fn open(path: &Path, read_until: Option<Tag>) -> Result<DefaultDicomObject> {
    match options(read_until).open_file(path) {
        Err(ReadError::ParseMetaDataSet {
            source: meta::Error::InvalidUid { .. },
        }) => open_masked(path, read_until),
        result => Ok(result?),
    }
}

fn open_masked(path: &Path, read_until: Option<Tag>) -> Result<DefaultDicomObject> {
    let mut file = File::open(path)?;
    let mut prefix = Vec::new();
    (&mut file).take(MAX_META_LEN).read_to_end(&mut prefix)?;
    let magic_start = if prefix.get(PREAMBLE_LEN..PREAMBLE_LEN + MAGIC.len()) == Some(MAGIC) {
        PREAMBLE_LEN
    } else if prefix.starts_with(MAGIC) {
        0
    } else {
        bail!("no DICOM file meta group");
    };
    let originals = mask_meta_uids(&mut prefix[magic_start + MAGIC.len()..])?;
    let mut masked = Cursor::new(prefix);
    masked.set_position(magic_start as u64);
    let mut obj = options(read_until)
        .read_preamble(ReadPreamble::Never)
        .from_reader(masked.chain(BufReader::new(file)))?;
    let meta = obj.meta_mut();
    for (tag, value) in originals {
        *meta_uid_mut(meta, tag) = value;
    }
    Ok(obj)
}

fn meta_uid_mut(meta: &mut FileMetaTable, tag: Tag) -> &mut String {
    match tag {
        tags::MEDIA_STORAGE_SOP_CLASS_UID => &mut meta.media_storage_sop_class_uid,
        tags::MEDIA_STORAGE_SOP_INSTANCE_UID => &mut meta.media_storage_sop_instance_uid,
        _ => &mut meta.implementation_class_uid,
    }
}

fn is_uid_byte(byte: u8) -> bool {
    byte == b'.' || byte == 0 || byte.is_ascii_digit() || byte.is_ascii_whitespace()
}

/// Replaces invalid characters in the checked UIDs of the file meta group `meta` (explicit VR little endian, after the
/// magic) by `0`; returns the original values, padded to even length as dicom-object stores them. TransferSyntaxUID is
/// left alone, it has to be a known one anyway.
fn mask_meta_uids(meta: &mut [u8]) -> Result<Vec<(Tag, String)>> {
    let checked = [
        tags::MEDIA_STORAGE_SOP_CLASS_UID,
        tags::MEDIA_STORAGE_SOP_INSTANCE_UID,
        tags::IMPLEMENTATION_CLASS_UID,
    ];
    let mut originals = Vec::new();
    let mut pos = 0;
    while let Some(header) = meta.get(pos..pos + 8) {
        let tag = Tag(
            u16::from_le_bytes([header[0], header[1]]),
            u16::from_le_bytes([header[2], header[3]]),
        );
        if tag.group() != 0x0002 {
            break;
        }
        let (len, value_start) = if LONG_LENGTH_VRS.contains(&&header[4..6]) {
            let len = meta.get(pos + 8..pos + 12).context("truncated file meta group")?;
            (u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize, pos + 12)
        } else {
            (u16::from_le_bytes([header[6], header[7]]) as usize, pos + 8)
        };
        let value = meta.get_mut(value_start..value_start + len).context("file meta group too long")?;
        if checked.contains(&tag) && !value.iter().all(|&byte| is_uid_byte(byte)) {
            let mut original = String::from_utf8_lossy(value).into_owned();
            if original.len() % 2 == 1 {
                original.push('\0');
            }
            originals.push((tag, original));
            value.iter_mut().filter(|byte| !is_uid_byte(**byte)).for_each(|byte| *byte = b'0');
        }
        pos = value_start + len;
    }
    Ok(originals)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_meta_uid_is_read_with_its_original_value() {
        let obj = open_file("testdata/test.dcm").expect("testdata/test.dcm must be a real DICOM file (git lfs pull)");
        assert_eq!(obj.meta().media_storage_sop_instance_uid(), "aa9e3e59-9171-4980-8685-17cdb813d7ee");
        assert_eq!(obj.meta().media_storage_sop_class_uid(), "1.2.840.10008.5.1.4.1.1.2");
        assert!(obj.get(tags::PIXEL_DATA).is_some());
        let header = open_header("testdata/test.dcm").unwrap();
        assert_eq!(
            header.meta().media_storage_sop_instance_uid(),
            "aa9e3e59-9171-4980-8685-17cdb813d7ee"
        );
        assert!(header.get(tags::PIXEL_DATA).is_none());
        assert_eq!(header.get(tags::PATIENT_NAME), obj.get(tags::PATIENT_NAME));
    }

    #[test]
    fn mask_replaces_only_invalid_characters_of_checked_uids() {
        let mut meta = Vec::new();
        let mut element = |tag: Tag, vr: &[u8], value: &[u8]| {
            meta.extend(tag.group().to_le_bytes());
            meta.extend(tag.element().to_le_bytes());
            meta.extend(vr);
            meta.extend((value.len() as u16).to_le_bytes());
            meta.extend(value);
        };
        element(tags::MEDIA_STORAGE_SOP_INSTANCE_UID, b"UI", b"1.2-x");
        element(tags::TRANSFER_SYNTAX_UID, b"UI", b"1.a\0");
        element(tags::IMPLEMENTATION_CLASS_UID, b"UI", b"1.2\0");
        element(tags::PATIENT_NAME, b"PN", b"a-b ");
        let originals = mask_meta_uids(&mut meta).unwrap();
        assert_eq!(originals, vec![(tags::MEDIA_STORAGE_SOP_INSTANCE_UID, "1.2-x\0".to_string())]);
        assert_eq!(&meta[8..13], b"1.200");
        assert_eq!(&meta[21..25], b"1.a\0");
        assert_eq!(&meta[45..49], b"a-b ");
    }

    #[test]
    fn valid_files_and_non_dicom_files_behave_as_before() {
        assert!(open_header("Cargo.toml").is_err());
        let dir = std::env::temp_dir().join(format!("dcmtagger-test-{}-file-open", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut obj = open_file("testdata/test.dcm").unwrap();
        obj.meta_mut().media_storage_sop_instance_uid = "1.2.34".to_string();
        obj.write_to_file(dir.join("valid.dcm")).unwrap();
        let reread = options(None).open_file(dir.join("valid.dcm")).unwrap();
        assert_eq!(open_file(dir.join("valid.dcm")).unwrap().meta(), reread.meta());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
