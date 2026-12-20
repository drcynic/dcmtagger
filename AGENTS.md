# dcmtagger – Project Overview for Agents

Terminal UI (TUI) for viewing and editing DICOM tags, written in Rust (edition 2024, toolchain pinned to 1.98 via
`rust-toolchain.toml`, `rust-version` in `Cargo.toml` and the CI toolchain).
Author: Daniel Szymanski. Status: proof of concept, active development on `main`.

## Language

- All files (code, comments, docs, commit messages, skills) are written in **English**.
- Chat with the user may be in German.

## Commits

- No `Co-Authored-By: Claude …` or any other AI attribution line in commit messages or PR descriptions.
- Push only `main`, in batches (see `work-on-task`, step 4) to keep CI runs low; never push task branches, never force-push.

## Quality Rules (mandatory)

Before finishing any task, apply these skills (in `.agents/skills/`):

| Skill               | Rule                                                                                           |
| ------------------- | ---------------------------------------------------------------------------------------------- |
| `rust-fmt-clean`    | `cargo fmt --all -- --check` reports no differences                                            |
| `rust-clippy-clean` | `cargo clippy --all-targets --all-features -- -D warnings` reports no warnings                 |
| `rust-tests-pass`   | `cargo test` is fully green                                                                    |
| `minimal-comments`  | Comments only where the code cannot explain itself (hacks, workarounds, non-obvious bug fixes) |

CI (`.github/workflows/ci.yml`) checks fmt, clippy (`--release`, `-D warnings`), tests (`--release`) and a release build on every push to `main`.

## Build & Run

```sh
cargo build
cargo run -- <file.dcm | directory> [-d|--debug] [-s|--skip-pixel-data]
cargo test
```

- The app is an interactive TUI (ratatui/crossterm) and cannot meaningfully run headless. Do not launch it as an agent; verify behavior through tests.
- Test data: `testdata/test.dcm`, `testdata/test2.dcm` (Git LFS, see `.gitattributes`; CI checks out with `lfs: true`), used by the app tests. `local_testdata/` is gitignored.
- `kitty_image::frame_timing::per_frame_timing` is `#[ignore]`d; it prints decode/RGB/upload timings for the multi-frame file in `DCMTAGGER_BENCH_FILE` (`cargo test --release frame_timing -- --ignored --nocapture`).

## Formatting

`rustfmt.toml`: `max_width = 140`, `fn_call_width = 85`. Long lines are intentional.

## Dependencies (Cargo.toml)

`ratatui 0.29`, `crossterm 0.29`, `tui-textarea 0.7`, `dicom-* 0.8` (core, object, encoding, dictionary-std, transfer-syntax-registry), `slotmap` (tree node IDs), `clap` (CLI), `anyhow`, `base64` (Kitty graphics protocol).

## Architecture

```
src/
├── main.rs          Entry point: parse CLI, ratatui::init, bracketed paste (also disabled from the panic hook), App::run, restore
├── app.rs           App state, modes, key handling, rendering (tree, image panel, footer), undo/redo, image/cine state
├── app_cmd.rs       Command pattern: trait AppCmd, TagEditCmd, MacroCmd (prepared, unused)
├── dicom.rs         DicomData: loading files/directories, skipped files, tree building, value formatting, per-tag stats
├── tree_widget.rs   Generic tree (SlotMap) + navigation + TreeWidgetRenderer
├── tag_edit.rs      Edit popup: VR-dependent input filter/validation, produces a new DataElement (native numeric/AT values)
├── help.rs          Scrollable, wrapping help overlay; tests check it against README.md
├── status.rs        StatusLevel (Debug/Info/Warning/Error) and StatusLine for footer messages
├── theme.rs         Color palette, key-hint/chip helpers, node text syntax coloring (node_spans)
└── kitty_image.rs   Pixel pipeline (decode, modality, VOI/window, color models) and Kitty graphics protocol output
```

### Core Types

- `App<'a>` (`app.rs`): owns `DicomData`, `TreeWidget`, `Mode`, `SortOrder`, `status: StatusLine`, `modified_files: BTreeSet<String>`,
  `undo_stack`/`redo_stack: Vec<Box<dyn AppCmd + Send + Sync>>` and the image state (below).
- `Mode`: `Browse` | `Help(HelpOverlay)` | `Search` | `Edit(Box<TagEdit>)` | `Image`.
- `SortOrder`: `Filename` (key `1`) | `Tag` (`2`) | `TagWithDiffs` (`3`, only tags with differing values) |
  `Study { all_levels }` (`4`, compact by default; `4` again toggles `all_levels`).
- `DicomData` (`dicom.rs`): `root_path`, `root_is_dir` (decided at load), `datasets_by_filename: BTreeMap<String, FileDicomObject<InMemDicomObject>>`,
  `num_values_and_max_length_by_tag` (distinct values / max length per tag), `skipped_files` (with reason).
- `TagElement` = `DataElement<InMemDicomObject, Vec<u8>>`.
- `TagSource { tag, filename }`: links a tree node to its top-level element in a dataset (no path into sequences).
- `TreeWidget` (`tree_widget.rs`): `nodes: SlotMap<Id, TreeNode>`, `root_id`, `selected_id`, `visible_start_id`, `open_nodes: HashSet<Id>`.
  `TreeNode { text, children, parent_id, source }`.
- Image state in `App`: `show_image` (on by default), `shown_image`/`current_frame: Option<ImageKey { file, frame }>`, `shown_image_frames`,
  `decoded_image: Option<DecodedImage>` (cached for re-windowing), `image_status` (error text shown in the panel), `user_window` with its
  `WindowScope` (series or file), `image_view: ImageView` (zoom/pan), `playback: Option<Playback>` and `cine_rate: CineRate`.

