# Decode compressed transfer syntaxes for the image panel

Goal: show images stored with encapsulated (compressed) pixel data in the image panel. Today the panel stops with "Image not supported: compressed transfer syntax". The decompressor should only turn each frame's fragments into native samples. The existing pipeline in `kitty_image.rs` (BitsStored/HighBit, signed pixels, modality, VOI, palette, color models, enhanced multi-frame lookups) then handles those samples unchanged. Files are never re-encoded: saving still writes the original fragments byte for byte and only the header changes. Phase 1 adds only pure-Rust code (no C toolchain). JPEG 2000, HTJ2K, JPEG-LS and JPEG XL come later, behind Cargo features.

## Approved amendment (user decision, 2026-12-20)

Only codecs that can be done in Rust: no C/C++ dependencies (`openjpeg-sys`, `charls`, `jpegxl` are out). The goal is the
transfer syntaxes that matter in practice, not every theoretically possible variant.

- Phase 2: JPEG 2000 (and HTJ2K if supported) with a pure-Rust decoder. Candidates: `hayro-jpeg2000` (memory-safe, MIT/Apache-2.0)
  and `openjp2` (machine-translated OpenJPEG port, unsafe-heavy, BSD-2-Clause). Evaluate correctness on DICOM samples
  (lossless 16-bit, signed, multi-component with YBR_ICT/YBR_RCT), speed and HTJ2K support; no Cargo feature needed.
- Phase 3 (optional): JPEG-LS only if a pure-Rust decoder proves mature (`pure_jpegls`, `j2k-jpegls`). JPEG XL is dropped (rare
  in DICOM). 12-bit JPEG Extended stays "not supported" unless a pure-Rust decoder handles it.
- This replaces open questions 3 and the phase 2/3 lines under "Design" where they name C codecs.

## Current state

- `kitty_image::decode_stored_frame` (src/kitty_image.rs ~829) accepts only `Value::Primitive`. `Value::PixelSequence` returns `Err("Image not supported: compressed transfer syntax")`, and the test `compressed_pixel_data` checks for that error. The same function does native-only work: it computes frame offsets by `frame_index * frame_len`, expands YBR_FULL_422 pixel pairs (`Y1 Y2 Cb Cr`), and de-planarizes `PlanarConfiguration == 1`.
- Every entry point takes `&InMemDicomObject`: `DecodedImage::from_dataset_frame`, `with_frame`, `decode_frame`, `decode_frame_for`, and `min_max_fallback_window`, which can decode frame 0. The transfer syntax is in the file meta (`FileDicomObject::meta().transfer_syntax()`), and that is lost when `&FileDicomObject` derefs to `&InMemDicomObject`.
- `color_model` rejects `YBR_ICT`, `YBR_RCT`, `YBR_PARTIAL_422` and `YBR_PARTIAL_420` ("only used with compressed or retired encodings").
- `App` (src/app.rs ~304) holds `image_dataset: Option<(String, FileDicomObject<InMemDicomObject>)>`. It is read lazily by `load_image_dataset` through `DicomData::full_dataset`. `refresh_image_dataset` merges an edited header with the cached pixel data through `dicom::with_pixel_data_of`, which copies all elements with tag >= (7FE0,0010) from the full file.
- Header loading (`read_until(PIXEL_DATA)`) keeps (7FE0,0001) Extended Offset Table and (7FE0,0002) Extended Offset Table Lengths in the header, because their tags are below PixelData.
- Dependencies: `dicom-transfer-syntax-registry 0.8.2` with default features (`rayon`, `simd`) only. `cargo tree -e features` shows that `jpeg` and `rle` are not enabled, so all encapsulated transfer syntaxes are registry stubs. Stubs still let datasets be read and written. `dicom-pixeldata` is not a dependency, and only version 0.10.1 is in the local registry, which does not match the 0.8 crates.
- Deflated Explicit VR LE (1.2.840.10008.1.2.1.99) is `Codec::Dataset(None)` in 0.8. Neither dicom-object nor dicom-parser 0.8 inflates it, so such files most likely fail at load and are skipped. That is a separate problem and out of scope here.
- Upstream adapters, checked in the 0.8.2 sources:
  - JPEG adapter (`adapters/jpeg.rs`): calls `raw_pixel_data()`, which clones **all** fragments of the file on every `decode_frame`. For cine on large files that costs O(file size) per frame. With several fragments per frame and an empty BOT, it gathers the wrong data. It writes with `dst[off..off+decoded_len]`, which **panics** if the JPEG is larger than Rows/Columns say.
  - RLE adapter: `read_rle_header` slices `fragment[0..4]` and `fragment[4..4*(n+1)]` without bounds checks, and segment ranges are not checked either. A corrupt file **panics**. A panic in the TUI runs the ratatui restore hook, so a caught panic is not acceptable either.
  - `jpeg-decoder 0.3.2`: baseline and extended **8-bit** DCT, progressive, and lossless with 2–16 bit precision (output native-endian u16). It rejects 12-bit DCT (`UnsupportedFeature::SamplePrecision(12)`), arithmetic coding and hierarchical JPEG. With 3 components it converts YCbCr to RGB based on component IDs, JFIF or the Adobe marker, and this can be overridden with `Decoder::set_color_transform`. Lossless output is never color-converted.

