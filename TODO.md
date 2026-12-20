# TODO

Open tasks for dcmtagger. Work on them following `.agents/skills/work-on-task/SKILL.md`; items being worked on are marked
`(in progress: <worktree>)`. Add new ones at the end of the matching section.
Concepts for larger tasks are in `docs/plans/` (overview and cross-cutting decisions in `docs/plans/README.md`).

## Open

- [ ] Manual check in a Kitty-capable terminal: zoom/pan placement without flicker, crop inside panel, cell ratio from `window_size()`
      (also tmux/WezTerm), W/L speed on large images, image mode border/title
- [ ] Manual check with real PALETTE COLOR, RGB, YBR_FULL(_422), LINEAR_EXACT and SIGMOID files (no such test data in the repo)
- [ ] Performance B (later, only if A is not enough): build file subtrees / tag header children lazily on first open
      (sort switch and layout rebuild < 20 ms independent of element count); affects expand, search, anchors, undo refresh
- [ ] Compressed decode phase 2: JPEG 2000 (lossless/lossy, HTJ2K if the decoder has it) with a pure-Rust decoder, no C/C++ dependency; evaluate `hayro-jpeg2000` vs. `openjp2` (Rust port, unsafe-heavy); YBR_ICT/YBR_RCT (`docs/plans/compressed-decode.md`)
- [ ] Compressed decode phase 3 (optional): JPEG-LS only if a mature pure-Rust decoder exists (candidates `pure_jpegls`, `j2k-jpegls`); no JPEG XL, no C/C++ codecs, 12-bit JPEG Extended only with a pure-Rust decoder
- [ ] Manual check cine upload in WezTerm/kitty: image shows with default zlib (else try `--image-transport direct`), `-d` title
      shows achieved fps/KB/ms at 30/60 fps, downscaled size while playing in small panels without jumps (also zoomed/panned),
      sharp full-resolution image after stop, no downscaling/errors inside tmux
- [ ] Merge `i` and `m` into `i`: on an element the edit popup gets a scope choice (this file / series / study / subtree;
      wider scopes switch to the multi-edit form keeping the typed value); on nodes representing several files or tags `i`
- [ ] Modifications overview: revert a single change (`x`) or a whole file (`X`) from the popup as an undoable `BatchEditCmd` (see `docs/plans/modifications-overview.md`)
- [ ] Thumbnail grid: prefetch the thumbnails of all series in the background after startup (low priority, on-demand requests first) (in progress: dcmtagger-thumb-prefetch)

## Done

opens the multi-edit; `m` removed (user tests before pushing)
- [x] Image preview on a study or patient node: a grid of small thumbnails, one per contained series (middle slice each);
      needs thumbnail decoding/caching and multi-image Kitty placement; larger task, needs a plan
- [x] Overview of all current modifications: a popup/mode listing per file the changed, added and removed elements
      (old → new), ideally as a diff view, with navigation to the element in the tree; larger task, needs a plan
- [x] Overlays: only `o` toggles them (browse and image mode), drop `O`
- [x] Image mode: `o` also toggles DICOM overlays
- [x] Highlight modified nodes: files, tags (elements) and their ancestors (directories, patient/study/series, groups, tag
      headers) changed since load/last save are shown in a distinct color in all sort orders; cleared by save or by undo
      back to the saved state (see `App::saved_states`)
- [x] Image preview on a series or directory node: show the middle slice (by InstanceNumber/slice position, else tree
      order) instead of the first file; for a single multi-frame file the middle frame
- [x] Overlays (PS3.3 C.9, groups 6000–601E): draw OverlayData (60xx,3000, 1 bit) at OverlayOrigin over the image in a
      contrasting color, per frame for multi-frame overlays (ImageFrameOrigin, NumberOfFramesInOverlay); embedded overlays in
      unused pixel bits (retired) if cheap; toggle key; not: presentation states (separate GSPS files)
