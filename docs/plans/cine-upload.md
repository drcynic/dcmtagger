# Cine: Faster Frame Upload to the Terminal (zlib, Downscaling, Shared Memory)

At high cine rates (30 to 60 fps), most of each frame's time probably goes into getting the image to the terminal, not into decoding it. Decode plus RGB takes about 0.9 to 2 ms per frame in release builds. A 512×512 RGB frame, however, is 786 KB raw and about 1.05 MB once base64-encoded, so 60 fps means pushing about 63 MB/s through the pty and the terminal's parser. The goal is to measure this first, then send fewer bytes per frame. Three options are covered: zlib compression (`o=z`), downscaling to the panel's pixel size during playback, and optionally a transport that skips the pty (shared memory or a temp file). Every option has a safe fallback to today's uncompressed direct upload.

## Current state

- `KittyImage::new` (`src/kitty_image.rs`) base64-encodes the whole RGB buffer into `data: String`. `upload` writes chunks of at most 4096 bytes: `\x1b_Ga=t,f=24,s=W,v=H,i=100,q=2,m=1;…\x1b\\`, then `\x1b_Gq=2,m=…;…`. It never uses `o=`, `t=` or `S=`.
- `App::upload_decoded_image` (`src/app.rs`) runs `decoded.to_rgb()` → `KittyImage::new` → `upload(out)` on every frame change, W/L change and reload. It is called from `update_image`, which runs at the start of `impl Widget for &mut App::render` and writes to `io::stdout()`.
  - `io::stdout()` is a `LineWriter` with a small internal buffer and base64 contains no newlines. So a 1 MB upload turns into several hundred write syscalls of about 4 KB each, plus a `flush`. Each `write` blocks while the pty buffer is full, so the time spent writing is roughly how long the terminal takes to take in the data.
- Monochrome frames (the common CT/MR case) are sent as gray triples `[g,g,g]`, which is 3× redundant. Kitty has no 8-bit grayscale format; only `f=24`, `f=32` and `f=100` exist.
- Zoom and pan only re-send the placement (`a=p` with source rect `x,y,w,h` in **image pixels**, computed by `compute_placement`). `ImageView.pan_x/pan_y` are in image pixels too.
- Cine: `App::run` calls `advance_playback` each loop. `cine_tick` skips overdue frames, so a slow terminal shows up as dropped frames rather than as lag. The fps steps are `CineRate::FPS = [1,2,5,10,15,20,25,30,40,60]`. The title shows `▶ N fps`, which is the target rate, not the rate actually reached.
- The bench `kitty_image::frame_timing::per_frame_timing` (ignored test, `DCMTAGGER_BENCH_FILE`) prints decode, rgb, base64 and upload-to-memory times and the byte count. It cannot see pty throughput.
- Dependencies: there is no zlib or deflate crate in `Cargo.lock` (no `flate2`, `miniz_oxide` or `zlib-rs`). `libc` and `rustix` are pulled in transitively, but they are not direct dependencies.

## Design

### 1. Measure first (debug mode only)

- `UploadStats` in `kitty_image.rs` holds `raw_bytes`, `sent_bytes` (the escape-sequence bytes actually written), `prepare: Duration` (downscale + compress + base64) and `write: Duration` (write_all + flush). `KittyImage::upload` returns it.
- `FpsMeter` in `app.rs` is a ring of the last N frame-shown `Instant`s, with `fps(now) -> f64` over a 1 s window. It takes `now` as a parameter so tests are deterministic.
- With `-d/--debug`, while playing, the image title shows the target and achieved rate plus the last upload, e.g. `▶ 60 fps (38.2) · 1.0 MB 21.3 ms`. Outside playback the last upload is reported through `App::debug`. Without `-d` the UI stays exactly as it is.
- Extend `per_frame_timing` to print, per frame on average: raw size; zlib size and time at levels 1 and 6; and the downscaled size for a sample target (e.g. 256 px). This shows the CPU cost against the bytes saved on real CT data, independent of any terminal.

### 2. Cheap wins with no protocol change (always on)

- Build the whole upload in one reusable `Vec<u8>` (kept in `App`, cleared and reused for each frame) and send it with a single `write_all` and one `flush`. This avoids hundreds of small syscalls and the `LineWriter` overhead. `KittyImage` stops keeping the base64 `String` after upload; it only keeps its dimensions.
- Base64-encode straight into the output buffer (`STANDARD.encode_slice` / `encode_string` into a pre-sized buffer) instead of allocating a fresh String each frame.

### 3. zlib compression (`o=z`)

