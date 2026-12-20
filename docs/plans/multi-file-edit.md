# Multi-file edit (batch tag edit across a series or subtree)

Goal: one popup sets a top-level tag in many files at once, applied as a single undoable command. Example: set Slice Location for a whole series from a start value plus a step. The popup can use the same value for every file, a start+step sequence, or a value taken from each file's geometry. It shows a per-file preview before applying. It can add the tag to files that lack it. It turns the prepared `MacroCmd` (`app_cmd.rs`) into the batch command, with one batched tree refresh per apply/undo/redo instead of one refresh per file. Later batch features (move series, anonymization) build on the same infrastructure.

## Current state

- `app_cmd.rs`: `trait AppCmd { execute, undo }`. `MacroCmd<Cmd: AppCmd> { cmds }` is generic, `#[allow(dead_code)]`, constructor `_new`. Its execute runs every command in order and its undo runs them in reverse. `TagEditCmd { filename, old_element: TagElement, new_element: TagElement }`; `TagEditCmd::apply` does `put_element` → `App::refresh_image_dataset` → `App::refresh_nodes_for(source)` → `modified_files.insert` → `App::info`. It cannot represent "element did not exist" (no remove on undo).
- `app.rs:App::refresh_nodes_for` increments `prebuild.generation`, calls `refresh_cached_trees` and `refresh_active_tree`, then `start_prebuild`. For a `dicom::STUDY_LAYOUT_TAGS` tag (includes `INSTANCE_NUMBER`, `SERIES_NUMBER`, …), the active study tree is fully rebuilt and the active tag tree goes through `rebuild_tag_tree`. A `MacroCmd` of N `TagEditCmd`s would therefore rebuild the tree N times and bump the generation N times. This must be batched.
- `dicom.rs:DicomData::refresh_nodes_for` only updates texts of existing nodes. It never adds or removes nodes, because trees are append-only (`tree_widget.rs`, `sibling_index`). In tag order it calls `refresh_tag_header` once per matching node, which costs O(files) each, so N files in one series cost O(N²).
- `app.rs:App::handle_key_event` / `switch_to_edit_mode`: `i` works only in orders 1/4 (`has_file_subtrees`), not inside sequences (`has_ancestor_with_source`), and not for `SQ` or binary VRs (`is_editable_vr` → `tag_edit::is_binary_vr`). The `Mode::Edit` result builds the `TagEditCmd` in `handle_key_event`.
- `tag_edit.rs`: `edit_mode_for_vr`, `build_value(vr, lines) -> Result<PrimitiveValue, String>` (range and format checks, native numeric/AT values) and `validate_is` / `validate_ds` (`IS_MAX_LEN` = 12, `DS_MAX_LEN` = 16) are private and reusable. The `TagEdit::render` popup layout and `theme::chip` / `key_hints` are the style reference.
- `dicom.rs:group_by_patient` defines the series grouping and in-series order: by `SeriesInstanceUID`, then InstanceNumber, then filename, with missing InstanceNumber last. `tree_sorted_by_tag` re-sorts series files **by filename**. In orders 2/3 a tag header node has no source; its children are one element node per file (`TagSource`). Files without the tag do not appear there.
- `tree_widget.rs`: `file_node(key)` is O(1), `file_node_of(id)`, `first_file_node` (pre-order walk that stops at file markers), `nearest_source`.
- `App::image_covered_by_overlay` (Help/Edit), `App::render` (overlay match), `handle_paste` and `render_footer` all match on `Mode`.
- Help/README must match line for line (tests in `help.rs`).
- `App` implements `Default`. App tests can build it from synthetic `DicomData`, but the `dicom.rs` test helpers `dicom_data_from` / `dir_data_from` are private to `dicom::tests`.

## Design

