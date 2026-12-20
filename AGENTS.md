# dcmtagger – Project Overview for Agents

Terminal UI (TUI) for viewing and editing DICOM tags, written in Rust (edition 2024, toolchain pinned to 1.98 via
`rust-toolchain.toml`, `rust-version` in `Cargo.toml` and the CI toolchain).
Author: Daniel Szymanski. Status: early development (usable, not yet released), active development on `main`.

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
cargo run -- <file.dcm | directory> [-d|--debug]
cargo test
```

- The app is an interactive TUI (ratatui/crossterm) and cannot meaningfully run headless. Do not launch it as an agent; verify behavior through tests.
- Test data: `testdata/test.dcm`, `testdata/test2.dcm` (Git LFS, see `.gitattributes`; CI checks out with `lfs: true`), used by the app tests. `local_testdata/` is gitignored.
  `testdata-compressed/` holds tiny JPEG lossless/12-bit files generated with DCMTK (`generate.sh`, see its README); it is outside
  `testdata/` because the app tests load that directory recursively. RLE and baseline JPEG test data is generated in the tests.
- `kitty_image::frame_timing::per_frame_timing` is `#[ignore]`d; it prints decode/RGB/upload timings for the multi-frame file in `DCMTAGGER_BENCH_FILE` (`cargo test --release frame_timing -- --ignored --nocapture`).
- `dicom::load_timing::directory_load_timing` is `#[ignore]`d; it prints the load time, the build times of sort orders 1–4 and node counts
  (with a rough tree memory estimate) for the directory in `DCMTAGGER_BENCH_DIR` (`cargo test --release load_timing -- --ignored --nocapture`).
  The same command runs `app::load_timing::tree_cache_timing`: background prebuild, switches to cached trees, search per keystroke, sibling
  steps, edits with cached trees, row counts, `E` on the root, `scroll_to_selection`, a full render, toggles and `reset_view` after `E`.
- `app::modifications_tests::modifications_timing` is `#[ignore]`d; it anonymizes all files of `DCMTAGGER_BENCH_DIR` and prints the
  times to open `D`, diff all files in the UI loop, group by tag and filter (`cargo test --release modifications_timing -- --ignored --nocapture`).

## Formatting

`rustfmt.toml`: `max_width = 140`, `fn_call_width = 85`. Long lines are intentional.

## Dependencies (Cargo.toml)

`ratatui 0.30`, `crossterm 0.29`, `ratatui-textarea 0.9` (maintained successor of `tui-textarea`, which stopped at ratatui 0.29), `dicom-* 0.10` (core, object,
encoding, dictionary-std, transfer-syntax-registry), `slotmap` (tree node IDs), `clap` (CLI), `anyhow`, `base64` (Kitty graphics protocol),
`jpeg-decoder 0.3` (JPEG decoding), `dicom-ul 0.10` with `sync-tls` (sync association API for C-STORE/C-ECHO, same dicom stack as above),
`rustls 0.23` (TLS/mTLS, `aws-lc-rs` provider passed explicitly via `builder_with_provider`; the `ring` provider is deprecated since 0.23.48 for
lacking post-quantum key exchange), `serde` + `toml` (receiver config and state file), `toml_edit` (in-place receiver edits that keep comments),
`uuid` (v4, UIDs `2.25.<uuid>` in `uid.rs`), `flate2` (zlib for image uploads, miniz_oxide backend); dev: `jpeg-encoder 0.7` (JPEG test data),
`rcgen 0.14` with `aws_lc_rs` (TLS test certificates generated at test time).

## Architecture

