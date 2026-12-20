# Support editing of all tag types

Goal: let `i` edit every element that makes sense to edit, and make every edit produce a valid DICOM value. Concretely: string VRs keep multi-valued values (VM > 1) and are checked against the PS3.5 §6.2 format, length and charset rules (DA/TM/DT, AS, CS, UI, AE, PN, UR, LO/SH/…). Editing also works in tag sort orders `2`/`3`. Binary VRs (OB, OD, OF, OL, OV, OW, UN) can be edited if they are small and not pixel data. Elements inside sequence items can be edited. Adding and deleting elements and sequence items is an optional last phase. The work is split into five phases (A–E). Each phase can be merged on its own and keeps the current command/undo model (`TagEditCmd` with whole top-level elements).

## Current state

- `src/tag_edit.rs`
  - `edit_mode_for_vr` maps each VR to an `EditMode`: `Multiline` (LT/ST/UT), `UnsignedInt`, `SignedInt`, `Float`, `AttributeTag`, or `SingleLine` for everything else.
  - `build_value` parses numeric VRs, IS/DS and AT as `\`-separated multi-values (`parse_values`, which trims each part). For all other string VRs it does `_ => PrimitiveValue::from(text)`. This creates **one** `Str`, so `["A","B"]` comes back as `"A\B"` with VM 1 in memory. The bytes on disk are the same, but distinct-value stats, `to_multi_str` and display treat it as one value until the file is reloaded.
  - There is no format, length or charset check for string VRs. `accepts_char` only rejects control characters in `SingleLine`/`Multiline`.
  - `is_binary_vr(vr)` covers OB/OD/OF/OL/OV/OW/UN.
  - `TagEdit::new(&TagElement)` is used by app.rs and by many tests.
  - `initial_text` uses `dicom::get_editable_value_string`, which is `to_str()`. Multi-values are already joined with `\`.
  - Round-trip test helper: `write_and_read_back`.
- `src/app.rs`
  - `switch_to_edit_mode` refuses in three cases:
    1. `!sort_order.has_file_subtrees()` (orders 2/3), with the message "editing currently only possible in sort orders '1' and '4'".
    2. `tree_widget.has_ancestor_with_source(selected)` (nested), with the message "editing elements inside sequences is not supported yet".
    3. `is_editable_vr(vr)` returns false for binary VRs and SQ.
  - The `Mode::Edit` branch of `handle_key_event` handles `State::Updated(new)`. It looks up `old` again via `dataset.element(source.tag)` and runs `execute_cmd(TagEditCmd::new(filename, old, new))`.
  - `refresh_nodes_for(source)` does the following, in order:
    1. Bumps the prebuild generation.
    2. Sets `layout_tag = STUDY_LAYOUT_TAGS.contains(&source.tag)`.
    3. Calls `refresh_cached_trees`: the filename tree is refreshed in place; study trees too unless a layout tag changed; tag trees are dropped.
    4. Calls `refresh_active_tree`: a layout tag change rebuilds the tree with `tree_state`/`restore_tree_state` (study) or `rebuild_tag_tree` (tag order). Otherwise the tree is refreshed in place, and in tag order `tree_needs_rebuild = true`.
- `src/app_cmd.rs`: `TagEditCmd { filename, old_element, new_element }`. `apply` calls `put_element` on the top-level dataset, then `refresh_image_dataset`, `refresh_nodes_for`, and adds the file to `modified_files`. `MacroCmd` exists but is unused.
- `src/dicom.rs`
  - `TagSource { tag, filename }` has no sequence path.
  - `read_data_into_tree` → `read_seq`. Nested element nodes carry a `TagSource` with their *own* tag. An "Item n" node (no source) is only created when `seq.multiplicity() > 1`; otherwise the item's elements hang directly below the SQ node.
  - `refresh_nodes_for(tree, source, tag_sorted)` only visits top-level element nodes. Its stack walk does not descend into nodes that have a source.
  - `add_tag_sorted_nodes`: in orders 2/3, element nodes are top-level only, have a source, and have no children; sequences are not expanded there. Tag header nodes have no source.
  - `get_value_string`: OB/OW are shown as hex bytes (first 30). OF/OD/OL/OV are shown via `to_string()` as numbers.
  - `distinct_value_key` already covers sequences.
  - Headers are read only up to PixelData (`read_until(PIXEL_DATA)`), so (7FE0,0010) never shows up in the tree. (7FE0,0001/0002/0003) offset tables can show up.
- dicom-rs 0.8 facts this plan relies on:
  - The parser stores OW as `U16`, OF as `F32`, OD as `F64`, OL as `U32`, OV as `U64`, and OB/UN as `U8`.
  - `PrimitiveValue::to_bytes` returns native-endian bytes.
  - `InMemDicomObject::update_value(tag, f)` together with `Value::items_mut()` lets us change items. `DataElement::update_value` resets the SQ length to UNDEFINED.
  - `entry_at_mut` is private; `entry_at(AttributeSelector)` is public.
  - `dicom_encoding::text::SpecificCharacterSet::from_code(..)` and `TextCodec::encode` can check whether text is encodable.
  - dicom-dictionary-std 0.8 has **no VM information**.

## Design

### A. String VRs: multi-value and validation (`tag_edit.rs`)

- Add a table-driven `StringRule { max_len: Option<usize>, multi_valued: bool, allowed: fn(char) -> bool, check: Option<fn(&str) -> Result<(), String>>, trim: bool, uppercase: bool, charset_sensitive: bool }` returned by `fn string_rule(vr) -> Option<StringRule>`. Limits are per value, in characters.

  | VR | max | multi | allowed chars (typing filter) | format check on commit |
  |---|---|---|---|---|
  | AE | 16 | yes | printable ASCII except `\` | – |
  | AS | 4 | yes | digits, D W M Y (auto-uppercase) | `nnn[DWMY]` |
  | CS | 16 | yes | A–Z, 0–9, space, `_` (auto-uppercase) | – |
  | DA | 8 | yes | digits | `YYYYMMDD`, real calendar date incl. leap years |
  | TM | 14 | yes | digits, `.` | `HH[MM[SS[.F{1,6}]]]`, HH≤23, MM≤59, SS≤60 |
  | DT | 26 | yes | digits, `.`, `+`, `-` | `YYYY[MM[DD[HH[MM[SS[.F{1,6}]]]]]][±HHMM]`, offset −1200…+1400 |
  | UI | 64 | yes | digits, `.` | no empty component, no leading zero in a component (except a lone `0`), no leading or trailing `.` |
  | LO / SH | 64 / 16 | yes | non-control | – (charset) |
  | PN | 64 per component group | yes | non-control | ≤3 groups (`=`), ≤5 components (`^`) per group (charset) |
  | UC | – | yes | non-control | – (charset) |
  | LT / ST / UT | 10240 / 1024 / – | no | non-control, plus CR/LF/TAB in multiline | – (charset) |
  | UR | – | no | printable ASCII except `\` | no leading spaces |

- For multi-valued VRs, `\` is the value separator and is always accepted while typing (as in the numeric modes). `build_value` returns `PrimitiveValue::Strs`, split by `\`. Parts are trimmed only for VRs where padding does not matter (AE, AS, CS, DA, TM, DT, UI). LO/SH/PN/UC values are **not** trimmed, because their leading spaces are significant.
  - Empty text gives `Strs([""])`, as today.
  - `A\` gives two values, the second one empty. This is allowed.
  - Errors get the existing `Value n:` prefix through a new `parse_str_values` that does not trim (the trimming in `parse_values` stays for numbers).
- Charset: add `pub struct EditContext { charset: Option<SpecificCharacterSet>, path_label: Option<String> }` and `TagEdit::with_context(element, ctx)`. `TagEdit::new(element)` stays as a wrapper with the default context, so existing tests keep compiling.
  - app.rs fills `charset` from (0008,0005) of the file, using the first value through `from_code`. Missing or empty means ISO_IR 6. An unknown code means `None`, i.e. no check.
  - For `charset_sensitive` VRs, commit fails with "contains characters not representable in <name>; set Specific Character Set (0008,0005), e.g. ISO_IR 192" when `encode` fails.
- Every check is a hard error (red row, popup stays open). Confirming the unchanged text still cancels (`try_commit`), so a non-conforming value that was already there is never touched by accident.
- `vr_hint` gets a short text per rule, e.g. `(date YYYYMMDD; \ separates values)` or `(UID, max 64; \ separates values)`.

### B. Editing in sort orders 2/3 (`app.rs`)

- Remove the `has_file_subtrees` guard. Element nodes in tag order have a top-level `TagSource`, and the commit/refresh path already handles tag order: in-place refresh plus `tree_needs_rebuild`, `rebuild_tag_tree` for layout tags. The undo/redo tests already exercise it.
- `i` on a tag header (no source) warns "select a file below the tag header to edit it". Editing a whole series belongs to the multi-file-edit task.
- Order 3: if an edit makes all values in the series equal, the tag stays visible until the next rebuild (pressing `3` again). This avoids the selection jumping and matches today's `tree_needs_rebuild` behaviour.

### C. Binary VRs (`tag_edit.rs`, small parts in `app.rs`/`dicom.rs`)

- OF/OD/OL/OV reuse the numeric modes with `\`-separated values. `edit_mode_for_vr` maps OF → `Float{is_f32:true}`, OD → `Float{false}`, OL → `UnsignedInt{u32::MAX}`, OV → `UnsignedInt{u64::MAX}`. `build_value` maps them to F32/F64/U32/U64 exactly like FL/FD/UL/UV. The display already shows numbers, so display and editor match.
- OB/UN/OW get a new `EditMode::Hex { word: bool }`:
  - The popup shows several lines (like `Multiline`, up to 8 visible rows, scrollable), with 16 bytes or 8 words per line.
  - `Enter` confirms, because line breaks are only cosmetic. Typing accepts hex digits and space; paste accepts whitespace and newlines.
  - On parse, the text is split on whitespace. A byte token may be any even number of hex digits, so a pasted `0A1BFF` works. A word token is 1–4 hex digits.
  - OB/UN store `U8`. OW stores `U16`.
  - An odd byte count for OB/UN is padded with `00` (PS3.5 7.1.1 requires even length), and the hint says so.
  - Recommended: show OW as 16-bit hex words in the tree too (`get_value_string`), so the tree and the editor look the same and endianness never comes up.
- Add `pub fn editability(elem: &TagElement) -> Result<(), String>` in `tag_edit.rs`; app.rs replaces `is_editable_vr` with it. It refuses:
  - group 0x7FE0 ("pixel data elements cannot be edited"; this covers the offset tables and any PixelData);
  - `PixelSequence` values;
  - binary values over `MAX_BINARY_EDIT_BYTES = 4096` ("binary value too large to edit (N bytes, max 4096)");
  - SQ itself ("open the sequence and edit its elements"; changes in phase E).
- Importing or exporting binary values from a file is not part of this task (see open questions).

### D. Elements inside sequence items (`dicom.rs`, `app.rs`)

- Data model (in `dicom.rs`):
  - `pub struct SeqStep { pub tag: Tag, pub item: usize }`
  - `pub struct ElementPath { pub filename: Arc<str>, pub parents: Vec<SeqStep>, pub tag: Tag }`, with `top_level_tag()`, `top_level_source() -> TagSource` and `label()` (e.g. `RequestAttributesSequence[1] › StudyInstanceUID`; the popup shows it as `Path` via `EditContext.path_label`).
  - `TagSource` stays unchanged, so no memory cost for 150k+ nodes and no churn in its constructors.
- Path from the tree: `App::element_path(node_id) -> Option<ElementPath>` walks up from a node that has a source.
  - Each ancestor with a source is a sequence step.
  - The item index is the `sibling_index` of the "Item n" node passed through (a node without a source whose parent has a source), else 0. This matches `read_seq`, the only builder of nested nodes.
  - Check the result with `DicomData::element_at(&path)`: it must exist and have the same tag. Otherwise warn "tree is out of date" (cannot happen in theory).
- Edit flow: Enter → `TagEdit` produces the new *leaf* element. `dicom::with_nested_element(top: &TagElement, parents: &[SeqStep], leaf: TagElement) -> Option<TagElement>` clones the top-level SQ element and goes down with `update_value` + `items_mut()`, then `put`s the leaf into the item. The result is `TagEditCmd::new(filename, old_top, new_top)`. `TagEditCmd` does not change, and undo restores the exact original top-level element, header lengths included.
  - The layout-tag check works automatically: the source given to `refresh_nodes_for` is the top-level SQ tag, so a nested StudyInstanceUID does not rebuild the study tree.
  - Tag order: `refresh_tag_header` recomputes the SQ tag's stats from `distinct_value_key`, which covers sequence content.
  - Image: `refresh_image_dataset` merges the new header, so changes inside functional groups (rescale, VOI) are shown at once.
- Refreshing a nested subtree: `DicomData::refresh_nodes_for` now returns `bool` (false means the structure differs).
  - For a matched top-level node whose value is a sequence, a new `refresh_sequence_nodes(tree, sq_node, seq) -> bool` walks the node children and the items side by side, following the `read_seq` layout, and calls `set_text` on every element node. It returns false if child or item counts differ.
  - On false, `refresh_active_tree` rebuilds (orders 1/4: the same `tree_state` / `replace_tree` / `restore_tree_state` code as the layout branch, moved into a helper `rebuild_keeping_state`), and `refresh_cached_trees` drops that tree.
  - Value edits never change the structure; only phase E does.

### E. Optional: add and delete elements and items

- `TagEditCmd` keeps `old_element`/`new_element`, now as `Option<TagElement>`. `None → Some` adds, `Some → None` deletes. `apply` calls `put_element` or `remove_element`. For nested targets the change is still expressed as a whole top-level SQ replacement, so only the top level can be `None`.
- Keys (free in browse mode today):
  - `a`: add an element. A small popup takes a tag (`(gggg,eeee)` or a dictionary keyword through `StandardDataDictionary::by_name`) and a VR (prefilled from the dictionary, editable for private or unknown tags), then opens the value editor.
  - `a` on an SQ node: append an empty item.
  - `x`: delete the selected element or item. No confirmation, since `u` undoes it.
- Every add or delete changes the structure. The active tree is rebuilt with state restore and the new node selected (looked up by path). File-subtree caches are dropped; tag caches are dropped anyway.
- Refused: group 0002, group 0x7FE0, and deleting (0008,0016)/(0008,0018) (SOP Class/Instance UID), which would break the file.

### UX text (help.rs and README.md, same lines; the help tests check that they match)

- `i  - Edit selected tag (no pixel data; binary values up to 4096 bytes)`
- Edit section: `\  - Separates values of multi-valued elements` and `Enter - … (inserts a newline for LT/ST/UT; confirms hex values)`
- Phase E: `a  - Add element (on a sequence: add item)` and `x  - Delete selected element or item`; footer browse hints unchanged (space is limited).

## Implementation steps

1. **Phase A** (`tag_edit.rs` only, plus one line in app.rs to pass the context)
   1. Add `StringRule`, `string_rule(vr)`, and the checks `validate_da`, `validate_tm`, `validate_dt`, `validate_as`, `validate_ui`, `validate_pn`, `validate_ur`. No regex dependency; parse by hand.
   2. Add `parse_str_values(text, trim, check)` and use it in `build_value` for all string VRs. LT/ST/UT stay single-valued and joined with `\r\n`.
   3. Extend `accepts_char`: in `SingleLine` use `rule.allowed` and accept `\` when `multi_valued`. Uppercase CS and AS input in `handle_key_event`/`handle_paste` before filtering.
   4. Add `EditContext` and `TagEdit::with_context`. Check the charset in `try_commit`. app.rs `switch_to_edit_mode` builds the context from (0008,0005).
   5. Update `vr_hint`, help/README edit lines and the TODO items.
2. **Phase B** (`app.rs`): remove the sort-order guard in `switch_to_edit_mode`, add the tag-header warning, update help/README.
3. **Phase C**
   1. In `tag_edit.rs`: add `EditMode::Hex`, hex `initial_text`/formatting, `parse_hex_bytes`/`parse_hex_words`, the OF/OD/OL/OV mappings, `editability()`, `MAX_BINARY_EDIT_BYTES`, and make `render` show several lines for `Hex`.
   2. In `app.rs`: use `editability()` instead of `is_editable_vr`.
   3. In `dicom.rs` (optional): show OW as words in `get_value_string`.
4. **Phase D**
   1. In `dicom.rs`: add `SeqStep`, `ElementPath`, `DicomData::element_at`, `with_nested_element`, `refresh_sequence_nodes`, and the `bool` return of `refresh_nodes_for`.
   2. In `app.rs`: add `element_path`. Replace the nested guard and the old-element lookup in `switch_to_edit_mode` and in the `Mode::Edit` commit with path-based lookup. Move the rebuild code into `rebuild_keeping_state`. Handle the `false` result in `refresh_active_tree`/`refresh_cached_trees`.
   3. Remove the test `nested element must not open the editor` and replace it.
5. **Phase E** (optional, after D): generalize `TagEditCmd` to `Option`s, add the add-element popup (new `src/tag_add.rs` or a first step in `TagEdit`), keys `a`/`x`, structural refresh, help/README.

Dependencies: A, B and C are independent of each other. D builds on C's `editability()`, but only lightly. E needs D.

## Tests (headless, inline `#[cfg(test)]`)

