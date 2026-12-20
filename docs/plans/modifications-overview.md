# Modifications overview (diff view of all unsaved changes)

Goal: one popup lists every unsaved change since load or last save, per file: changed elements (`old → new`), added and
removed elements, changes inside sequence items, file meta changes and anonymized tails. It works like a read-only diff
view. `Enter` jumps to the element in the tree of the active sort order. The list is computed from the saved state of
each file, not from the undo stack, so it always shows the net difference that `w` would write. It stays fast for an
anonymization of 11k files.


**Status: approved by the user on 2026-12-20 with all recommendations of the open questions.**

## Current state

- `App::modified_files: BTreeSet<String>`: file keys that differ from their saved state. `App::saved_states:
  HashMap<String, SavedFileState { dataset: Arc<FileDicomObject>, tail_filter: Option<Arc<TailFilter>> }>`.
  `remember_saved_state(file)` stores the shared header `Arc` before the first change. `update_modified(file)` compares
  with `Arc::ptr_eq` or `dicom::same_file_object` and removes both entries when undo or a re-edit restores the saved
  state. `save_modified_files` removes the entry of each saved file. Copy-on-write (`Arc::make_mut` in
  `dicom_obj_for_source_mut`) keeps the saved `Arc` untouched, so the old state costs nothing until a file changes.
- `dicom::same_file_object(a, b)`: `a.meta() == b.meta() && same_object(a, b)`. `same_object` compares elements pairwise
  in order (both datasets are tag-sorted). `same_element` ignores trailing string padding (`same_padded_strings`). It
  compares `Length` via `.get()` because `Length::UNDEFINED != Length::UNDEFINED`. Both helpers are private, except
  `same_file_object`.
- Anonymization (`deid::anonymize_files`) adds a `FileChange` per file: `old_meta`/`new_meta` (`FileMetaTable`) and
  `old_tail_filter`/`new_tail_filter`. The tail (elements after PixelData) is not in memory. `TailFilter` is applied on
  save or show only. Its effect cannot be listed without reading the file.
- Value formatting: `dicom::get_value_string(elem)` (single line, truncated), `get_tag_name`, `element_text(elem, tag)`
  (the node text), `parents_label(&[SeqStep])` (path label for items, used in status messages).
- Navigation: `App::node_for_element(&ElementPath)` does a linear scan over all nodes of the active tree, filtered by tag
  and filename, then checks `element_path(id) == path`. `select_node(id)` opens only the parent.
  `TreeWidget::file_node(key)` is O(1). In tag order (2/3) the element nodes sit below tag headers. Order 3 shows only tags
  whose values differ within the series, so a changed tag may have no node there.
- The title shows the chip ` ● N modified ` (`app.rs` around line 602).
- Free browse keys: `D`, `M`, `o`, `O`, `t`, `T`, `y`, `z` and others. `D` is free in all modes. In popups it is free text.
- Popup style references: `multi_edit.rs` (preview table with Changed/Added/Unchanged rows and scrolling) and
  `anonymize_dialog.rs` (review list).
- In progress in parallel: **highlight modified nodes** (`task/highlight-modified`). It needs "which elements of a file
  differ from the saved state" too. Both tasks should share one diff function.

## Design

### Diff model (pure, new `src/diff.rs`)

```rust
pub enum DiffKind { Changed, Added, Removed }
pub struct ElementDiff {
    pub path: ElementPath,            // filename + parents (SeqStep) + tag
    pub kind: DiffKind,
    pub old: Option<TagElement>,      // None for Added
    pub new: Option<TagElement>,      // None for Removed
}
pub struct FileDiff {
    pub file: String,
    pub elements: Vec<ElementDiff>,
    pub meta: Vec<MetaDiff>,          // (tag, old text, new text) of changed group 0002 fields
    pub tail_filtered: bool,          // tail filter differs (anonymized tail)
}
pub fn diff_file(file: &str, saved: &FileDicomObject<_>, saved_tail: Option<&Arc<TailFilter>>,
                 current: &FileDicomObject<_>, current_tail: Option<&Arc<TailFilter>>) -> FileDiff
```

- A merge walk over both tag-sorted top-level element lists gives Added, Removed and candidate pairs. A pair is
  `Changed` when `!same_element`, so padding-only differences never appear. `same_element` / `same_object` become
  `pub(crate)`.