```
src/
├── main.rs          Entry point: parse CLI, load data (progress on stderr), ratatui::init, bracketed paste (also disabled from the panic hook), App::run, restore
├── app.rs           App state, modes, key handling, rendering (tree, image panel, footer), undo/redo, image/cine state
├── app_send_tests.rs Tests of the send integration (child module of app, kept out of app.rs to limit merge conflicts)
├── app_anonymize_tests.rs Tests of the anonymize integration (child module of app)
├── app_middle_image_tests.rs Tests of the image chosen for nodes above the files (child module of app)
├── app_highlight_tests.rs Tests of the highlighting of modified nodes (child module of app)
├── app_modifications_tests.rs Tests of the modifications view integration (`D`, jumps; child module of app)
├── app_grid_tests.rs Tests of the series thumbnail grid (child module of app)
├── app_cmd.rs       Command pattern: trait AppCmd, BatchEditCmd (element changes incl. insert/remove, one undo step, one tree refresh)
├── anonymize_dialog.rs Anonymize popup: target (selection/all), PS3.15 options, pseudonym, date offset, warnings, review list
├── deid.rs          De-identification per PS3.15 Annex E: rule lookup/resolution, recursive cleaner, UidMap, TailFilter, anonymize_files
├── deid_table.rs    Generated from the PS3.15 DocBook XML by tools/gen_deid_table.py (Table E.1-1 rules, E.3.10-1 safe private); do not edit
├── file_open.rs     Opening DICOM files (header only or whole); tolerates file meta UIDs with invalid characters, which dicom-object 0.10 rejects
├── diff.rs          Diff of a file against its saved state (pure): `diff_file` → `FileDiff` (element, meta, tail entries), `group_by_tag`
├── dicom.rs         DicomData: loading files/directories (recursive, parallel, headers only), saving, skipped files, tree building, value formatting, per-tag stats
├── tree_widget.rs   Generic tree (SlotMap) + navigation + TreeWidgetRenderer
├── multi_edit.rs    Multi-edit popup: one tag in many files (same value, start + step, slice position), per-file preview
├── modifications_view.rs Modifications popup (`D`): lazy per-file diffs, rows by file or by tag, filter, detail area, `ViewAction::Jump`
├── modified_marks.rs Nodes to highlight as modified (`modified_nodes`), tree → `ElementPath` (`element_path`)
├── move_files.rs    Move files to another patient/study: target resolution and the element changes (pure, `plan_move`)
├── uid.rs           `new_uid()`: `2.25.<uuid v4 as decimal>`
├── tag_add.rs       Add popup: tag (hex or keyword) and VR of a new element, then the edit popup takes the value
├── tag_search.rs    Fuzzy, case-insensitive keyword search for the multi-edit and `a` (`lookup`: exact keyword, else best usable match + alternatives)
├── tag_keywords.rs  Generated keyword list of dicom-dictionary-std by tools/gen_tag_keywords.py (the crate cannot iterate its entries); do not edit
├── tag_edit.rs      Edit popup: VR-dependent input filter/validation, produces a new DataElement (native numeric/AT values)
├── person_name.rs   PN component fields (Family/Given/Middle/Prefix/Suffix): split/join, filtered typing and paste; used by both edit popups
├── help.rs          Scrollable, wrapping help overlay; tests check it against README.md
├── status.rs        StatusLevel (Debug/Info/Warning/Error) and StatusLine for footer messages
├── theme.rs         Color palette, key-hint/chip helpers, node text syntax coloring (node_spans)
├── receivers.rs     Receiver config (TOML, validation, in-place save via toml_edit), TLS client config, config/state paths, state.toml
├── receiver_form.rs Add/edit receiver form (ratatui-textarea fields, TLS mode, validation) inside the send popup
├── dimse.rs         C-STORE/C-ECHO over dicom-ul, plain or TLS (no UI); in-process test SCP and rcgen test certs under #[cfg(test)]
├── send_popup.rs    Send popup (receiver, scope, progress/results), SendJob/EchoJob background threads, SendState
├── kitty_image.rs   Pixel pipeline (decode, modality, VOI/window, color models), frame cache, Kitty graphics protocol output, grid layout
├── thumbnails.rs    Series thumbnails: LRU cache, background worker (on-demand queue replaced per request, low-priority prefetch queue), uploaded thumbnail ids
└── pixel_codec.rs   Decompression of encapsulated pixel data: frame → fragment mapping, RLE (own decoder), JPEG (jpeg-decoder)
```

### Core Types

- `App<'a>` (`app.rs`): owns `DicomData`, `TreeWidget` (active tree), `tree_cache: HashMap<SortOrder, TreeWidget>` (trees of the inactive
  orders), `tree_needs_rebuild`, `prebuild: Prebuild`, `Mode`, `SortOrder`, `status: StatusLine`, `modified_files: BTreeSet<String>`,
  `undo_stack`/`redo_stack: Vec<Box<dyn AppCmd + Send + Sync>>` and the image state (below).
- `Mode`: `Browse` | `Help(HelpOverlay)` | `Search` | `Edit(Box<TagEdit>)` | `AddElement(Box<TagAdd>)` | `MultiEdit(Box<MultiEdit>)` | `Image` | `Send(Box<SendPopup>)` | `Anonymize(Box<AnonymizeDialog>)` | `Modifications(Box<ModificationsView>)`.
- `SortOrder`: `Filename` (key `1`) | `Tag` (`2`, per series) | `TagWithDiffs` (`3`, per series, only tags with values differing within the series) |
  `Study { all_levels }` (`4`, compact by default; `4` again toggles `all_levels`). `SortOrder::build_tree` builds the tree of an order.
- `DicomData` (`dicom.rs`): `root_path`, `root_is_dir` (decided at load), `datasets_by_filename: BTreeMap<String, Arc<FileDicomObject<InMemDicomObject>>>`
  (headers only, i.e. all elements before PixelData), `file_stamps` (mtime + size per file at load/last save), `skipped_files` (with reason),
  `tail_filters` (anonymized files: `deid::TailFilter` applied by `with_pixel_data_of` to the elements after PixelData read from disk).
  `Clone` is cheap (shared headers, `dicom_obj_for_source_mut` copies a header on write via `Arc::make_mut`); used as snapshot for the prebuild.
  Tag statistics (distinct values / max length per tag) are not stored; they are computed per series while building the tag order.
- File key: the path relative to `root_path` with `/` separators (`lung-ct/IM0001`; the bare file name for a flat directory or a single-file
  input). Used by `datasets_by_filename`, `TagSource.filename`, `ElementChange.filename`, `ImageKey.file` and `modified_files`; the file path is
  `DicomData::file_path(key)` (`root_path.join(key)`, or `root_path` for a single file).