- Add `flate2` (default rust backend `miniz_oxide`, no C toolchain needed). Compress the raw RGB with `Compression::fast()` (level 1) into a reusable buffer, then base64 it. The first chunk header becomes `a=t,f=24,o=z,s=W,v=H,i=100,q=2,m=…`. Per the spec, `s`/`v` are still the uncompressed dimensions.
- Expected effect (unverified, so measure it): gray triples compress very well because LZ77 finds distance-3 matches, and CT has large black or air areas. A 3× to 10× smaller payload is plausible. Level 1 on 786 KB probably costs a few ms per frame in miniz_oxide. If the bench shows it is too slow at 60 fps, switching the flate2 backend to `zlib-rs` is a one-line change.
- Skip compression for tiny images (say under 16 KB raw), where it does not pay off.

### 4. Downscale frames to the panel's pixel size (during playback)

- Target size = panel cells × cell pixel size. Cell pixel size comes from `crossterm::terminal::window_size()` (`width/columns`, `height/rows`), and `image_area` is already known from the previous render. Multiply by `zoom` so zoomed playback stays sharp, and never go above the source size. If the terminal reports no pixel size, don't downscale.
- Only during playback: those frames are re-uploaded anyway. When playback stops, upload the current frame again at full resolution so zoom and pan keep working without re-uploads. Resizing or zooming during playback simply affects the next frame.
- Algorithm: an area-average (box) filter on the 8-bit RGB output of `to_rgb`, as a new free function `downscale_rgb(&RgbImage, max_w, max_h) -> RgbImage` that keeps the aspect ratio. It runs on the RGB output, so palette and color frames are handled correctly.
- Placement: `KittyImage` stores both the **logical** size (source pixels) and the **uploaded** size. `place` calls `compute_placement` with the logical size (so pan stays in source pixels and nothing else changes), then scales `x,y,w,h` by uploaded/logical, rounds, and clamps to the uploaded size.
- Be honest about the gain: a 512² CT in a half-screen panel on a HiDPI display (e.g. 100 cols × 16 px = 1600 px) gets **no** downscaling. The big win is for large frames such as 1024² XA/US or 2048²+ mammography and tomosynthesis, or small panels. For 512² CT, zlib is the lever that matters.

### 5. Non-pty transport (optional, behind detection or a flag)

- `t=s` shared memory: write RGB into a POSIX shm object (`shm_open` + `mmap`, needs `libc` as a direct dependency plus `unsafe`), then send only `a=t,t=s,f=24,s=W,v=H,S=<size>;base64(name)`. The terminal reads the object and unlinks it. On macOS, names are limited to about 31 characters.
- `t=t` temp file: write to `$TMPDIR/…tty-graphics-protocol…` (the name must contain that string) and send the base64 path. The terminal deletes the file. No `unsafe` needed, but it does disk or page-cache I/O.
- Terminal support (uncertain; verify manually):

| Terminal | `t=d` | `o=z` | `t=s` | `t=t`/`t=f` |
|---|---|---|---|---|
| kitty | yes | yes | yes | yes |
| Ghostty | yes | yes (believed) | yes (believed) | yes (believed) |
| WezTerm | yes (user confirmed cine works) | probably | uncertain, maybe not | probably |
| Konsole | partial | uncertain | probably no | uncertain |
| tmux / ssh | passthrough only | as terminal | **never** (remote) | **never** (remote) |

- Shared memory and file transport only work when the terminal runs on the same machine. A failure is silent because we send `q=2`, which would leave a blank panel. They therefore need detection or an explicit opt-in.

### 6. Selection and fallback

- Detection runs at startup in `main.rs` after `ratatui::init` (raw mode) and before `App::run`. Write a query `\x1b_Gi=31,s=1,v=1,a=q,t=<t>,f=24[,o=z];<payload>\x1b\\` for each candidate, followed by DA1 `\x1b[c`. Then read from the tty until the DA1 reply arrives or 300 ms pass. An `OK` reply for an id means that transport is supported. Do this before crossterm's event reader starts, so its parser never sees the APC replies.
- Override: `--image-transport auto|direct|zlib|shm|file` (CLI, in the clap struct in `app.rs`). `auto` = the best detected option, with this preference: shm, then zlib, then direct. Without detection (phase 3 not done), `auto` = zlib.
- Downscaling during playback is on by default. `--no-cine-downscale` turns it off (or drop that flag if nobody wants it).
- Runtime fallback: if shm setup fails (`shm_open` error), switch permanently to zlib or direct for this session and report it with `App::warn`.

## Implementation steps