- `tag_edit.rs`
  - Table tests for DA (`20240229` ok, `20230229` fails, `2024.01.01` fails), TM (`23`, `2359`, `235960.123456` ok; `24`, `12:00` fail), DT (with and without offset, `+1500` fails, 27 characters fails), AS, CS (lowercase is uppercased when typed; too long fails), UI (`1.2.03` fails, `1..2` fails, 65 characters fails, `0.1` ok), PN (4 groups fails, 6 components fails), UR (leading space fails), LO 65 characters fails.
  - Multi-value: `CS` `A\B` gives `Strs(["A","B"])` with multiplicity 2. LO `" x\y"` keeps the leading space. `Value 2:` appears in the error.
  - Charset: `Müller` in PN with ISO_IR 6 fails, with ISO_IR 100 and ISO_IR 192 it passes.
  - Hex: format and parse round-trip; `0A1BFF` paste; odd OB count padded; OW words; invalid token gives an error.
  - `editability`: 7FE0 group, size limit, PixelSequence, SQ.
  - Extend `write_and_read_back` round-trips: multi-valued CS/DA/PN, OB/OW/OF/OD/OL/OV/UN values (VR, VM and bytes kept).
- `app.rs`
  - Order 2 and 3: press `i` on an element node → `Mode::Edit`; type and press Enter → value changed, node texts equal `tree_sorted_by_tag` (order 2); undo/redo. `i` on a tag header gives the warning.
  - Nested, using `app_with_nested_study_instance_uid` (extend it with a 2-item sequence and a nested sequence):
    - editing the nested UID changes only the item value (the top-level StudyInstanceUID is unchanged);
    - node texts equal a fresh `tree_sorted_by_filename` / study tree;
    - undo restores the exact old top-level element (`==`);
    - item 2 of a multi-item sequence goes to `item: 1`;
    - a nested layout tag does not change the study tree hierarchy;
    - cached trees match a fresh build (same pattern as `undo_and_redo_across_cached_orders_match_a_fresh_build`).
  - `element_path` for each node kind (top-level, single item, multi-item, two levels deep).