- `TagElement` = `DataElement<InMemDicomObject, Vec<u8>>`.
- `TagSource { tag, filename: Arc<str> }`: links a tree node to its element (its own tag, also inside sequences; no path).
- `ElementPath { filename, parents: Vec<SeqStep { tag, item }>, tag }` (`dicom.rs`): an element inside sequence items, derived from the
  tree by `App::element_path` (ancestors with a source are sequences, an "Item n" node gives the item index, else item 0) and
  checked with `DicomData::element_at`. `read_seq` adds "Item n" nodes if a sequence has several items or its only item is empty.
- `TreeWidget` (`tree_widget.rs`): `nodes: SlotMap<Id, TreeNode>`, `root_id`, `selected_id`, `visible_start_id`, a private open set,
  per-node visible row counts `rows` (1 + rows of the children if open; computed once in `mark_initial_state`, updated incrementally by
  `set_open`, so render, `scroll_to_selection`, `visible_index`/`visible_count`/`last_visible` never walk all visible nodes; `visible_nodes`
  is test-only), `initial_open`/`initial_rows` (state after building, restored by `reset_view` only if the open set changed),
  `file_nodes` (file key → file node, set via `set_file`) and a lazy `search_index`. `TreeNode { text, children, parent_id, source, file, sibling_index }`; `file: Option<Arc<str>>` marks the node a file subtree
  starts at (the root for a single file). File nodes are identified only by this marker, never by their text. `sibling_index` is the position
  in the parent's `children` (O(1) sibling navigation and index paths); children are only ever appended while building, trees are never
  restructured afterwards. Change node texts only via `set_text` (drops the search index)
  and the open state only via `set_open` (or `open`/`close`/`toggle`/`expand_recursive`/`collapse_recursive`).
- Search index: all lowercased node texts in pre-order (ignoring open state), each followed by `\0`, in one `String` with start offsets;
  `find_text(query, start, dir)` is a single `find`/`rfind` after/before the start node (no wrap-around, as the former tree walk). Built
  lazily on the first search (or by the prebuild), dropped by `add_child`/`set_text`.
- Image state in `App`: `show_image` (on by default), `shown_image`/`current_frame: Option<ImageKey { file, frame }>`, `shown_image_frames`,
  `image_dataset: Option<ImageDataset { file, dataset, frames: FrameCache }>` (whole dataset of the shown file, read lazily), `decoded_image: Option<DecodedImage>` (cached for re-windowing),
  `image_status` (error text shown in the panel), `hide_overlays`, `user_window` with its
  `WindowScope` (series or file), `image_view: ImageView` (zoom/pan), `playback: Option<Playback>` and `cine_rate: CineRate`;
  for the thumbnail grid `grid: GridView` (cursor, debounce start, last `GridLayout`) and `thumbs: Thumbnails` (cache, worker, uploads).

### Data Flow

1. `main` calls `DicomData::load(path, progress)` before `ratatui::init` (`Loading n/N files…` on stderr if it is a terminal) and passes the
   result to `App::new(param, dicom_data)`. A directory is walked recursively (`walk_dir`: entries sorted per directory, symlinked directories
   not followed, symlinked files loaded; hidden entries and `DICOMDIR` ignored silently; non-UTF-8 names reported once without descending),
   then the headers are read in parallel (`std::thread::scope`, `read_until(PIXEL_DATA)`). Unreadable/non-DICOM files are skipped and
   reported (relative path) as a warning.
2. `tree_sorted_by_filename()` / `tree_sorted_by_tag(min_diff)` / `tree_sorted_by_study(compact)` each build a **new** `TreeWidget` (node texts
   are preformatted strings). Filename order: directory tree (directories first, then files, each sorted by
   name; dir text `name/ (N files)` with N counted recursively; chains of directories with exactly one subdirectory and no files merged into
   one node like `a/b/c/ (200 files)`; directories start closed) → file (base name) → group (`{:04x}`) → elements, sequences recursively as
   child nodes; flat directories have the files directly below the root, a single file is the root itself. Tag order: the series hierarchy of
   the compact study order (always compact), below each series group → tag header → one element node per file of the series labeled with its
   key, files by key; distinct values / field width and the diffs filter of order 3 are computed per series, series without differing tags are
   omitted in order 3. A single series (whole data set) has no hierarchy nodes; falls back to filename order for a single single-frame file. Study order: patient (PatientID, else
   PatientName) → study (StudyInstanceUID) → series (SeriesInstanceUID) → file subtree exactly as in filename order; missing values go to
   "Unknown …" buckets sorted last; files by InstanceNumber. Compact layout merges a patient with one study into the study node and a study with
   one series into the series node (labels combined with ` · `); hierarchy nodes start closed (only the root open; in orders 2/3 they start open). Falls back to filename order for a single file.
   At startup only the root is open and its first child is selected (its image is that of the first file below). Switching between orders 1 and 4 (and toggling the layout) keeps selection and open nodes
   inside file subtrees (`FileAnchor`: filename + child index path below the file node); other switches select the root.
   Tree cache (`App::activate_tree`): a switch takes the cached tree of the order (else builds it) and resets it to the view of a fresh build
   (`reset_view`) before the state transfer above, so switches behave as before without rebuilding; the previous tree goes into the cache
   unless `tree_needs_rebuild`. Pressing the key of the active order only resets the view (rebuilds if `tree_needs_rebuild`).
   Background prebuild (`Prebuild`): `App::run` enables it after the first draw and builds all missing orders (with search index) in a
   thread from a `DicomData` clone; `run` polls the channel each loop (`receive_prebuilt_trees`). Every data change increments the shared
   `generation`; results of an older generation, of the active order or of an already cached order are dropped, an outdated build stops
   before its next tree. Missing orders are requested again after invalidations. Large trees are freed in a background thread.