### Data Flow

1. `DicomData::new(path, skip_pixel_data)` reads a single file or all files of a directory (non-recursive, sorted); unreadable/non-DICOM
   files are skipped and reported as a warning.
2. `tree_sorted_by_filename()` / `tree_sorted_by_tag(min_diff)` / `tree_sorted_by_study(compact)` each build a **new** `TreeWidget` (node texts
   are preformatted strings). Filename order: file → group (`{:04x}`) → elements, sequences recursively as child nodes. Tag order: group → tag
   header → one element node per file (falls back to filename order for a single single-frame file). Study order: patient (PatientID, else
   PatientName) → study (StudyInstanceUID) → series (SeriesInstanceUID) → file subtree exactly as in filename order; missing values go to
   "Unknown …" buckets sorted last; files by InstanceNumber. Compact layout merges a patient with one study into the study node and a study with
   one series into the series node (labels combined with ` · `); hierarchy nodes start open. Falls back to filename order for a single file.
   At startup the first file node is selected. Switching between orders 1 and 4 (and toggling the layout) keeps selection and open nodes
   inside file subtrees (`FileAnchor`: filename + child index path below the file node); other switches select the root.
3. Edit: `i` → `switch_to_edit_mode`. Editable only in `SortOrder::Filename` and `SortOrder::Study`, not inside sequences, not `SQ` and no binary VRs (`OB`, `OW`, `UN`, …).
   `TagEdit` parses numeric VRs and `AT` into native values (`\`-separated multi-values), text VRs as strings.
4. `State::Updated(elem)` → `TagEditCmd { filename, old_element, new_element }` (no node id) via `execute_cmd` (undo stack, redo stack cleared).
   `TagEditCmd::apply` writes the element (`put_element`), calls `DicomData::recompute_stats_for(tag)` and `App::refresh_nodes_for(source)`
   (updates node texts in place, also in tag order; in study order a change of a `dicom::STUDY_LAYOUT_TAGS` tag rebuilds the tree, keeping
   selection and open nodes), marks the file as modified; the image is reloaded.
5. `w` saves all modified files to their original path; files that fail stay marked as modified.
6. Quit only with `Q`; with unsaved changes the first `Q` warns, a second `Q` in a row discards and quits.
7. Status: `App::debug`/`info`/`warn`/`error` set `StatusLine`; the footer shows the latest non-debug message, debug messages
   (key/navigation traces) only with `-d/--debug`. Cleared on the next key press in browse/image mode.
8. Bracketed paste: `Event::Paste` goes to the search line (first line only) or the edit popup; ignored elsewhere.

### Image Display (`kitty_image.rs`, `App::update_image` / `place_image`)

- Every node that belongs to a file shows that file's image (tag header and patient/study/series nodes → first file); the root shows none. `I` toggles the panel.
- Pipeline: `decode_frame` (uncompressed native pixel data only; BitsStored/HighBit, signed pixels, frame offset) → modality transform
  (rescale slope/intercept, modality LUT) → VOI (window/level from the dataset with VOI LUT function, VOI LUT; min/max fallback) → 8-bit RGB.
  MONOCHROME1 is inverted. Unsupported features are reported as a `note` under the image instead of failing.
- Color models: `Monochrome`, `Palette` (palette color LUTs), `Rgb`, `YbrFull` (incl. 4:2:2); W/L only applies to monochrome.
- Enhanced multi-frame: rescale and VOI attributes are looked up top level → shared → per-frame functional groups.
- Upload: RGB via Kitty graphics protocol in 4096-byte chunks (`KittyImage::upload`). Zoom/pan only re-send the placement with a source
  rectangle (`compute_placement`), no re-upload; W/L changes re-window the cached `DecodedImage` and re-upload. Cell ratio from `window_size()`.
- The image is reloaded only when file or frame changes (`image_action`), after edits/undo/redo and sort changes.
- The placement is hidden while the help overlay or edit popup is open, and restored without re-upload.
- Image mode (`Tab`, only when an image is shown): pan, zoom, W/L, frames, cine; keys see `README.md` / `help.rs`. A user-adjusted window
  is kept for the same series (or the same file without SeriesInstanceUID) and across frames.
- Multi-frame: `,`/`.` step frames (also in browse mode), "Frame n/N" in the panel title.
- Cine: `Space` plays/stops (image mode, multi-frame only), `,`/`.` change the rate (1–60 fps, default 10). `App::run` calls
  `advance_playback` each loop; `cine_tick` computes due frames (overdue frames are skipped) and the poll timeout. Playback stops when
  leaving image mode, opening help or toggling images off.

## Open Tasks / Known Issues

Tracked in `TODO.md`. Work on tasks strictly following the `work-on-task` skill (claim on `main`, one worktree per task, plan approval for larger tasks, squash merge into `main`, push `main` in batches). Add newly found issues there.

## Conventions

- Error handling: `anyhow::Result` at boundaries (loading); otherwise report via `App::error`/`warn`/`info` instead of panicking (see Data Flow 7).
- New user actions: key in `App::handle_key_event` (matching `Mode`) + method on `App` + entry in `help.rs` **and** `README.md` (same section and line; unit tests in `help.rs` fail on drift).
- Data-changing actions are implemented as `AppCmd` so undo/redo works.
- Let chains (`if let ... && let ...`) are already used (edition 2024).
- Unit tests inline in `#[cfg(test)] mod tests` within the respective module. UI is tested headless by rendering into a
  `ratatui::buffer::Buffer` (e.g. `render_footer_text`); image output by writing escape sequences into a `Vec<u8>`.