### UX
- Key **`m`** in browse mode (all sort orders) opens the multi-edit popup. Footer: the browse hint `("i", "edit")` becomes `("i/m", "edit/multi")`.
- Help/README "Global": `m - Edit a tag in several files at once (series of the selected file or files under the selected node)`. New section "Multi-edit:" placed after "Edit:" (same section and line in both files).
- **Target tag and file set**, derived from the selected node:
  1. Top-level element node (orders 1–4): tag and VR come from that element. The scope is **Series** of its file by default. `Tab` on the Scope field cycles **Series → Study → Subtree** (Subtree = files under the nearest hierarchy/directory node above the file, i.e. the parent of the file node).
  2. Tag header node (orders 2/3): tag and VR come from the first child element. The scope is the series of that header (taken from the data, so files lacking the tag are included).
  3. Hierarchy node (series/study/patient in order 4, directory in order 1, root): the scope is the files under the node in tree order. The tag field starts empty and the user types it: `gggg,eeee`, `(gggg,eeee)` or a dictionary keyword such as `SliceLocation`, resolved via `StandardDataDictionary`. The VR comes from the dictionary (`VirtualVr` → concrete VR; `xs`/`ox` resolve to `US`/`OW` and are therefore rejected as ambiguous or binary).
  - Elements inside sequences, `SQ` and binary VRs are refused with a warning, exactly as for `i`.
- **Popup** (`Mode::MultiEdit(Box<MultiEdit>)`, about 80% width and 70% height). Fields, moved between with `Tab`/`Shift+Tab`:
  - Tag (read-only unless case 3), Name, VR
  - Scope (choice; only case 1)
  - Mode (choice, `←/→`): **Same value** | **Sequence** (start + step) | **Slice position** (only offered for numeric VRs with VM 1)
  - Value (Same value), or Start and Step (Sequence)
  - Order (choice, Sequence only): **InstanceNumber** (default, same key as `group_by_patient`) | **Tree order** | **Slice position**
  - Add missing (toggle with `Space`, default on when the VR is known)
  - Preview below: one row per target file `key  old → new`, with markers `+` (added), `=` (unchanged, skipped), `✗ <error>` (skipped). Header line: `N files · C changed · A added · S skipped`. `↑/↓/PageUp/PageDown` scroll the preview (text fields are single-line, so these keys are free).
  - `Enter` applies when there is at least one change and no errors. Rows with errors block apply with a message, so a sequence is never silently partial. `Esc` cancels. Bottom hints: `enter apply · tab field · esc cancel`.
- The preview is recomputed on every field change. This is a pure function over at most a few thousand datasets and is cheap.