3. Edit: `i` → `App::edit_selection` (all sort orders): an element node → `switch_to_edit_mode`, a node without an element outside
   sequences (tag header, file, group, directory, hierarchy node, root) → `open_multi_edit` (item 10), an "Item n" node warns. Elements inside sequence items are editable; not `SQ`, no pixel data (group 7FE0) and binary values only up to 4096 bytes (`tag_edit::editability`); string VRs are validated per PS3.5 6.2.
   The target is kept in `App::edit_target` (`EditTarget { path, adding, scopes }`). For a top-level element with a VR the multi-edit
   accepts, `scopes` holds `Scope::ThisFile` + `App::element_scopes` (Series / Study / Subtree) after `multi_edit::unique_scopes`; with more
   than one, `TagEdit::with_scopes` shows a Scope row (Tab/BackTab cycle Scope ↔ value, PN: Scope → components → Scope; on the row
   ←/→/h/l/Space return `State::ChangeScope(index, typed value)`, multi-line values refused). `App::widen_edit` opens the multi-edit
   (`MultiEdit::continuing_edit`: that scope, typed value, focus on the value) and keeps `edit_target`; choosing `This file` there returns
   `multi_edit::State::ThisFile(value)` and `App::narrow_edit` reopens the editor with it (`TagEdit::with_value`). Every element change goes through `App::apply_element_op(filename, parents, ElementOp, label)`:
   `dicom::changed_top_level` applies `Put`/`Remove`/`PushItem`/`RemoveItem` inside the item on a copy of the top-level element, the result
   is one `BatchEditCmd` replacing (or inserting/removing) the whole top-level element. `a` (`add_at_selection`): on a sequence appends an
   empty item, else opens `Mode::AddElement` for the dataset or item containing the selection (SQ added empty, other VRs open the editor
   with an empty value, `TagEdit::adding`); the new node is selected. `d` (`delete_selected`) removes the element or item (refuses top-level
   SOP Class/Instance UID and groups 0002/7FE0) and selects a neighbor. `DicomData::refresh_nodes_for` returns `false` if the nodes below
   a sequence no longer match its items; then the active tree is rebuilt (`rebuild_keeping_state` / `rebuild_tag_tree`) and cached trees are dropped.
   `TagEdit` parses numeric VRs and `AT` into native values (`\`-separated multi-values), text VRs as strings.
   PN values are edited in five `person_name::PersonNameFields` (Tab/Shift+Tab/↑/↓ switch; `^`, `=`, `\` are not typed; a pasted
   `A^B^…` in the family field fills all fields), joined with `^` without trailing empty components and validated like typed PN text.
   Values with `\` (VM > 1), `=` (ideographic/phonetic groups), control characters or more than 5 components stay one raw text field
   (`raw_person_name` holds the reason shown in the VR hint).
4. `State::Updated(elem)` → `BatchEditCmd::single(filename, old, new)` (no node id) via `execute_cmd` (undo stack, redo stack cleared).
   All data changes go through `BatchEditCmd` (see "Batch edits" below): it writes the elements, marks the files as modified, calls
   `App::refresh_image_dataset` per file and then `App::refresh_after_batch(sources, structural)` once
   (updates node texts in place, in tag order each affected tag header and its element nodes once from the statistics of their series; in study
   order a change of a `dicom::STUDY_LAYOUT_TAGS` tag rebuilds the tree, keeping selection and open nodes (nodes above the files via `HierarchyKey`: patient/study/series UID in order 4, captured before
   the data changes; `BatchEditCmd` keeps the screen row of the selection); in tag order it rebuilds the tree,
   keeping open nodes by index path and the selection by its source); the image is reloaded. An in-place refresh of the active
   tag-sorted tree sets `tree_needs_rebuild` (its nodes may differ from a fresh build). Cached trees: filename tree refreshed in place, study
   trees refreshed in place unless a layout tag changed (then dropped), tag-sorted trees always dropped; dropped orders are prebuilt again.
   A structural change (an element inserted or removed) drops all cached trees and rebuilds the active tree once with its state restored.
   In file subtrees the refresh only walks the subtree of the file (`TreeWidget::file_node`).
5. `w` saves all modified files via `DicomData::save_file(key)`: canonicalizes the path (writes through symlinks), refuses with
   "changed on disk since loading" if mtime or size differ from `file_stamps`, builds the file with `full_dataset` (header from memory,
   PixelData and following elements from disk), writes `.<name>.dcmtagger-tmp` next to it, copies the permissions and renames it over the
   original. Files that fail stay marked as modified.
   Modified nodes: `update_modified` (called per changed file by `BatchEditCmd`) stores in `modified_tags` the top-level tags that differ
   from `saved_states` (`dicom::differing_tags`, removed and inserted elements included) and bumps `modification_generation`; save and
   undo back to the saved state clear them. Before drawing the tree, `App::update_highlighted_nodes` recomputes
   `modified_marks::modified_nodes` only if the active tree's `highlight_stamp` differs from the generation (a new or rebuilt tree has
   none); the set is stored in the `TreeWidget` and drawn with `TreeWidgetRenderer::highlighted_style` (`theme::modified`, yellow text).
   Marked: file nodes of modified files, top-level element nodes of modified tags, nodes inside them whose element differs from the
   saved one (or items added since), and all ancestors. With file nodes (orders 1/4) only the subtrees of modified files are walked;
   tag-sorted trees are walked from the root, skipping the element nodes of tag headers whose tag is not modified in any file
   (~4 ms with all ~1000 files of a 187k-node tree modified).
6. Quit only with `Q`; with unsaved changes the first `Q` warns, a second `Q` in a row discards and quits.
7. Status: `App::debug`/`info`/`warn`/`error` set `StatusLine`; the footer shows the latest non-debug message, debug messages
   (key/navigation traces) only with `-d/--debug`. Cleared on the next key press in browse/image mode.
8. Bracketed paste: `Event::Paste` goes to the search line (first line only), the edit popup or the focused multi-edit field (first line);
   ignored elsewhere.
9. Send: `s` opens `Mode::Send`; receivers come from `receivers::load` (path from `ConfigPaths::from_env`, set in `main.rs` via
   `App::with_config_paths`; tests pass explicit temp paths), the last used receiver from `state.toml`. Scopes: selected file, selected node
   (`TreeWidget::files_below`), modified, all. `Enter` starts a `SendJob` on a `DicomData` clone (edits in memory are sent,
   `full_dataset_checked` refuses files changed on disk); `App::run` polls it via `receive_send_events`. While sending, the title shows a
   chip, `w` is blocked and `Q` needs a second press. `a`/`e`/`d d` in the popup add/edit/delete a receiver (`ReceiverForm`);
   `receivers::save_receiver` edits only that `[[receiver]]` table with `toml_edit` and writes atomically; if saving fails the popup's
   list is kept in `SendState` for the session. TLS/mTLS: `Receiver::tls_client_config` (CA file required, `~` and config-relative
   paths) is built at the start of each job/echo; `dimse` branches between `establish` and `establish_tls`.
10. Multi-edit: from the editor's Scope row (item 3) for a top-level element: its tag/VR, scopes This file / Series / Study / Subtree (files
    below the parent of the file node), identical file sets offered once. `i` on a node without an element → `App::open_multi_edit`: on a tag header (orders 2/3): its series (`DicomData::series_files`,
    so files without the tag are included). On any other node: the files below it (`multi_edit::file_keys_under`, in tag order expanded to
    whole series via `series_files_of`) and the tag is typed in (`resolve_tag`: hex or keyword, VR from the dictionary or an existing element).
    Elements inside sequences, `SQ` and binary VRs are refused. `multi_edit::compute_preview` (pure) builds one row per file from the values
    before the edit: same value, sequence (start + i × step; integer VRs need integer start/step, decimals via `format_decimal`, text VRs
    substitute `{n}`; ordered by InstanceNumber, tree order or slice position) or slice position (IPP · (row × col) of IOP, DS/FL/FD only,
    single-valued). Multi-valued numeric targets (e.g. ImagePositionPatient) get the sequence per value: start/step `\`-separated with equal
    counts (else a popup error), prefilled with the first file's value in order and zeros (`prefill_multi_valued_sequence`). PN targets use
    `Field::NamePart(0..5)` instead of `Field::Value` (`sync_person_name`; raw fallback as in the edit popup); `{n}` works in any component.
    Keys: `j`/`k` scroll and `h`/`l` change the choice on non-text fields, Ctrl+n/p scroll everywhere.
    Values go through `tag_edit::build_value` and `check_in_dataset` (character set of each file); rows are Changed / Added /
    Unchanged / Missing (adding off) / Error. Enter applies only without errors and with at least one change, as one `BatchEditCmd` of
    the changed and added files.
11. Move: `x` → `App::mark_for_move` stores `move_mark` (file keys below the selected node, sort orders 1 and 4, directories only; the same
    files again unmark, `Esc` clears; title chip `✂ N files marked`). `p` / `P` → `App::move_marked(kind, confirmed)`: the target files are
    the files below the selected node minus the marked ones; `move_files::resolve_target` requires one study (`p`) or one patient (`P`,
    `dicom::patient_key`) and picks the reference file (first in study order); `move_files::plan_move` copies `PATIENT_MODULE_TAGS` (and
    `STUDY_MODULE_TAGS` for `p`) from the reference (missing there → removed), generates StudyInstanceUIDs for partly moved studies (`P`)
    and SeriesInstanceUIDs for partly moved series (UID generator passed in, `uid::new_uid` in the app), copies SpecificCharacterSet for
    non-ASCII values if the destination has the default one (refuses other differing charsets) and skips unchanged elements. The first press
    only warns (`move_confirmation_pending`, taken on every key like the quit confirmation), the second executes one `BatchEditCmd`.
    Visual selection (`App::visual: VisualSelection`, node ids, cleared whenever the active tree is replaced): `v` toggles the selected
    node, `V` starts/ends a block (anchor id; range = visible rows between anchor and cursor, nodes inside file subtrees skipped). `x` with
    a selection or block marks the union of `files_below` of the selected nodes and clears the selection. `Esc` clears block → selection →
    move mark, one per press. The renderer highlights selected rows (`theme::visual_selection`) via `TreeWidgetRenderer::marked`.
12. Anonymize: `A` → `App::open_anonymize_dialog` (target: `files_under(selected)`, `a` toggles all files). Enter →
    `deid::anonymize_files` (sequential; ~0.5 s for 11k headers in release) builds one `BatchEditCmd` of top-level element changes
    (sequences replaced as whole cleaned elements) plus one `FileChange` per file (file meta with MediaStorageSOPInstanceUID = new
    SOPInstanceUID and AE titles/private information dropped, and the tail filter). Rules come from `deid_table` (regenerate with
    `python3 -I tools/gen_deid_table.py part15.xml > src/deid_table.rs` from a downloaded PS3.15 DocBook XML, review the diff).
    Resolution: enabled option columns override the basic column (K before C); composites X/Z → Z, Z/D, X/D, X/Z/D → D,
    X/Z/U* → U; C means date shift (Modified Dates), safe-private check (Retain Safe Private) or keep + review list (others).
    Private elements are removed unless retained as safe (creator kept with its block); unsafe private sequences are kept only
    if something survives cleaning. `App::deid_uids` maps UIDs for the whole session. Group 7FE0 is never touched.
13. Modifications: `D` → `App::open_modifications` (info only without modified files) opens `Mode::Modifications` with a
    `ModificationsView` of the `modified_files`. Each file's `FileDiff` comes from `app::file_diff` (`saved_states` vs current
    header, `diff::diff_file`: merge walk over the tag-sorted elements with `same_element`, recursion into sequences with equal item
    counts, else one whole-sequence entry; meta fields as strings; the tail filter only as a flag; values are display texts, large
    binary values a preview with their size). Diffs are lazy: rows of expanded files and visible file rows compute theirs,
    `App::run` calls `advance_modifications` (5 ms per loop, `poll_timeout` is zero meanwhile), the tag grouping (`t`,
    `diff::group_by_tag`) and the filter (`/`) compute all. Closing keeps the view in `App::modifications_view` with the
    `modification_generation`; `D` reopens it while that is unchanged, saving drops it. `Enter` on a change returns
    `ViewAction::Jump(JumpTarget)` → `App::jump_to_change`: with file nodes (orders 1/4) the element is searched in the file subtree
    (`modified_marks::element_path`), a removed one selects its "Item n"/sequence node or the file node; in tag orders the top-level
    element node of the file, a removed one the tag header of its series, else a node of the file with a warning. `select_node`
    opens all ancestors. Reverting single changes from the view is not implemented.

### Batch edits (`app_cmd.rs`, shared by multi-edit, move series and anonymization)

- `ElementChange { filename, tag, old: Option<TagElement>, new: Option<TagElement> }`: one top-level element of one file; `None` means
  absent, so `Some → Some` replaces, `None → Some` inserts and `Some → None` removes (`is_structural` for the latter two).
- `FileChange { filename, old_meta, new_meta, old_tail_filter, new_tail_filter }`: file meta group and tail filter of one file
  (`BatchEditCmd::with_file_changes`, used by anonymization; applied via `DicomData::set_file_state`).
- `BatchEditCmd { label, changes: Vec<ElementChange>, select_file, file_changes }` (`new(label, changes)`, `single(filename, old, new)` for one replacement,
  `with_selection(file)`: if the selection was outside the file subtrees, select the parent of that file's node afterwards) is the
  only data-changing command: `execute` applies `new` in order, `undo` applies `old` in reverse (`put_element` / `remove_element`), both update
  `modified_files` (a file is modified only while it differs from its state at load/last save, kept in `App::saved_states` and
  compared with `dicom::differing_tags` / `same_element`, which ignore string padding and work around `Length::Undefined != Length::Undefined`, plus the meta and `diff::same_tail`), refresh the cached image dataset, call `App::refresh_after_batch` once and set one status message
  (`Update: applied <label>` / `Undo: reverted <label>`). Build the changes with the real old elements and skip files whose value would not
  change, so undo restores exactly and untouched files are not marked modified.
- `App::refresh_after_batch(sources: &[TagSource], structural)`: bumps the prebuild generation once, refreshes or drops the cached trees,
  refreshes the active tree in place or rebuilds it once (state restored), restarts the prebuild once. `DicomData::refresh_nodes_for(tree,
  sources, tag_sorted)` refreshes each tag header only once.

### Image Display (`kitty_image.rs`, `App::update_image` / `place_image`)

- Pixel data is not kept in memory: `App::load_image_dataset` reads the whole file (`DicomData::full_dataset`) when another file's image is
  shown and keeps it in `image_dataset` for frame steps and cine; read errors are shown in the image panel. After an edit, undo or redo of
  that file `App::refresh_image_dataset` merges the edited header with the cached pixel data (no disk read) and clears the frame cache.
- Pixel access goes through `PixelSource { dataset, transfer_syntax, cache }` (`PixelSource::file`; tests use `PixelSource::native`).
- Every node that belongs to a file shows frame 0 of that file's image; the root shows none. `I` toggles the panel. For a node above
  the files (directory, patient/study/series, tag header) `App::node_preview` groups the files below it in tree order
  (`files_in_order_below`) into series (`DicomData::series_summaries`: patient/study/series bucket as in study order, per study by
  SeriesNumber; in tag order each group is widened to its whole series via `same_series_keys`). One series → `Preview::Single` with the
  middle file (upper middle for even counts) ordered by InstanceNumber if all files have one, else slice position, else tree order
  (`DicomData::middle_file`), or the middle frame of a single file (`series_image`). Several series → `Preview::Grid(GridTarget)` with
  one `GridSeries` per series (middle image, `None` without Rows/Columns/BitsAllocated in the header, label
  `#SeriesNumber Modality Description · n img`, files). `App::selected_preview` caches the preview of the selected node keyed by
  `TreeWidget::serial`, node id and prebuild generation; `selected_image` / `selected_grid` / `shown_grid` read it.
- Thumbnail grid: while a grid is selected `update_image` leaves the main image alone (its placement is hidden, not deleted, so
  returning needs no reload) and calls `update_grid`: a new grid (tree serial + node) resets the cursor and starts the 150 ms debounce
  (`GridView::debounce`, zero in tests); afterwards the missing thumbnails (current page first) are requested from
  `Thumbnails` (skipped if already requested in the same epoch). `ThumbnailWorker` (2 threads, started lazily; `synchronous()` in tests)
  replaces its queue per request, works on a `DicomData` snapshot (re-cloned only for a new prebuild generation) and per job reads the
  file (`full_dataset`, files above 256 MiB fail with a placeholder text), decodes with the dataset window and the current overlay
  setting and downscales to at most 256 px (`kitty_image::thumbnail`). `App::run` polls `thumbs.receive()`; results of an older
  `epoch` are dropped. `ThumbnailCache` keeps results (also errors) with LRU eviction beyond 64 MiB. `refresh_after_batch` invalidates
  the thumbnails of the changed files, the overlay toggle all of them (both bump the epoch and delete the uploads).
  Prefetch: `App::run` sets `thumbs.prefetch_enabled` after the first draw; each loop `App::prefetch_thumbnails` queues, once per
  epoch and prebuild generation (so again after edits and the overlay toggle), the grid image (`series_thumbnail`) of every series of the
  data set (`series_below(root)`, whole series in the tree order of the active sort order; nothing for a single series; keys already
  available skipped) as `ThumbnailWorker::prefetch`. Workers take prefetch jobs only while the on-demand queue is empty; requests and
  `cancel` leave the prefetch queue alone; keys already taken in the epoch (`started`) are not prefetched again. The prefetch queue gets
  the free room of the cache in bytes and stops once its thumbnails used it; `Thumbnails::receive` inserts prefetched results only
  without eviction (`insert_if_room`, else the prefetch queue is cleared until the next epoch). Prefetched thumbnails are uploaded only
  when a grid shows them. While images are off (`I`) the prefetch queue is dropped and queued again when they are back on. Keys of
  grids on directories holding part of a series (order 1) can differ from the whole-series key and are then read on demand.
  `kitty_image::grid_layout` picks the column count giving the largest thumbnails (cells at least 8 x 4 incl. a label row and a column
  gap, at most 128 cells); if the series do not fit, a page holds one cell less and the last cell shows "+N more". `render_grid` draws
  labels and placeholders ("…" pending, "no image", error text), `place_grid` uploads each thumbnail once (`UploadedThumbs`: ids from
  1000, placement id 1, at most 128 uploaded, LRU entries not used in the current draw are deleted with `a=d,d=I`) and places the page in
  one write; placements not drawn again are hidden (`a=d,d=i`). The thumbnails are deleted on exit. Image mode on a grid: `h/j/k/l` and
  arrows move the cursor (label highlighted), PageUp/PageDown change the page, `Enter` selects the series node (`series_node`: the
  highest node below the grid node holding only that series, else the file node of its middle image) and image mode continues on it;
  other image keys show a hint.
- Transfer syntaxes: native, Encapsulated Uncompressed, RLE Lossless, JPEG Baseline/Extended (8-bit only)/Lossless/Lossless SV1. Others
  report "Image not supported: <name> (<uid>)". `pixel_codec` maps frames to fragments (Extended Offset Table → Basic Offset Table → 1:1 →
  single frame → JPEG SOI split) and returns interleaved full-resolution samples, so 4:2:2 expansion and planar reordering only apply to
  native data; lossy JPEG color frames come back as RGB. Decoded frames are cached in `FrameCache` (4 GiB budget, no eviction). Saving
  writes the fragments unchanged.
- Pipeline: `decode_frame` (BitsStored/HighBit, signed pixels, frame offset) → modality transform
  (rescale slope/intercept, modality LUT) → VOI (window/level from the dataset with VOI LUT function, VOI LUT; min/max fallback) → 8-bit RGB.
  MONOCHROME1 is inverted. Unsupported features are reported as a `note` under the image instead of failing.
- Color models: `Monochrome`, `Palette` (palette color LUTs), `Rgb`, `YbrFull` (incl. 4:2:2); W/L only applies to monochrome.
- Overlays (PS3.3 C.9.2, groups 6000–601E): `frame_overlays` collects the set pixels of each group for the decoded frame
  (`DecodedImage::overlays`, image pixel indices, clipped at OverlayOrigin); `to_rgb_with(overlays)` paints them over the windowed
  RGB (color per group), so re-windowing and cine downscaling keep them. Multi-frame overlays follow ImageFrameOrigin /
  NumberOfFramesInOverlay; without both, a single overlay frame applies to every image frame. Embedded overlays (retired, bit
  outside the stored bits) only for native monochrome data. Invalid planes are skipped with a `note`. `o` toggles them
  (`App::hide_overlays`, re-upload via `reupload_image`); the panel title shows "overlay" / "overlay off".
- Enhanced multi-frame: rescale and VOI attributes are looked up top level → shared → per-frame functional groups.
- Upload: RGB via Kitty graphics protocol in 4096-byte chunks (`KittyImage::upload`), built in the reused `UploadBuffers` and written with a
  single `write_all`. `--image-transport auto|direct|zlib` (`ImageTransport`, default `auto` = zlib): zlib level 1 (`o=z`) for images of at
  least 16 KiB raw. Zoom/pan only re-send the placement with a source rectangle (`compute_placement`), no re-upload; W/L changes re-window
  the cached `DecodedImage` and re-upload. Cell ratio and cell pixel size from `window_size()`.
- The image is reloaded only when file or frame changes (`image_action`), after edits/undo/redo and sort changes.
- The placement (and the thumbnail placements) is hidden while `App::image_covered_by_overlay` (help overlay, edit popup, multi-edit, modifications overview,
  send or anonymize popup), and restored without re-upload. New popup modes only need to be added there.
- Image mode (`Tab`, only when an image or a grid is shown): pan, zoom, W/L, frames, cine; keys see `README.md` / `help.rs`. A user-adjusted window
  is kept for the same series (or the same file without SeriesInstanceUID) and across frames.
- Multi-frame: `,`/`.` step frames (also in browse mode), "Frame n/N" in the panel title.
- Cine: `Space` plays/stops (image mode, multi-frame only), `,`/`.` change the rate (1–60 fps, default 10). `App::run` calls
  `advance_playback` each loop; `cine_tick` computes due frames (overdue frames are skipped) and the poll timeout. Playback stops when
  leaving image mode, opening help or toggling images off.
- Cine upload: during playback frames are downscaled (`downscale_rgb`, box filter) to the panel's pixel size times zoom (needs the
  terminal's pixel size). `KittyImage` keeps the logical (source) size for placements and scales the source rect to the uploaded size
  (`scale_source_rect`); `update_image` re-uploads at full resolution once playback stops. `FpsMeter` measures the achieved rate, shown in
  the title when below 90 % of the target; with `-d` the title also shows it always plus the last `UploadStats` (size, prepare + write ms).

## Open Tasks / Known Issues

Tracked in `TODO.md`. Work on tasks strictly following the `work-on-task` skill (claim on `main`, one worktree per task, plan approval for larger tasks, squash merge into `main`, push `main` in batches). Add newly found issues there.

## Conventions

- Error handling: `anyhow::Result` at boundaries (loading); otherwise report via `App::error`/`warn`/`info` instead of panicking (see Data Flow 7).
- New user actions: key in `App::handle_key_event` (matching `Mode`) + method on `App` + entry in `help.rs` **and** `README.md` (same section and line; unit tests in `help.rs` fail on drift).
- Data-changing actions are implemented as `AppCmd` so undo/redo works; element changes always use `BatchEditCmd` (one undo step, one refresh).
- Let chains (`if let ... && let ...`) are already used (edition 2024).
- Unit tests inline in `#[cfg(test)] mod tests` within the respective module. UI is tested headless by rendering into a
  `ratatui::buffer::Buffer` (e.g. `render_footer_text`); image output by writing escape sequences into a `Vec<u8>`.