Support and build impact per transfer syntax (dicom-rs 0.8 features):

| Transfer syntax (UID) | Pure Rust | Registry feature | Build / size impact |
|---|---|---|---|
| Encapsulated Uncompressed ELE (1.2.840.10008.1.2.1.98) | yes, trivial | built in | none |
| RLE Lossless (1.2.840.10008.1.2.5) | yes | `rle` | none (own decoder ~100 lines) |
| JPEG Baseline / Extended / Lossless / Lossless SV1 (.4.50/.51/.57/.70) | yes, `jpeg-decoder` | `jpeg` | about +200 KB, pulls rayon (default feature) |
| JPEG 2000, Part 2, HTJ2K (.4.90–.93, .4.201–.203) | `openjp2` = machine-translated Rust port (unsafe-heavy) | `openjp2` / `openjpeg-sys` via `jpeg2k 0.10` | openjpeg-sys: C compiler via `cc`, static, about +1 MB, +20–40 s clean build. gcc is present on ubuntu-latest, clang on macOS with Xcode CLT. HTJ2K needs OpenJPEG ≥ 2.5 (verify the bundled version) |
| JPEG-LS (.4.80/.81) | no | `charls` (CharLS, C++, `static`) | C++ compiler (and possibly cmake; verify) on CI and on users' machines |
| JPEG XL (.4.110–.112) | yes, `jxl-oxide` | `jpegxl` | large dependency tree, about +1–2 MB |
| MPEG-2 / H.264 / HEVC | no | stubs | out of scope |

## Design

**Phases.**
- Phase 1 (this task, pure Rust only): Encapsulated Uncompressed, RLE Lossless, and JPEG Baseline/Extended(8-bit)/Lossless/Lossless SV1.
- Phase 2 (separate task): JPEG 2000 and HTJ2K via `jpeg2k`, behind a Cargo feature `jpeg2000`, with `YBR_ICT`/`YBR_RCT` support.
- Phase 3 (optional): JPEG-LS (`charls`, feature `jpegls`) and JPEG XL (`jxl-oxide`).
- Every other encapsulated transfer syntax shows "Image not supported: <TS name> (<uid>)". The name comes from `TransferSyntaxRegistry.get(uid)`.

**Decode path (recommended): own thin codec layer, no `dicom-pixeldata`.**
- New module `src/pixel_codec.rs`:
  - maps the transfer syntax to a codec,
  - maps frames to fragments,
  - decodes RLE with its own bounds-checked decoder (PS3.5 Annex G, PackBits),
  - decodes JPEG by calling `jpeg-decoder` directly.
- Result: `DecodedFrame { samples: Vec<u16> /* interleaved, frame only */, width, height, samples_per_pixel, precision: Option<u8>, color: AsStored | Rgb }`.
- Rejected alternatives:
  - The full `dicom-pixeldata` pipeline duplicates the modality/VOI/color pipeline we already have (which is better tested here, e.g. per-frame functional groups and the VOI LUT heuristic). It pulls in `image`/`ndarray`, would have to match 0.8 exactly, and still has the adapter issues above.
  - Enabling registry features `jpeg`/`rle` and calling `ts.pixel_data_reader().decode_frame()` is possible, best with our own per-frame `PixelDataObject` wrapper to avoid the clone. But the RLE and JPEG adapters can panic on corrupt input, and we cannot tell whether YCbCr was converted. Keep this as the fallback design if the user wants to stay close to upstream. Phase 2/3 C codecs can still go through registry features if that turns out simpler (then pre-validate the dimensions first).