- [x] Multi-edit tag field: Enter/Tab take the chosen match into the field; on re-entering the field its text is selected and typing replaces it
- [x] Fuzzy tag search: cycle through the matches with ctrl+n/p and ↑/↓ while the tag field has focus (multi-edit and add)
- [x] Multi-edit/add: tag keyword search case-insensitive and fuzzy (`pat id` finds PatientID)
- [x] Undo back to the saved state leaves files marked modified; compare with the state at load/last save
- [x] Title: drop the input path chip (overlaps the right title, the root node shows the path anyway)
- [x] Sort order 4: only the top level expanded after building (patient/study/series nodes start closed)
- [x] Move: select several nodes with `v` (toggle) and `V` (block start/end), then `x` marks all their files
- [x] Sort order 4: after a move (or any rebuild) keep collapsed/expanded patient/study/series nodes and the screen row of the selection
- [x] Send: default port 11112 (port optional in config.toml and the receiver form)
- [x] rustls is pinned to 0.23.46 in Cargo.lock: 0.23.49 deprecates `rustls::crypto::ring::default_provider` (no post-quantum support), which fails clippy `-D warnings`; pick a non-deprecated provider setup before updating (resolved by the crate upgrade: aws-lc-rs provider)
- [x] Upgrade all crates to current versions (dicom-rs to one version for all crates, rustls incl. non-deprecated provider setup, ratatui/crossterm/tui-textarea, …)
- [x] Multi-edit popup: vim keys and Ctrl+n/Ctrl+p, PN component fields
      vim keys: j/k scroll the preview like arrows, h/l change choices like arrows (non-text fields); Ctrl+n/Ctrl+p
      scroll the preview everywhere; PN values edited in 5 component fields (family, given, middle, prefix, suffix) in `i` and `m`
      multi-valued numeric elements (e.g. ImagePositionPatient) get component-wise Sequence mode (start/step `\`-separated)
- [x] Startup: only the top level is expanded (root open, no sub nodes), first top-level node selected
- [x] Anonymize/de-identify datasets according to DICOM PS3.15 Annex E (Attribute Confidentiality Profiles): Basic Profile plus (concept: `docs/plans/anonymization.md`)
      selectable options (e.g. retain UIDs/dates/device identity, clean descriptors); larger task, needs a plan
- [x] Send datasets to DICOM receivers (C-STORE SCU to a storescp/SCP): manage several receivers (AE title, host, port), with or (concept: `docs/plans/dicom-send.md`)
      without TLS / mutual TLS; larger task, needs a plan
- [x] DICOM send phases 2 + 3: receiver management in the TUI, TLS/mTLS (`docs/plans/dicom-send.md`)
- [x] Support editing of all tag types (larger task, sub-items from code analysis of `tag_edit.rs`, to be refined): (concept: `docs/plans/edit-all-tag-types.md`)
  - [x] Binary VRs (`OB`, `OD`, `OF`, `OL`, `OV`, `OW`, `UN`), currently blocked
  - [x] Sequences (`SQ`), currently blocked
  - [x] Multi-valued string elements (VM > 1, backslash-separated); an edit turns `["A","B"]` into the single string `"A\B"`
        (numeric VRs and `IS`/`DS` already support `\`-separated values)
  - [x] Validation for date/time VRs (`DA`, `TM`, `DT`)
  - [x] Validation for `AT`, `PN`, `UI`, `AS`, `CS` and other string VRs with format rules
  - [x] Editing in tag sort orders (`2`/`3`), currently only in filename sort order
- [x] Edit all tag types, phases B, D, E: editing in orders 2/3, elements inside sequence items, add/delete elements and items (`docs/plans/edit-all-tag-types.md`)
- [x] Cine: if the terminal is the bottleneck at high rates, send frames zlib-compressed (`o=z`) or via shared memory (concept: `docs/plans/cine-upload.md`)
- [x] Move a series to another patient/study (rewrite patient/study attributes of all its files as one undoable command); needs a plan (concept: `docs/plans/move-series.md`)
- [x] Multi-file edit, e.g. set Slice Location for a whole series in one go (start value + offset) (concept: `docs/plans/multi-file-edit.md`)
- [x] DICOM send phase 1: plain C-STORE/C-ECHO, receivers from config, send popup (`docs/plans/dicom-send.md`)
- [x] Decode compressed transfer syntaxes, phase 1: RLE, JPEG Baseline/Extended 8-bit/Lossless via own `pixel_codec` layer (concept: `docs/plans/compressed-decode.md`)
- [x] Edit all tag types, phases A + C: string VR validation and multi-values, binary VRs (`docs/plans/edit-all-tag-types.md`)
- [x] Performance: `visible_nodes()` traverses the whole visible tree on every render (problematic for >150k nodes) (concept: `docs/plans/visible-nodes-performance.md`)
- [x] Performance A: cache built trees per sort order (prebuild in background after start)
      plus flat lowercase search index and O(1) sibling index; layout-tag rebuilds stay (approved 2026-12-20)
- [x] Tag sort orders 2/3: group by patient/study/series (compact hierarchy like order 4), per-series stats/diffs, single series unchanged (approved 2026-12-20)
- [x] Load directories recursively (e.g. a whole data folder with ~11k files / 7 GB) and show subdirectories in sort order 1; needs a plan (memory: lazy pixel data)
- [x] Additional sort order by study/series, not only file-based
- [x] VOI LUT: some writers declare 16-bit entries but use only 12 bits (too dark per standard); optional max-entry heuristic like other viewers (approved 2026-12-20)
- [x] Image: with a per-frame group without a valid window, changing frames keeps the previous window while opening the frame directly uses min/max
- [x] Image: `FrameVOILUTSequence` holding a LUT and LUT-sequence notes inside functional groups are not supported
- [x] Update AGENTS.md architecture/known issues to the current code (status.rs, image mode, cine, pipeline, edit rules)
- [x] Cine: `space play` footer hint is also shown for single-frame images
- [x] Manual check of cine playback (confirmed working by the user in WezTerm with enhanced CT data)
- [x] Cine playback in image mode (requested 2026-12-20): `Space` play/stop, while playing `,`/`.` slower/faster; tested with local
      enhanced CT data
- [x] Manual check with a real multi-frame file (confirmed working by the user with enhanced CT data)

- [x] Select the first file node at startup so an image is visible right away (requested 2026-12-20)
- [x] Do not render the image while the help overlay is shown (it overlaps the help text) (requested 2026-12-20)
- [x] Image display on by default at startup (requested 2026-12-20)
- [x] Image: per-frame VOI LUT (`FrameVOILUTSequence` in functional groups) is not detected
- [x] Image: if frame 0 fails to decode and the dataset has no window, all frames fail (min/max fallback is always taken from frame 0)
- [x] Image: YBR_FULL and other uncompressed color formats are reported as unsupported; signed RGB/palette data not handled
- [x] Help/README: mention that W/L keys only work for monochrome images (README; in the app the W/L keys show a hint)
- [x] Unsupported VOI LUT Sequence / Modality LUT Sequence / VOILUTFunction SIGMOID, LINEAR_EXACT silently fall back to linear W/L; show a note
- [x] PALETTE COLOR images (1 sample per pixel) are shown as grayscale
- [x] Show the image for every node that belongs to a file (sort order 1 file and group nodes, sort order 2/3 tag header → first file);
      only the root shows no image (requested 2026-12-20)
- [x] `App::new` uploads a 100x100 dummy image at startup
- [x] Image: moving to a node without file and back to the same file restores the previous frame instead of frame 0
- [x] Image: after a frame fails to decode, the next good frame loads from scratch (hand-adjusted W/L and zoom/pan lost); after edit/undo/redo zoom/pan resets
- [x] A user-adjusted window is dropped on reload when SeriesInstanceUID is missing (even for the same file after an edit)
- [x] Multi-frame support in image preview (plan approved 2026-12-20, after 1a): `,`/`.` previous/next frame (also in browse
      mode), "Frame n/N" in title, W/L kept across frames, start at frame 0, no per-frame functional groups/cine yet
- [x] Status messages with a level (decided 2026-12-20): errors, warnings and info (saved, quit warning, edit refusals, ...)
      always visible in the footer; pure debug messages (e.g. key pressed) only with `-d/--debug`
- [x] Improved image preview with zoom, pan and window/level support (1a + 1b)
- [x] 1b: Image mode (`Tab`): pan `hjkl`/arrows, zoom `+`/`-`, reset `z`, W/L `H`/`L` (width) `J`/`K` (level), `a` auto;
        zoom/pan via Kitty placement source rect (no re-upload); W/L and zoom in image block title
- [x] 1a: Pixel pipeline: BitsStored/HighBit, signed pixels, Modality LUT, MONOCHROME1, window/level from dataset with
        min/max fallback, replacing the crude `v / 16`; chunked Kitty upload
- [x] Remove `handler_text` (status/debug text) from the image panel; it only shows image-related status
- [x] Only `Q` quits (decided 2026-12-20): `q`/`Esc` no longer quit in browse mode; with unsaved changes the first `Q` warns, a second `Q`
      discards and quits; update footer hint, help and README
- [x] Render path: `visible.iter().position(...).unwrap()` for `visible_start_id`/`selected_id` panics if the node is not visible or gone
- [x] Distinct-value/length statistics (`num_values_and_max_length_by_tag`) are computed only at load; after edits/undo the field widths, the `(VR, len)` header and the sort order `3` filter are stale
- [x] Edit popup: Ctrl shortcuts (Ctrl+A/E/K/Y) are blocked by the input filter in numeric and AT modes
- [x] Edit popup: typing over a selection checks the input filter against the text around the cursor, not the text after deleting the selection
- [x] Search: `find_node_with_text` calls `unwrap()` on `nodes.get(cur_id)`; nodes expanded during incremental search stay expanded after returning to the start node
- [x] Bracketed paste is not disabled again when the app panics (ratatui's panic hook only restores the terminal)
- [x] Undo/redo after a sort change writes node text into an unrelated node (`TagEditCmd` stores a stale `node_id` from the old tree)
- [x] Editing an element inside a sequence edits/creates the top-level element with the same tag (`TagSource` has no sequence path) — silent data corruption; block editing of nested elements for now
- [x] Pasted text in the edit popup bypasses the per-character input filter (validation on save still applies)
- [x] Distinct-value counting treats leading spaces in `IS`/`DS` values as a difference
- [x] Distinct-value counting compares sequences only by their "N items" text; sequences of equal length but different content count as equal
- [x] Help overlay lines do not wrap and are cut off in narrow terminals
- [x] Skipped-files message does not say why a file was skipped (non-DICOM vs. unreadable vs. non-UTF-8 name)
- [x] Footer: right-aligned debug/status text can overlap the key hints (e.g. `q quit`)
- [x] Search: a query of only `/` searches for the empty string and jumps to the next node
- [x] `tree_sorted_by_tag`: `field_width` uses `max_length`, which can be the undefined length `u32::MAX`
- [x] `tree_sorted_by_tag`: group nodes are created before the `min_diff` check, so sort order `3` can show empty groups
- [x] Search mode is left silently when the search text is deleted completely
- [x] `AT` (attribute tag) values are edited and saved as strings (same corruption risk as numeric VRs had); parse `(gggg,eeee)` or block editing
- [x] Distinct-value counting (`num_distinct_values_and_max_length_by_tag`) uses the display string, so values differing only after
      77 chars or in line-break style count as equal
- [x] Browse footer hints do not mention how to quit (`q`/`Esc`)
- [x] Multiline edit: cursor starts at the end of the first line instead of the end of the text
- [x] Validation for `IS` (done with the numeric VR edit fix)
- [x] Editing a numeric binary VR (`US`, `UL`, `SS`, `SL`, `FL`, `FD`, …) stores the new value as a string `PrimitiveValue`;
      it must be parsed into the matching numeric type (risk of corrupt files)
- [x] Set `shown_image_id` so the image is not re-uploaded every frame (also fixes the message in `toggle_images`); also hide the
        previous image/message when the selected node has no file (e.g. group node in tag sort order)
- [x] Fix formatting of multiline strings (e.g. Institution Address in `local_testdata/spine-phantom`)
- [x] Help overlay scrolls only to `len - 3`, independent of the popup height
- [x] `read_dataset` names files with non-UTF-8 filenames `"unknown"`; several such files overwrite each other and saving
      writes to `<dir>/unknown`
- [x] `dicom_obj_and_path_for_filename` and `tree_sorted_by_filename` decide folder vs. single file via `path.is_dir()` at save time; if the loaded
      folder was removed/renamed, saving writes to the folder path instead of failing. Remember the input type at load time
- [x] No `unwrap()` panics in the image render path (`COLUMNS`/`ROWS`/`uint16_slice()`) on 8-bit, compressed or
        multi-frame data, or with `--skip-pixel-data`
- [x] `tree_sorted_by_tag`: remove `to_int::<i32>().unwrap()` on `NUMBER_OF_FRAMES`
- [x] Keep help text (`help.rs`) and `README.md` in sync; key `I` is missing in both
- [x] Edit popup starts with the truncated display value (`get_value_string`, >80 chars + `...`); saving unchanged writes
      the truncated value back to the file (data loss)
- [x] No crash/panic on invalid files in the data folder (e.g. `.DS_Store`); skip them and report instead
- [x] `get_value_string`: `&value_str[..77]` can panic on a non-char boundary with multibyte UTF-8
- [x] `save_modified_files` must not clear `modified_files` if writing failed