### Value generation (pure, `multi_edit.rs`)
- For each file (in the chosen order, index `i`) produce a value **string**, then `tag_edit::build_value(vr, &[s])`. All VR validation and range checks are reused, and errors become per-row errors.
- Same value: the text as typed (multi-value `\` works like in `i`).
- Sequence: `start + i*step`. `IS`/integer VRs require integer start and step. Float VRs (`DS`/`FL`/`FD`): compute in f64 and format with `format_decimal(v)`: shortest round-trip `{}`, rounded to 10 decimals to avoid `0.30000000000000004`, trailing zeros trimmed, then shortened to ≤16 chars for DS (error if impossible). A string VR allows Sequence only if the user puts `{n}` in the value (the counter is substituted); otherwise Sequence is disabled for text VRs.
- Slice position: `dot(ImagePositionPatient, normal)` with `normal = row × col` from ImageOrientationPatient (the per-file value the DICOM Slice Location usually holds). Files without IPP/IOP get a row error. As an Order, the same projection sorts the files (missing ones last, then filename).
- Ordering uses the values **before** the edit, so editing InstanceNumber itself is deterministic.
- VR per file: the existing element's VR. If the file lacks the tag: the target VR. If an existing element has a binary VR or `SQ`, that row is skipped with an error.

### Commands, undo, refresh
- `TagEditCmd` gets `old_element: Option<TagElement>` and `new_element: Option<TagElement>` plus an explicit `tag`. `None` means absent: put on `Some`, `remove_element(tag)` on `None`. This is a superset that anonymization (removals) can reuse. Existing single edit: `Some/Some`.
- `MacroCmd`: remove `#[allow(dead_code)]`, rename `_new` → `new`, add `label: String` for the status message. `execute`/`undo` wrap the loop in `app.begin_batch()` / `app.end_batch(label)`.
- `App` gets `batch: Option<BatchRefresh { sources: Vec<TagSource>, structural: bool }>`. `refresh_nodes_for(source, structural)` records into `batch` when it is `Some`, otherwise it refreshes immediately as today. `end_batch` calls `refresh_nodes_for_many(&sources, structural)` once and then sets one `info` (e.g. `Multi-edit: (0020,1041) in 120 files` / `Undo: reverted (0020,1041) in 120 files`), replacing the N per-file messages.
- `refresh_nodes_for_many`:
  - Bump the generation once.
  - `layout_tag` = any source tag in `STUDY_LAYOUT_TAGS`.
  - If `structural` (an element was added or removed): drop **all** cached trees (including Filename). Rebuild the active tree once, keeping its state: `tree_state` / `restore_tree_state` for orders 1/4, `rebuild_tag_tree` for orders 2/3.
  - Otherwise reuse the existing logic per source for cached trees and the active tree, with at most one rebuild for layout tags. In tag order, refresh each affected tag header only once (`DicomData::refresh_nodes_for_many` collects distinct header ids first).
  - Then call `start_prebuild` once.
- `TagEditCmd::apply` keeps `refresh_image_dataset(filename)`, which is cheap and only acts for the shown file. `execute_cmd` already calls `invalidate_image` once, and the image reloads once after apply/undo/redo.
- Files whose value would not change produce no command, so they are not marked modified.

### Error handling
- Nothing panics. Refusals use `App::warn` (no tag, sequence, binary VR, unknown keyword, private tag missing in some files with unknown VR). Row errors appear inside the popup. An empty target set gives `warn("no files in scope")`.

## Implementation steps

1. **`tag_edit.rs`**: make `build_value`, `edit_mode_for_vr` (or a small `is_numeric_vr`/`is_integer_vr` helper) and `parse_tag` `pub(crate)`. No behavior change.
2. **`app_cmd.rs`**:
   - `TagEditCmd { filename, tag, old_element: Option<TagElement>, new_element: Option<TagElement> }`; `apply(app, Option<TagElement>, text)` does put or remove and passes `structural = old.is_some() != new.is_some()`.
   - Activate `MacroCmd` (`new(label, cmds)`) with `begin_batch`/`end_batch`. In `MacroCmd` execute/undo, suppress per-command `info` while batching (`App::info` is skipped inside a batch, or `apply` checks `app.in_batch()`).
3. **`dicom.rs`**:
   - `pub fn series_files(&self, key) -> Vec<String>` (same SeriesInstanceUID, ordered like `group_by_patient`).
   - `pub fn study_files(&self, key)`.
   - `pub fn instance_order_key(&self, key)`.
   - `pub fn refresh_nodes_for_many(&self, tree, sources, tag_sorted)` with deduplicated tag headers.
   - `#[cfg(test)] pub(crate) fn from_datasets(root, Vec<(&str, Dataset)>, root_is_dir)` for app tests (move the existing test helper).
4. **`tree_widget.rs`**: `pub fn file_keys_under(&self, id) -> Vec<Arc<str>>` (pre-order, stop at file markers, the node itself if it is a file node). Small and additive.
5. **New `src/multi_edit.rs`**:
   - `MultiEdit` state: tag, vr, name, targets: `Vec<String>`, scope options, mode, order, text fields as `TextArea`, `add_missing`, focus, scroll, cached `Vec<PreviewRow>`.
   - `handle_key_event -> MultiEditState { Editing, Canceled, Apply(Vec<TagEditCmd>) }`, `handle_paste` and `render`.
   - Pure functions: `compute_preview(&DicomData, &Params) -> Vec<PreviewRow>`, `format_decimal`, `slice_position(dataset) -> Option<f64>`, `resolve_tag(text) -> Result<(Tag, VR, name), String>`.
   - `PreviewRow { file, old: Option<String>, new: Option<String>, status: Changed|Added|Unchanged|Error(String), element: Option<TagElement> }`.
6. **`app.rs`**:
   - `Mode::MultiEdit(Box<MultiEdit>)`; `KeyCode::Char('m') => self.open_multi_edit()` (computes tag/scope per Design cases 1–3).
   - Handle `MultiEditState::Apply(cmds)` → `execute_cmd(Box::new(MacroCmd::new(label, cmds)))` and return to browse.
   - Footer hints for the mode; `image_covered_by_overlay`, `render`, `handle_paste` arms.
   - Batch fields and `begin_batch`/`end_batch`/`refresh_nodes_for_many`; adjust `handle_key_event`'s `Mode::Edit` arm to the new `TagEditCmd` signature.
7. **`main.rs`**: `mod multi_edit;`.
8. **`help.rs` + `README.md`**: Global line and the "Multi-edit:" section (identical lines).
9. **`AGENTS.md`**: architecture entry `multi_edit.rs`, Mode list, Data Flow step "Multi-edit", `MacroCmd` no longer "prepared, unused". **`TODO.md`**: mark the task done.

## Tests

- `multi_edit.rs`:
  - Same value across VRs (`DS`, `US`, `LO`).
  - Sequence for `IS` (integer step enforced), `DS` (formatting: `0.1` steps give no float noise; ≤16 chars; negative start/step), `US` underflow → row error, `FD`.
  - `{n}` substitution for text VRs.
  - Ordering: InstanceNumber with missing values last, tree order, slice position (synthetic IPP/IOP, axial and oblique).
  - Missing tag with `add_missing` on/off gives `Added`/skipped; unchanged rows are not emitted as commands.
  - `resolve_tag` for keyword, hex forms, unknown keyword and an ambiguous `xs` VR.
- `app_cmd.rs` / `app.rs`, with synthetic `DicomData` of one series of 3–5 files:
  - Apply → all values set, all files in `modified_files`, one undo-stack entry.
  - `u` restores every value and removes added elements; `r` re-applies.
  - Batched refresh: `tree_builds` grows by at most 1 when renumbering InstanceNumber in order 4, and by 0 for a non-layout tag in order 1. Node texts in the active tree and the cached Filename tree show the new values.
  - Structural add in order 1: the new element node exists after apply and is gone after undo; selection and open nodes are kept.
  - Order 2: applying from the tag header node updates the header text and the per-file nodes.
  - `m` on a node inside a sequence or on `SQ` warns; `m` on a hierarchy node opens with an empty tag field.
  - Popup hides the image placement (as `edit_popup_hides_image_placement`).
  - Footer render includes `i/m`.
- `help.rs`: the existing README sync tests cover the new lines.

## Edge cases

- Single-file input: Series scope = that file (fine). Files without SeriesInstanceUID are grouped like the "Unknown series" bucket, which matches the tree.
- Duplicate InstanceNumbers: the stable tie-break is filename.
- Multi-frame enhanced files: Slice Location is per frame in functional groups, and top-level IPP is usually absent. The Slice position mode gives row errors. Per-frame editing is out of scope.
- VM > 1 elements (e.g. IPP): only Same value. Sequence/Slice position are disabled when the selected element has VM > 1.
- Editing a layout tag (SeriesInstanceUID, InstanceNumber) changes tree grouping: one rebuild with state restore. The selection may move if its file changed series.
- Undo after a sort change works because commands store filename + tag only, no node ids.
- Large series (thousands of files): preview rendering shows only the visible rows. Apply costs one rebuild at most.
- Private tags: the VR comes from an existing element if any file in scope has it. Otherwise adding is impossible and those rows are skipped with an error.
- Files modified on disk: unchanged behavior at `w` (per-file refusal).

## Touched files and conflict risk

| File | Functions | Risk |
| --- | --- | --- |
| `src/app_cmd.rs` | `TagEditCmd` (struct change), `MacroCmd` | high for **anonymization** and **move series** (both need batch + Option elements). Do this task first; they reuse it. |
| `src/app.rs` | `Mode`, `handle_key_event`, `render_footer`, `render`, `handle_paste`, `image_covered_by_overlay`, `refresh_nodes_for` (+ batch), new `open_multi_edit` | medium with **editing all tag types** (same `Mode::Edit` arm / `switch_to_edit_mode`), low with **cine zlib** / **compressed decode** (image functions only) |
| `src/tag_edit.rs` | visibility of `build_value` etc. only | medium with **editing all tag types** (it will change `build_value` for multi-valued strings, date/time validation and binary VRs). Multi-edit benefits automatically. Merge conflicts are trivial. |
| `src/dicom.rs` | new `series_files`, `study_files`, `refresh_nodes_for_many`, test helper | low; **move series** will also want `series_files` |
| `src/tree_widget.rs` | new `file_keys_under` only | low with **visible_nodes performance**. **Performance B** (lazy subtrees) would have to handle the structural-refresh path. |
| `src/multi_edit.rs` (new), `src/main.rs` (mod line) | — | none |
| `src/help.rs`, `README.md`, `AGENTS.md`, `TODO.md` | Global/Edit sections | low-medium textual conflicts with any task that adds keys (anonymization, DICOM send) |

No dependency on DICOM send, compressed decode or cine zlib.

## Open questions

1. **Key**: `m` (recommended), or `M`? `m` is free and is not a vim mark in this app.
2. **Editing in orders 2/3**: allow multi-edit there (recommended; the tag header is the most natural entry point and the refresh path exists), even though single `i` stays limited to 1/4 until the "all tag types" task?
3. **Scope options**: Series / Study / Subtree (recommended), or Series only in v1?
4. **Slice position mode**: include in v1 (recommended; it fills Slice Location correctly regardless of file order), or defer?
5. **Text sequences with `{n}`**: include (recommended, small), or Same value only for text VRs?
6. **Errors in some rows**: block apply (recommended), or offer "apply to valid rows only"?
7. **Add missing default**: on (recommended when the VR is known), or off?
8. **Tag entry on hierarchy nodes** (keyword/hex with dictionary VR): v1 (recommended; needed to add a tag that no selected element shows), or v2?

## Kurzfassung (Deutsch)

- Neue Taste `m` öffnet ein Multi-Edit-Popup. Es setzt ein Tag in vielen Dateien auf einmal und wird als **ein** Undo-Schritt ausgeführt (`MacroCmd` wird endlich benutzt).
- Woher Tag und Dateien kommen: Element-Knoten (Serie, Studie oder Teilbaum der Datei), Tag-Header in Sortierung 2/3 (die ganze Serie) oder Hierarchie-/Verzeichnisknoten (Tag per Keyword oder Hex eingeben, VR kommt aus dem Dictionary).
- Modi: gleicher Wert, Sequenz (Start + Schrittweite, sortiert nach InstanceNumber, Baumreihenfolge oder Slice-Position) oder Wert aus der Geometrie (IPP projiziert auf die Normale von IOP, also die korrekte Slice Location).
- Live-Vorschau pro Datei (alt → neu, hinzugefügt, unverändert, Fehler). Bei Fehlern ist Übernehmen gesperrt. Validierung kommt aus `tag_edit::build_value`.
- Fehlende Tags können hinzugefügt werden. `TagEditCmd` bekommt dafür `Option`-Elemente (Undo entfernt sie wieder); das hilft später auch der Anonymisierung.
- Wichtig für die Performance: Baum-Refresh gesammelt (Batch). Höchstens ein Rebuild pro Apply, Undo oder Redo statt N (InstanceNumber ist ein Layout-Tag).
- Neues Modul `multi_edit.rs`. Änderungen in `app.rs`, `app_cmd.rs` und `dicom.rs` (`series_files`, `refresh_nodes_for_many`), `help.rs`/`README.md`, `AGENTS.md`.
- Konflikte: hoch mit Anonymisierung und Serie verschieben (beide nutzen diese Infrastruktur, daher diese Aufgabe zuerst), mittel mit "alle Tag-Typen editieren", gering mit dem Rest.
- Offene Entscheidungen mit Empfehlung: Taste `m`, auch in Sortierung 2/3, Slice-Position-Modus und `{n}` für Text schon in v1, Apply bei Fehlern sperren.