**Integration in `kitty_image.rs`.**
- Add a context type and pass it everywhere pixels are read; attribute lookups still use `.dataset`:
  ```rust
  pub struct PixelSource<'a> { pub dataset: &'a InMemDicomObject, pub transfer_syntax: &'a str, pub cache: Option<&'a FrameCache> }
  ```
  - It is used by `from_dataset_frame`, `with_frame`, `decode_frame`, `decode_frame_for`, `decode_stored_frame` and the frame-0 closure of the min/max fallback.
  - `PixelSource::native(&obj)` (explicit VR LE, no cache) keeps the existing tests to a mechanical change.
- `decode_stored_frame` is split in two:
  1. `frame_samples(source, frame) -> Result<FrameSamples, String>`.
     - Native: today's offset/422/planar logic.
     - Encapsulated: `pixel_codec` through the cache, with **no** 4:2:2 expansion and **no** planar reordering, because codec output is always full resolution and interleaved.
  2. The existing interpretation of the samples (`stored_value` with BitsStored/HighBit, sign extension) on the `Vec<u16>`.
- `color_model` gets the effective photometric interpretation after decoding from `effective_photometric(dataset, codec)`:
  - JPEG lossy with 3 samples and PI `YBR_FULL_422`/`YBR_FULL`: force `ColorTransform::YCbCr` and use `Rgb`.
  - JPEG lossy with PI `RGB`: decoder default (auto) and `Rgb`.
  - JPEG lossy with `YBR_PARTIAL_422`: `Rgb` plus a note "partial range treated as full".
  - JPEG lossless and RLE: PI as stored. `YBR_FULL` → `YbrFull` (our converter). `YBR_FULL_422` with RLE, which the standard does not allow → treated as `YbrFull` with full-resolution samples.
  - Phase 2, J2K with `YBR_ICT`/`YBR_RCT`/`RGB`: `Rgb` (OpenJPEG applies the inverse MCT).
  - Palette and MONOCHROME1/2 are unchanged.
- Check the decoded frame against the header before using it:
  - Width/height must equal Columns/Rows and components must equal SamplesPerPixel, otherwise error "JPEG frame is 512x512x1, header says 256x256x1".
  - If 8-bit output meets BitsAllocated 16, widen the samples.
  - If the JPEG precision is not BitsStored, add the note "JPEG precision 8, BitsStored 12; using JPEG precision" and use the precision as bits_stored with high_bit = precision − 1.
- Encapsulated Uncompressed: the frame's fragment bytes are native LE samples, so they go through the native path on a byte slice.

**Frame → fragment mapping (`pixel_codec::frame_fragments`, computed per call, O(fragments), no copies).**
1. Extended Offset Table present (OV in the header): byte offsets measured, like the BOT, from the first fragment's item tag, counting 8 header bytes per item.
2. Otherwise a non-empty BOT, interpreted the same way.
3. Otherwise fragments == frames: 1:1 mapping.
4. Otherwise frames == 1: concatenate all fragments.
5. Otherwise, for JPEG codecs: a new frame starts at each fragment that begins with `FF D8` (SOI).
6. Otherwise, for RLE (one fragment per frame is required), error "RLE: N fragments for M frames".

Offsets that are out of range, not increasing, or not on a fragment boundary fall back to rule 3/5. The rule actually used is never shown to the user. Multi-fragment frames are concatenated into one buffer for that frame only.

**Decoded frame cache (cine).**
- `FrameCache` holds `RefCell<HashMap<u32, Arc<DecodedFrame>>>` plus a byte counter. It is used only for encapsulated data, because native data is already in memory.
- Budget: a constant `FRAME_CACHE_BYTES = 4 GiB` (the user said memory up to tens of GB is fine). When the budget is reached, stop inserting instead of evicting. Simple, and frames already decoded stay fast.
- Owned by the image dataset in `App`:
  ```rust
  struct ImageDataset { file: String, dataset: FileDicomObject<InMemDicomObject>, frames: FrameCache }
  ```
  - It is dropped together with the dataset.
  - `refresh_image_dataset` clears it, because an edit may change Rows/BitsAllocated/PI.