- Sequences: if both are `SQ` with the same item count, recurse per item. Nested differences become entries with
  `parents` (`SeqStep { tag, item }`), shown as `(0040,0275)[1] > (0040,0009)`. If the item counts differ, recursing
  has no stable item matching. The diff then shows one entry for the whole sequence (`Changed`, `3 items → 2 items`).
  An item was added or removed with `a`/`d`, and matching items by index would show misleading shifts.
- File meta: compare `FileMetaTable` fields (MediaStorageSOPInstanceUID, TransferSyntax, SourceApplicationEntityTitle,
  private information, ImplementationVersionName, …) as strings, in group 0002 tag order. Only anonymization changes
  them today.
- Tail: `tail_filtered = !same_tail(saved_tail, current_tail)` (same `Arc::ptr_eq` rule as `update_modified`). It is
  shown as one row: `elements after PixelData: anonymized on save (not shown)`. Reading the tail from disk for a preview
  is possible later (see open questions).
- `diff_file` is pure and O(elements): about 100 elements × 11k files ≈ 1M element comparisons, estimated tens of ms in
  release (to be measured).
- The highlight task can use `diff_file(...).elements` (or a lighter `changed_paths`) for its node coloring. Whichever
  task lands first adds `diff.rs`. The other one reuses it.

### UX

- Key **`D`** in browse mode (all sort orders) opens `Mode::Modifications(Box<ModificationsView>)`. With no modified
  files: `info("No unsaved changes")` and no popup.
- Popup: about 90 % width and 80 % height, so the image placement is hidden (`image_covered_by_overlay`).
  - Title: `Modifications · 12 files · 30 changed · 4 added · 2 removed`.
  - Grouping (toggle `t`):
    - **By file** (default): file key rows (collapsible with `Enter`/`Space`/`h`/`l`, collapsed by default when more
      than 20 files) with their counts, element rows below.
    - **By tag**: one row per tag path (top level and nested) with the number of files and the distinct `old → new`
      pairs. Example: `(0010,0010) PatientName · 1200 files · "DOE^JOHN" → "ANON"`. Expanding a row lists the files.
      This makes anonymization and multi-edit results readable.
  - Element row: `~ (0020,0013) InstanceNumber   3 → 4` (Changed, theme modified color), `+ (0008,103E)
    SeriesDescription   "Axial"` (Added, green), `- (0010,1000) OtherPatientIDs   "X"` (Removed, red). Values use
    `get_value_string` and are truncated to the column width. The selected row shows the full old and new value
    (wrapped) in a 3–4 line detail area at the bottom. This is the "diff view" for long values.
  - Meta rows under the file: `meta (0002,0003) 1.2.3 → 2.25.…`. Tail row as above.
  - Keys: `j`/`k`/`↑`/`↓`/Ctrl+n/p move, Ctrl+d/u/f/b and PageUp/PageDown page, `g`/`G` first/last (as in the tree).
    **`t`** toggles the grouping. `Enter` on a file row toggles it, on an element row it jumps. `/` filters rows by
    substring (tag, keyword, file key, value). `Esc`/`D` close.
- Jump (`Enter` on an element row): closes the popup and selects the element node in the active tree:
  1. Orders 1/4: `file_node(key)`, then search only the subtree of that file for the node with
     `element_path(id) == path`. This replaces the global scan of `node_for_element`, which stays as a fallback.
  2. Orders 2/3: search the series subtree for a source with this tag and filename.
  3. Removed element (no node exists): select the containing node. That is the item node or sequence for nested paths,
     else the file node (orders 1/4) or the tag header of the tag, if present (orders 2/3).
  4. Not present in the active order (order 3 filter, removed tag in order 2): select the file's nearest node and
     `warn("not shown in this sort order, press 1 or 4")`.
  - All ancestors are opened (not only the parent, unlike `select_node`), so the target is visible. Then
    `scroll_to_selection`.
- Reopening `D` restores the last grouping, scroll position and expanded rows if the change set did not change. The
  view state is kept in `App` (`modifications_view_state`) and dropped on save.
- Footer while open: `enter jump · t group by file/tag · / filter · esc close`.
- Help/README: Global `D - Show all unsaved modifications (diff per file or per tag, jump to element)` and a new section
  "Modifications:" after "Anonymize:" (identical lines in both files).

### Large change sets (lazy and virtualized)

- Opening computes only the file list (`modified_files` in key order) and nothing else. That is O(files).
- By file: a `FileDiff` is computed on demand, when its row is expanded or when the file is visible and its counts are
  shown. Results go into `HashMap<String, FileDiff>` inside the view. The title totals are computed incrementally. They
  show `…` until all files are diffed. A background pass (work items per render loop, about 5 ms per frame) fills the
  rest without a thread.