1. **Phase 0, measure:** add `UploadStats`, `FpsMeter` and the debug title line, and extend `per_frame_timing` (zlib levels 1/6 and downscale sizes). Have the user try 30/60 fps in WezTerm or kitty with `-d` and note bytes, write ms and achieved fps. Stop here if 60 fps is already reached.
2. **Phase 1, buffering:** single-buffer upload with one `write_all`, base64 into a reused buffer, no stored `data: String`. Change the `KittyImage` API to something like `KittyImage::upload_rgb(&mut self, rgb: &RgbImage, opts: UploadOptions, buf: &mut Vec<u8>, out) -> io::Result<UploadStats>`.
3. **Phase 2, zlib:** add `flate2`, `UploadOptions { compression: Option<Compression>, … }`, `o=z` in the first-chunk header, a size threshold, and the CLI flag (`direct`/`zlib`/`auto`). Default `auto` = zlib.
4. **Phase 3, downscale:** `downscale_rgb`, logical vs uploaded size in `KittyImage`, scaled source rect in `place`. Use it in `upload_decoded_image` only while `self.playback.is_some()`. `stop_playback` triggers a full-resolution re-upload (invalidate `shown_image`, or call `upload_decoded_image` directly).
5. **Phase 4 (optional), detection + shm/file:** startup query in `main.rs`, a `Transport` enum, shm via `libc` (macOS + Linux; on other targets `shm` is unavailable and the option is rejected), temp-file transport. Only do this if phases 2 and 3 are not enough.
6. Docs: README/help get the CLI flag(s) (no new key, so the `help.rs` drift tests are unaffected unless a key is added). Update the AGENTS.md "Image Display" section (upload path, transports, debug stats) and the TODO.md entry.

## Tests

All tests are deterministic: none measure time or rely on wall-clock timing.

- `upload` with `o=z`: write into a `Vec<u8>`, split on `\x1b_G…\x1b\\`, check the first header contains `o=z,s=W,v=H` and later chunks contain only `q=2,m=`, every payload is ≤ 4096 bytes and only the last has `m=0`. Concatenate the payloads, base64-decode, zlib-decode (`flate2::read::ZlibDecoder`), and compare with the input RGB.
- Uncompressed path: the same round trip without `o=z`. Existing tests (`upload.starts_with("\x1b_Ga=t,")`, `contains("a=t")`) keep passing.
- Below the size threshold there is no `o=z`.
- `downscale_rgb`: output size for several aspect ratios, no upscaling, a uniform color stays uniform, a 2×2 box averages correctly, 1-pixel edge cases.
- Placement with a downscaled image: the same `ImageView` gives the same cell rect `c,r,col,row` as at full resolution, and `x,y,w,h` are scaled and stay inside the uploaded size (property-style loop over zoom/pan values).
- `FpsMeter` with synthetic `Instant`s (`base + n × interval`): e.g. 30 frames over 1 s gives about 30.
- App-level: during playback with a fake `window_size` / `image_area`, the upload has the downscaled `s=`/`v=`; after `stop_playback` the next update re-uploads at full size. This needs `cell_pixel_size` injected as an `App` field (set in render, settable in tests) instead of calling `window_size()` inside the logic.
- Transport detection: test a pure parser for the reply bytes (`\x1b_Gi=31;OK\x1b\\` … `\x1b[?62;…c`) that returns the supported set. Don't test the tty I/O itself.
- Benchmarks stay in the ignored `per_frame_timing`.

## Edge cases

- Terminal without `o=z` support: the image would silently not appear (because of `q=2`). Mitigate with detection or the `direct` flag, and mention it in the README.
- No pixel size reported (`window_size()` returns 0, some tmux setups): no downscaling.
- Panel bigger than the image, or zoom ≥ source/target: no downscaling, upload full size.
- Resizing or zooming during playback: the target changes and the next frame uses it. The placement is always computed from the logical size, so nothing jumps.
- W/L change during playback: already re-uploads, using the same path (downscaled).
- Stopping playback (Space, leaving image mode, help overlay, `I`): the full-resolution upload must happen exactly once and before the placement is drawn. With the help overlay open, the placement stays hidden, but the upload may still happen.
- A single frame bigger than a shm or temp-file limit, a full `/tmp`, a sandboxed terminal that cannot open the path: runtime fallback plus a warning.
- Remote sessions (ssh, tmux on a remote host): shm/file must never be chosen automatically without a successful detection reply.
- Color/palette images compress less well than gray triples. That is fine; this is only about size.
- Odd sizes or rounding in the scaled source rect: clamp so `x + w ≤ uploaded_w`, and keep `w, h ≥ 1`.

## Touched files and conflict risk