- `RefCell` is enough if `App` does not need to be `Sync`. Check this; otherwise use `Mutex`.
- Background prefetch of the next frames during cine is **not** part of phase 1. Record it as a follow-up if `per_frame_timing` shows JPEG decode above the frame interval.

**Errors and notes.** All failures stay `Err(String)`, shown in the image panel through `image_status`, like today. Wording:
- `Image not supported: JPEG 2000 Image Compression (1.2.840.10008.1.2.4.91)`
- `JPEG decode failed (frame 3): <jpeg-decoder error>`
- `Image not supported: 12-bit JPEG Extended`, mapped from `SamplePrecision(12)`
- `RLE decode failed: <reason>`

Non-fatal adjustments (precision mismatch, partial YBR) go into `DecodedImage::note`. No panics: every slice index in the RLE decoder and in the fragment mapping is checked (`get(..)`).

**Saving.** Nothing changes in principle: `full_dataset` and `with_pixel_data_of` copy the `PixelSequence` element (offset table plus fragments) unchanged, and `write_to_file` uses the meta transfer syntax. The stub transfer syntaxes have `Codec::EncapsulatedPixelData(None, None)` with explicit VR LE dataset encoding, so writing works without codec features. This must still be **proven by a test** (see Tests): encapsulated file → header edit → save → identical fragments, BOT and transfer syntax.

## Implementation steps

1. `Cargo.toml`:
   - add `jpeg-decoder = "0.3"` (default features, i.e. rayon);
   - add `[dev-dependencies] jpeg-encoder = "0.6"`, which is pure Rust and already in `Cargo.lock` as an optional registry dependency;
   - leave the registry features unchanged.
2. `src/pixel_codec.rs` (new, `mod pixel_codec;` in main.rs):
   - `Codec` enum and `codec_for(ts_uid)`, trimming the trailing `\0`;
   - `frame_fragments`, `decode_rle`, `decode_jpeg(bytes, transform: Option<ColorTransform>)` using `read_info`/`info()` (`PixelFormat` L8, L16, RGB24; `CMYK32` is an error);
   - `decode_encapsulated_frame(dataset, ts, frame) -> Result<DecodedFrame, String>`;
   - `transfer_syntax_name(uid)`.
3. `kitty_image.rs`:
   - add `PixelSource` and `FrameCache`;
   - split `decode_stored_frame` into `frame_samples` and the interpretation step;
   - make `effective_photometric`/`color_model` codec-aware;
   - adjust the 422/planar checks so they apply to native data only;
   - update the signatures of the public functions;
   - turn `compressed_pixel_data` into tests for unsupported transfer syntaxes.
4. `app.rs`:
   - `ImageDataset` struct;
   - `load_image_dataset` / `refresh_image_dataset` (clear the cache);
   - build a `PixelSource` in `update_image` from `dataset.meta().transfer_syntax()`;
   - adjust the tests that access `image_dataset.as_ref().map(|(file, _)| …)`.
5. `frame_timing` bench: pass the transfer syntax and print uncached and cached decode times in two passes.
6. Docs:
   - AGENTS.md: module list, Dependencies, the "Pipeline" line ("uncompressed native pixel data only" → supported transfer syntaxes and cache);
   - README image section: a list of supported transfer syntaxes;
   - TODO.md: mark this task done and add the phase 2/3 tasks.
7. Quality gates: fmt, clippy `--all-targets --all-features -D warnings`, `cargo test --release`.

## Tests

Generate test data at test time where possible, and check in only what cannot be generated:
- **RLE, generated in the test**: a ~30-line encoder writes an RLE header and PackBits segments (literal runs plus one replicate run, so both branches are covered). Cases:
  - 8-bit and 16-bit monochrome (MSB/LSB segment order);
  - signed 16-bit;
  - RGB and YBR_FULL with 3 and 6 segments, PlanarConfiguration declared 1 but output interleaved;
  - palette color;
  - multi-frame with one fragment per frame;
  - corrupt inputs (fragment shorter than 64 bytes, segment count 0 or > 15, offsets out of range or decreasing, truncated run) give `Err` and no panic.