- Rows are a flattened `Vec<Row>` rebuilt only on expand, collapse or filter. Rendering touches only the visible window,
  like `multi_edit`'s preview.
- By tag needs all diffs. The toggle computes all missing `FileDiff`s synchronously, which is acceptable at tens of ms
  for 11k files. It aggregates into `BTreeMap<(parents, tag), TagGroup { files, pairs: top 5 distinct (old, new) with
  counts }>`. If measurement shows more than about 200 ms, it moves to a thread later (no `DicomData` clone needed: the
  saved and current `Arc`s are `Send`).
- Memory: `ElementDiff` clones old/new elements. For 11k files × about 30 anonymized elements that is about 330k small
  elements, acceptable. Large binary values (OB/OW > 4 KiB) store only a `"<n bytes>"` placeholder text.

### Undo, redo, save, edits while open

- The overview has no own state of the changes. It is a view of `saved_states` versus the current data. Undo or redo is
  not possible while the popup is open (its keys are taken). The view is built fresh on every `D`. Reopening after an
  undo therefore shows the net state.
- Saving clears `saved_states` and the view state. Failed saves keep their entries and stay listed.
- A file in `modified_files` without a `saved_states` entry should not exist. If it does, the file row is shown with
  `(no saved state)` and without element rows.

### Later extension: revert from the overview

- `x` on an element row would build one `BatchEditCmd` that restores the top-level element of the saved state (for
  nested paths the whole top-level element, the same rule as `apply_element_op`). `X` on a file row would do the same
  for all element changes plus a `FileChange` back to the saved meta and tail filter. Both are normal undoable commands.
  `update_modified` removes the file when it matches again. The view recomputes that file's diff after the command.
- Not in v1. The design keeps the paths and old elements needed for it.

## Implementation steps

1. `dicom.rs`: make `same_element` / `same_object` `pub(crate)`. Expose `same_tail` (moved out of `update_modified`).
2. New `src/diff.rs`: `DiffKind`, `ElementDiff`, `MetaDiff`, `FileDiff`, `diff_file`, `group_by_tag`. Pure, with unit
   tests.
3. `app.rs`: accessor `saved_state(file)`. `open_modifications` (key `D`). `jump_to_element(path)` with the per-order
   lookup and opening all ancestors. `Mode::Modifications` arms in `handle_key_event`, `render`, `render_footer`,
   `image_covered_by_overlay`, `handle_paste` (filter line only).
4. New `src/modifications_view.rs`: view state (grouping, expanded set, rows, scroll, filter, lazy diff cache,
   background budget), `handle_key_event -> ViewAction { None, Close, Jump(ElementPath) }`, `render`.
5. `main.rs`: `mod diff; mod modifications_view;`.
6. `help.rs`, `README.md`: Global line and the "Modifications:" section. `AGENTS.md`: architecture entries, Mode list,
   Data Flow step. `TODO.md`: mark done, add "revert from overview" as a follow-up.

## Tests

- `diff.rs`:
  - Changed, added and removed top level.
  - Padding-only string change gives no diff.
  - Undefined-length sequence equal to itself gives no diff.
  - Nested change in item 1 gives a path with `SeqStep { item: 1 }`.
  - Item count change gives one whole-sequence entry.
  - Meta change (MediaStorageSOPInstanceUID).
  - Tail filter set gives `tail_filtered`.
  - `group_by_tag` counts files and distinct pairs.
- `modifications_view.rs`:
  - Rows by file and by tag.
  - Lazy: opening with 1000 modified files diffs only the visible ones.
  - Filter.
  - Render into a `Buffer`: markers `~ + -`, title counts, detail area with the full values.
- `app.rs`:
  - `D` without changes gives an info message.
  - Edit then `D` lists the change.
  - Undo then `D` gives no popup.
  - `Enter` jumps to the element in orders 1, 2 and 4.
  - A nested element is found through the item node.
  - A removed element selects the file node.
  - Order 3 without the tag gives a warning.
  - The jump opens closed directory ancestors.
  - The popup hides the image placement.
  - Anonymize two files then `D` shows meta and tail rows.
  - Save then `D` gives no popup.
- `help.rs`: the README sync tests cover the new lines.

## Edge cases