- `src/kitty_image.rs`: `KittyImage`, upload, new `downscale_rgb`, `UploadStats`, bench. **Medium** conflict risk with *compressed decode* (`dicom-pixeldata`), which changes `decode_frame`/`decode_stored_frame` in the same file. The areas are separate (top of file vs pipeline), so merges should be mechanical.
- `src/app.rs`: `upload_decoded_image`, `stop_playback`, `image_title`, `place_image`, new fields, CLI struct. **Medium** risk with *visible_nodes performance* (same `render` function, though different lines) and low to medium with *multi-file edit*, *editing all tag types*, *move series* and *anonymization*, which add keys/commands in `handle_key_event` (merge noise only). *DICOM send* may add CLI or config options in the same clap struct, so expect small conflicts there.
- `Cargo.toml` / `Cargo.lock`: adds `flate2` (and `libc` in phase 4). *Compressed decode* (`dicom-pixeldata`) and *DICOM send* (`dicom-ul`, TLS) also add dependencies, so lockfile conflicts are likely. Resolve them by re-running `cargo update -p …` / `cargo build`, never by hand-editing. `dicom-pixeldata` may pull in `flate2` itself; keep the versions compatible.
- `src/main.rs`: startup detection (phase 4 only). Low risk.
- `README.md`, `src/help.rs`, `AGENTS.md`, `TODO.md`: docs. Low risk, but everyone edits TODO.md, so rebase before the squash merge.
- No dependency on the other open tasks. Compressed decode does make the CPU side slower, which makes this task's measurements more relevant, but neither task blocks the other.

## Open questions

1. **Default transport without detection?** Options are `zlib` (fast win, risk of a blank image on terminals without `o=z`) or `direct` (safe, opt-in zlib). *Recommendation:* default zlib once phase 2 is checked manually in WezTerm and kitty, with `--image-transport direct` as the escape hatch.
2. **Implement phase 4 (shm/file + startup detection) now or only if needed?** *Recommendation:* only if phases 2 and 3 still don't reach 60 fps for the user's data. It adds `unsafe`, a `libc` dependency and terminal-specific behaviour.
3. **Downscaling: only during playback, or always?** Always would mean re-uploading on every zoom or resize. *Recommendation:* only during playback, with a full-resolution re-upload on stop.
4. **zlib level / backend:** level 1 with miniz_oxide or zlib-rs? *Recommendation:* start with level 1 and miniz_oxide, and switch the backend only if the bench shows more than about 4 ms per frame.
5. **Show the achieved fps only in debug mode, or always while playing?** *Recommendation:* show the achieved fps always while playing when it falls clearly below the target (e.g. `▶ 60 fps (38)`), and the byte and ms stats only with `-d`.
6. **Configuration surface:** CLI flag vs env var vs (future) config file? *Recommendation:* a CLI flag now. Move it into a config file if *DICOM send* introduces one.

## Kurzfassung (Deutsch)

- Ziel: Cine bei 30–60 fps flüssig machen, wenn das Terminal (base64 + pty, ca. 63 MB/s bei 512² und 60 fps) der Engpass ist. Dekodieren kostet nur ca. 1–2 ms pro Frame.
- Zuerst messen: Mit `-d` zeigt der Titel die erreichten fps sowie Bytes und Schreibzeit pro Upload. Der Bench `per_frame_timing` vergleicht zlib Level 1/6 und Downscale-Größen.
- Gratis-Gewinn: Upload in einem Puffer mit einem einzigen `write_all` statt hunderter kleiner Writes über den `LineWriter` von stdout.
- zlib (`o=z`, Level 1, neue Abhängigkeit `flate2`): Graustufen-Tripel und schwarzer Hintergrund dürften sich 3–10× komprimieren lassen (unbestätigt, muss gemessen werden). Für 512²-CT ist das der wichtigste Hebel.
- Downscaling auf die Pixelgröße des Panels nur während der Wiedergabe. Pan und Zoom bleiben in Quellpixeln, nach dem Stopp wird das Bild einmal in voller Auflösung neu hochgeladen. Das hilft vor allem bei großen Frames, bei 512²-CT meist nicht.
- Shared Memory (`t=s`) bzw. Temp-Datei (`t=t`) nur optional in Phase 4: geht nur lokal, die Terminal-Unterstützung ist unsicher (sicher nur kitty, WezTerm/Konsole fraglich) und wegen `q=2` gibt es bei Fehlern nur ein leeres Bild, deshalb nur mit Erkennung beim Start oder per Flag.
- Fallback und Übersteuerung über `--image-transport auto|direct|zlib|shm|file`, Standard-Empfehlung zlib.
- Tests: Escape-Sequenzen in `Vec<u8>`, zlib-Round-Trip, Downscale- und Placement-Mathematik, `FpsMeter` mit synthetischen Zeitpunkten, keine zeitabhängigen Tests.
- Konfliktrisiko: `kitty_image.rs` mit „komprimiertes Dekodieren“, `app.rs`-Render mit „visible_nodes-Performance“, `Cargo.lock` mit allen Tasks, die neue Abhängigkeiten bringen.
- Offene Entscheidungen: Standard-Transport, ob Phase 4 überhaupt nötig ist, Downscaling nur bei Wiedergabe, fps-Anzeige immer oder nur mit `-d`.