- **JPEG baseline, generated in the test** with `jpeg-encoder` (Luma and YCbCr, 8-bit, quality 100, compared with a tolerance of about ±3). Cases:
  - monochrome window path;
  - PI `YBR_FULL_422` → RGB;
  - multi-frame in four variants: 1:1, BOT with multiple fragments per frame, empty BOT with SOI split, Extended Offset Table;
  - dimension mismatch gives `Err`;
  - frame index out of range.
- **JPEG lossless and 12-bit extended**: no pure-Rust encoder exists. Recommendation: check in 2–3 tiny files (each under 20 KB, e.g. 64x64, `*.dcm` is already in Git LFS) under `testdata/compressed/`. Examples: `jpeg-lossless-sv1-16bit.dcm` and `jpeg-ext-12bit.dcm` (expected unsupported error). Use permissively licensed sources such as pydicom-data or dicom-test-files, or create them once with dcmtk/gdcm and document the command in a README next to them. The test data must not be downloaded at test time (no network access in tests).
- **Save round trip**:
  - build an RLE dataset in memory with transfer syntax 1.2.840.10008.1.2.5 and BOT;
  - `write_to_file` into a temp dir (existing `TempDir` pattern in app.rs tests), then `DicomData::load`;
  - edit a header tag, `save_file`, reopen;
  - check that the transfer syntax, offset table and fragments are byte-identical and the edit is present;
  - the same with the JPEG file.
- **App level**: `frames_app`-style test with an encapsulated multi-frame file: frame steps decode, the cache is filled, `refresh_image_dataset` after an edit clears the cache and still renders.
- Update the existing native tests mechanically through `PixelSource::native`.

## Edge cases

- 12-bit JPEG Extended (common for older CT/MR), arithmetic or hierarchical JPEG: clear "not supported" error. A fix would need another decoder (e.g. `zune-jpeg` has no 12-bit support either; check later).
- JPEG with PI `RGB` but actually YCbCr-encoded (old writers): with the auto transform `jpeg-decoder` decides from component IDs/markers. Wrong colors are possible either way (see Open questions).
- Lossy JPEG declared BitsStored 12 / BitsAllocated 16 with 8-bit content: widen and add a note.
- Odd-length fragments, fragment padding, trailing bytes after EOI: tolerated by jpeg-decoder. RLE ignores bytes beyond the segment end.
- Frames with an empty fragment, or NumberOfFrames larger than the frames available: error for that frame only, the other frames still work (as with the `truncated_later_frame` behavior).
- Signed data (PixelRepresentation 1) with JPEG lossless: decoded bits are raw two's complement, so the existing sign extension applies.
- `MONOCHROME1` stays inverted, because the decoders keep monochrome PI.
- `PALETTE COLOR` RLE (ultrasound): palette lookup on the decoded indices.
- Enhanced multi-frame compressed (per-frame functional groups): unchanged, attributes come from the dataset.
- Very large multi-frame files (thousands of frames): the cache budget stops caching and cine decodes on the fly.
- Header edits of Rows/Columns/BitsAllocated/PI/TS on a compressed file: the cache is cleared and a mismatch error is shown instead of garbage.
- Deflated transfer syntax: not handled (dataset-level, 0.8 cannot read it), unchanged.
- Video transfer syntaxes: "not supported" message with the transfer syntax name.

## Touched files and conflict risk

- `src/kitty_image.rs`: **high** internal churn (signatures, about 100 test call sites). It conflicts with every task touching this file:
  - cine zlib/shm (`KittyImage::upload`): different region, but a mechanical rebase is likely; merge this task first or second, not in parallel with a large kitty_image refactor.
- `src/app.rs` (image state, `update_image`, `load/refresh_image_dataset`, image tests): **medium**.
  - Cine zlib touches the upload/playback code next to it.
  - Multi-file edit / editing all tag types / move series / anonymization call `refresh_image_dataset` through edits. The signature stays the same, so the risk is low.