- Layout tags changed (order 4 rebuilds): the jump uses paths, not node ids, so it works after rebuilds.
- Moved files (`p`/`P`): the patient, study and series tags are listed per file. By tag groups them into a few rows.
- Private tags without a dictionary name: `get_tag_name` fallback. The creator element is listed as its own change.
- Single-file input: one file row, expanded by default.
- Very long values (LT/UT, multi-valued DS): truncated in rows, full and wrapped in the detail area.
- Binary values: `<n bytes>` plus "differs". No hex diff in v1.
- Send in progress: the overview is read-only and allowed.

## Touched files and conflict risk

| File | Change | Risk |
| --- | --- | --- |
| `src/diff.rs` (new) | diff model | none. Shared with **highlight modified**: coordinate who adds it (merge order) |
| `src/modifications_view.rs` (new), `src/main.rs` | popup | none / trivial |
| `src/dicom.rs` | visibility of `same_element`/`same_object`, `same_tail` | low (**highlight modified** may touch the same lines) |
| `src/app.rs` | `Mode`, key `D`, render/footer/overlay arms, `open_modifications`, `jump_to_element` | medium with **highlight modified** (`update_modified`, rendering), low with **overlays**/**middle slice** (image functions) |
| `src/help.rs`, `README.md`, `AGENTS.md`, `TODO.md` | new lines and section | low-medium textual conflicts (overlays adds a toggle key) |

Recommended order: after **highlight modified** is merged, so `diff.rs` (or its equivalent) exists once.

## Open questions

1. **Key**: `D` (recommended: "diff", free in browse and image mode), or `M`?
2. **Grouping**: both by file and by tag in v1 (recommended: by tag is what makes anonymization and multi-edit readable),
   or by file only?
3. **Sequences**: recurse into items with equal item counts, else show the whole sequence (recommended), or always show
   the whole top-level sequence as one change?
4. **Anonymized tail**: one informational row (recommended), or read the tail from disk and show the filtered elements
   (slower, later)?
5. **Jump target missing in the active order**: select the nearest node and warn (recommended), or switch to order 1/4
   automatically?
6. **Revert single changes** (`x`/`X`) from the overview: later extension (recommended), or in v1?
7. **Large sets**: lazy per-file diffs with an incremental background pass in the UI loop (recommended), or a worker
   thread from the start?
8. **Shared `diff.rs` with the highlight task**: whichever lands first adds it (recommended; the highlight task is
   already in progress, so the overview probably reuses it).

## Kurzfassung (Deutsch)

- Neue Taste `D` öffnet ein Popup mit allen ungespeicherten Änderungen seit dem Laden oder letzten Speichern:
  geänderte (`alt → neu`), hinzugefügte und entfernte Elemente, auch in Sequenz-Items, dazu File-Meta-Änderungen und der
  anonymisierte Tail (ein Hinweis, kein Inhalt).
- Grundlage ist der Vergleich von `saved_states` mit dem aktuellen Stand (`same_element`, ignoriert Padding und den
  `Length::Undefined`-Fall), nicht der Undo-Stack. Es wird also immer der Netto-Unterschied gezeigt, den `w` schreiben
  würde.
- Zwei Ansichten (Taste `t`): pro Datei (aufklappbar) oder pro Tag über alle Dateien mit Anzahl und häufigsten
  `alt → neu`-Paaren (gut für Anonymisierung und Multi-Edit). Detailbereich mit vollem alten und neuen Wert. Filter mit
  `/`.
- `Enter` springt zum Element im Baum der aktiven Sortierung (öffnet alle Vorfahren). Für entfernte oder in Sortierung 3
  ausgeblendete Elemente wird der nächstliegende Knoten gewählt, mit Hinweis.
- Große Änderungsmengen (11k Dateien): Dateiliste sofort, Diffs pro Datei lazy und schrittweise im UI-Loop, nur
  sichtbare Zeilen werden gerendert. Die Tag-Ansicht berechnet alles einmal (geschätzt Zehntel-Sekunden-Bereich oder
  weniger).
- Neues `diff.rs` (gemeinsam mit der Aufgabe "geänderte Knoten hervorheben") und `modifications_view.rs`. Kleine
  Eingriffe in `app.rs` und `dicom.rs`. Am besten nach dem Highlight-Task mergen.
- Später: einzelne Änderungen aus der Übersicht zurücknehmen (`x`/`X`, als normaler undo-fähiger `BatchEditCmd`).
- Offene Entscheidungen mit Empfehlung: Taste `D`, beide Gruppierungen in v1, Sequenz-Rekursion bei gleicher
  Item-Anzahl, Tail nur als Hinweis, Revert erst später.
