# Compressed test files

Tiny synthetic images (64x64, MONOCHROME2) for JPEG transfer syntaxes that have no pure-Rust encoder. RLE and JPEG
baseline test data is generated in the tests instead.

| File | Transfer syntax | Content |
| --- | --- | --- |
| `jpeg-lossless-sv1-signed16.dcm` | JPEG Lossless SV1 (1.2.840.10008.1.2.4.70) | 2 frames, signed 16 bit, Basic Offset Table |
| `jpeg-lossless-sv6-12bit.dcm` | JPEG Lossless, Process 14 (1.2.840.10008.1.2.4.57), selection value 6 | 1 frame, unsigned 12 bit |
| `jpeg-extended-12bit.dcm` | JPEG Extended (1.2.840.10008.1.2.4.51), 12-bit DCT | same image, lossy; expected to be unsupported |

Pixel (x, y) of frame f is `(y * 64 + x) * scale + offset + f * step` (see `generate.sh`), which the tests in
`src/kitty_image.rs` check.

Created with DCMTK 3.7.1 (`dump2dcm`, `dcmcjpeg`) by running `./generate.sh` in this directory. UIDs and dates added by
`dcmcjpeg` differ on every run; the pixel content does not. The data is synthetic and covered by the project license (MIT).