- `src/pixel_codec.rs`: new, no conflicts. It is reusable by **DICOM send** (decompress for transcoding to Explicit VR LE if a receiver rejects the compressed transfer syntax; send itself sends files unchanged). Send must not assume that every loaded file can be decoded.
- `src/dicom.rs`: tests only (save round trip). Low risk against anonymization, move series and multi-file edit.
- `Cargo.toml` / `Cargo.lock`: trivial conflicts with send (`dicom-ul`) and cine zlib (`flate2`). Resolve by keeping both entries and running `cargo update -w` / a build.
- AGENTS.md, README.md, TODO.md: doc conflicts with every task. Small hunks, resolve by hand.
- No relation to visible_nodes performance (`tree_widget.rs`) or Performance B.

## Open questions

1. **Own codec layer instead of `dicom-pixeldata`?** The TODO says "via dicom-pixeldata". Recommendation: own `pixel_codec` with `jpeg-decoder` plus our own RLE decoder, because it cannot panic, does not clone the whole file per frame, keeps the existing pipeline and needs no version pinning. Change the TODO wording.
2. **Phase 1 pure Rust only (RLE + JPEG family)?** Recommendation: yes. JPEG 2000 is the most common remaining format and gets its own phase 2 task.
3. **JPEG 2000 backend in phase 2:** `openjpeg-sys` (C, static, mature, fast, HTJ2K) or `openjp2` (translated Rust, no C toolchain, slower, unsafe-heavy). Recommendation: `openjpeg-sys` behind a default-on feature `jpeg2000`, so `--no-default-features` builds without a C compiler. ubuntu-latest and macOS runners already have one, so CI needs no change.
4. **Cache budget:** a fixed 4 GiB without eviction, or a CLI option? Recommendation: a constant for now, an option only if needed.
5. **JPEG color transform for PI `RGB`:** auto heuristic (recommended, like jpeg-decoder/most viewers) or trust the PI and never convert (GDCM style)?
6. **Test data:** in-test generation for RLE and baseline JPEG plus 2–3 tiny LFS files for lossless and 12-bit. Recommendation: yes, with a short `testdata/compressed/README.md` naming the source and license.
7. **Show the transfer syntax in the image panel title** (e.g. "JPEG Lossless")? Recommendation: no for now; it is visible in the tag tree (0002,0010).

## Kurzfassung (Deutsch)

- Phase 1, nur reines Rust: RLE Lossless (eigener Decoder) und JPEG Baseline, Extended 8 Bit und Lossless über `jpeg-decoder`, dazu Encapsulated Uncompressed. 12-Bit-JPEG liefert eine klare Fehlermeldung.
- Empfehlung: kein `dicom-pixeldata`. Eine eigene dünne Schicht `src/pixel_codec.rs` dekomprimiert nur, die bestehende Modality-/VOI-/Farb-Pipeline bleibt.
- Grund: Die Upstream-Adapter (0.8.2) können bei kaputten Dateien paniken (RLE-Header, JPEG-Größe) und klonen pro Frame alle Fragmente. Das ist schlecht für Cine.
- Frame-zu-Fragment-Zuordnung in dieser Reihenfolge: Extended Offset Table, dann BOT, dann 1:1, dann ein Frame, dann SOI-Split bei JPEG. Alles bounds-geprüft.
- Farbe nach dem Decode: JPEG lossy YBR_FULL(_422) wird RGB. Bei RLE und JPEG lossless läuft YBR_FULL über den vorhandenen Konverter, ohne 4:2:2-Expansion und ohne Planar-Umordnung. YBR_ICT/RCT kommen in Phase 2 mit JPEG 2000.
- Cache der dekodierten Frames pro angezeigter Datei (Budget 4 GiB, keine Verdrängung). Er wird bei Header-Edits geleert und macht Cine bei komprimierten Daten flüssig.
- Speichern bleibt unverändert, die Fragmente werden 1:1 übernommen. Ein Round-Trip-Test soll das belegen.
- Tests: RLE und Baseline-JPEG werden im Test erzeugt (`jpeg-encoder` als dev-dependency). Für Lossless und 12 Bit 2–3 winzige LFS-Dateien.
- Später: JPEG 2000/HTJ2K (`openjpeg-sys`, C, hinter dem Feature `jpeg2000`), JPEG-LS (CharLS, C++) und JPEG XL.
- Konfliktrisiko: hoch in `kitty_image.rs` (Signaturen, Tests). Deshalb nicht parallel zu cine zlib mergen. Bei den übrigen Tasks gering, Cargo.lock ist trivial.