- `dicom.rs`: `with_nested_element` with a wrong item index gives `None`; `refresh_sequence_nodes` returns false on an item-count mismatch.
- Phase E: add, delete, undo and redo match a fresh build; the selection is on the new node; SOP UIDs cannot be deleted.

## Edge cases

- Values that already break the rules: opening and confirming them unchanged is a no-op. Changing one value of a multi-valued element checks all values (needed for a valid file).
- A LO value with a literal `\` from a non-conforming writer becomes two values after editing. This is acceptable and is how DICOM defines it.
- Editing (0008,0005) itself: check the term with `from_code` (an unknown term is an error). Switching to ISO_IR 6 while non-ASCII values exist will fail at save. Recommended follow-up: check all text elements when the charset is edited.
- Sequence items with their own (0008,0005): use the top-level charset (rare; documented limitation).
- Empty DA/TM/UI is allowed (Type 2 attributes).
- Very large sequences (per-frame functional groups with thousands of frames): `with_nested_element` clones the whole top-level element, and the refresh walks its subtree. This is acceptable because memory is not a concern; the cost is linear in the size of the sequence.
- A sequence with exactly one item has no "Item" node, so its index is 0. An empty item has no children.
- Single-file input in orders 2/3 falls back to the filename tree, so nested editing works there as well.
- Binary: an empty value is allowed. UN values of a known standard tag are still edited as bytes (no VR reinterpretation).
- Edit popup width: hex lines with 16 bytes need 47 columns; narrow terminals scroll horizontally in the text area.

## Touched files and conflict risk

| Phase | Files and functions | Conflict risk |
|---|---|---|
| A | `tag_edit.rs` (`build_value`, `accepts_char`, `edit_mode_for_vr`, `vr_hint`, `TagEdit::with_context`, tests); `app.rs::switch_to_edit_mode` (one line); help/README | Low |
| B | `app.rs::switch_to_edit_mode`; help/README `i` line | Medium with multi-file edit (same function, tag header node) |
| C | `tag_edit.rs` (EditMode, render, `editability`); `app.rs::is_editable_vr`; optional `dicom.rs::get_value_string` (tree texts, tests that compare node texts) | Low/medium |
| D | `dicom.rs` (`refresh_nodes_for` signature, new helpers); `app.rs` (`switch_to_edit_mode`, `Mode::Edit` commit, `refresh_active_tree`, `refresh_cached_trees`, new `element_path`, `rebuild_keeping_state`) | Medium/high with move-series and multi-file edit (refresh paths) |
| E | `app_cmd.rs` (`TagEditCmd` with `Option`s); `app.rs` keys `a`/`x`; new popup | High with anonymization and multi-file edit (`app_cmd.rs`) |

Other open tasks:
- **Multi-file edit**: depends on B (tag order) and should reuse A's validation for start values. Do B before it, or in the same worktree. It shares `app_cmd.rs` (`MacroCmd`) with E.
- **Move series**: rewrites UI/PN/LO attributes, so A's validators are useful. It touches `refresh_nodes_for`/layout rebuilds like D; merge D first or rebase carefully.
- **Anonymization**: needs element deletion and nested paths (D, E). It should reuse `ElementPath`, `with_nested_element` and the `Option` command from E instead of inventing its own.
- **DICOM send**, **compressed decode** (kitty_image only; the 7FE0 block in C stays valid), **cine zlib**: no conflict.
- **visible_nodes performance**: `tree_widget.rs`/render only; low risk. Rebuilds in D and E go through the existing `replace_tree`.
- **Performance B (lazy subtrees)**: `element_path` and `refresh_sequence_nodes` assume subtrees are fully built. With lazy building, subtrees that are not built yet must be skipped (nothing to refresh). Note this in that task.
- Keys `a`/`x` (E): check that anonymization, send and move-series do not claim the same keys.

## Open questions

1. **Strict or lenient validation?** Recommendation: strict errors for new values, with unchanged values left alone. An optional "force" key can come later if real files need it.
2. **OW display and edit as 16-bit words or as bytes?** Recommendation: words in both the editor and the tree, which avoids host-endian byte display.
3. **Binary size limit and import/export from a file?** Recommendation: 4096 bytes, read-only above that. Leave import/export (e.g. ICC profiles, private blobs) for a later task.
4. **Sequence path derived from the tree, or stored in `TagSource`?** Recommendation: derived from the tree (no memory cost, small diff). Storing it (`parents: Option<Arc<[SeqStep]>>`) is the fallback if Performance B makes the tree layout less reliable.
5. **Non-ASCII without a fitting Specific Character Set:** reject, or set (0008,0005)=ISO_IR 192 automatically (a second element change, so a `MacroCmd`)? Recommendation: reject with a hint now; auto-set later together with multi-file edit's `MacroCmd`.
6. **Add/delete elements and items (phase E) in scope now?** Recommendation: yes, as a separate later phase after D, with keys `a`/`x` and no confirmation (undo exists).
7. **VM checks (e.g. ImageType needs ≥ 2 values)?** dicom-dictionary-std 0.8 has no VM data. Recommendation: skip VM checks for now.
8. **Order 3: should an edited tag that no longer differs disappear right away?** Recommendation: no, keep it until the next rebuild (today's behaviour).
9. **Accept legacy formats (`HH:MM:SS`, `YYYY.MM.DD`) when typed?** Recommendation: no, they are retired in the standard.

## Kurzfassung (Deutsch)

- Ziel: `i` bearbeitet alle sinnvollen Tags, und jede Änderung ergibt einen gültigen DICOM-Wert. Aufgeteilt in fünf Phasen (A–E), die einzeln mergebar sind.
- **A**: String-VRs behalten Mehrfachwerte (`\` trennt, `Strs` statt einem `Str`). Prüfung nach PS3.5 6.2: DA/TM/DT, AS, CS, UI, AE, PN, UR, Längen. Zeichensatz-Prüfung gegen (0008,0005), Umlaute bei ISO_IR 6 gehen also nicht. Alles harte Fehler; unverändert bestätigen bleibt ein No-op.
- **B**: Bearbeiten in Sortierung 2/3 ist fast nur das Entfernen einer Sperre. Commit und Refresh können das schon. Tag-Header-Knoten bleiben für die Mehrfach-Datei-Bearbeitung reserviert.
- **C**: OF/OD/OL/OV laufen als Zahlenlisten über die vorhandenen Modi. OB/UN als Hex-Bytes, OW als 16-Bit-Hex-Wörter, bis 4096 Byte. Gruppe 7FE0 und Pixel-Sequenzen nie.
- **D**: Elemente in Sequenz-Items. Der Pfad wird aus dem Baum abgeleitet (kein Speicher-Mehraufwand). Gespeichert wird weiter als Austausch des ganzen Top-Level-SQ-Elements über den bestehenden `TagEditCmd`, also mit exaktem Undo. Der Baum wird an Ort und Stelle aktualisiert, bei Strukturänderung neu gebaut.
- **E** (optional): Elemente und Items hinzufügen/löschen (`a`/`x`). Dafür bekommt `TagEditCmd` `Option`-Werte.
- Konflikte: B/D mit Mehrfach-Datei-Bearbeitung und Serie verschieben (`switch_to_edit_mode`, Refresh). E mit Anonymisierung (`app_cmd.rs`). Senden, komprimiertes Dekodieren und Cine sind unkritisch.
- Offene Entscheidungen, jeweils mit Empfehlung: strikte Prüfung, OW als Wörter, 4096-Byte-Grenze ohne Datei-Import, Pfad aus dem Baum, Umlaute ohne passenden Zeichensatz ablehnen, Phase E später, keine VM-Prüfung.
