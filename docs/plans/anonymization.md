# Anonymization / De-identification (DICOM PS3.15 Annex E)

Goal: de-identify loaded datasets following the DICOM PS3.15 Annex E Attribute Confidentiality Profiles. The Basic Application Level Confidentiality Profile comes first. The selectable options come later: Retain Safe Private, Retain UIDs, Retain Device Identity, Retain Institution Identity, Retain Patient Characteristics, Retain Longitudinal Temporal Information with Full Dates or with Modified Dates, and Clean Descriptors. The user can de-identify the whole load, a series/study/directory (the files below the selected node) or a single file. The change runs as one undoable `AppCmd` on the in-memory headers. The user reviews the result in every sort order and with the image, then saves it with `w`. Pixel data is never changed. Clean Pixel Data and Clean Recognizable Visual Features are out of scope.

## Current state

- `DicomData` (`src/dicom.rs`) holds `datasets_by_filename: BTreeMap<String, Arc<FileDicomObject<InMemDicomObject>>>`. Each entry holds only the header, i.e. the elements before PixelData, because files are read with `read_until(PIXEL_DATA)`. `dicom_obj_for_source_mut` does copy-on-write through `Arc::make_mut`.
- Saving (`DicomData::save_file`): `full_dataset` merges the in-memory header with **every element `>= (7FE0,0010)` read from disk** (`with_pixel_data_of`). As a result, private groups after PixelData (for example GE `7FE1`), the Digital Signatures Sequence `(FFFA,FFFA)` and `(FFFC,FFFC)` padding currently go straight from disk into the written file. De-identification must filter this tail (see Design §8).
- `AppCmd` (`src/app_cmd.rs`): `TagEditCmd` changes one top-level element. `MacroCmd` exists but is unused. `App::execute_cmd`/`undo_cmd`/`redo_cmd` call `invalidate_image`.
- Tree refresh: `App::refresh_nodes_for(source)` bumps `prebuild.generation` and refreshes or drops cached trees for **one tag of one file**. Nothing yet handles a change to many tags in many files.
- There is no multi-select. Tree nodes carry `file: Option<Arc<str>>` (file subtree start) and `source: Option<TagSource>` (element nodes; in tag order these carry the file key). There is no series marker on hierarchy nodes.
- dicom-rs 0.8 (checked in `~/.cargo/registry`):
  - `dicom-dictionary-std 0.8.1` has every tag constant needed: `PATIENT_IDENTITY_REMOVED (0012,0062)`, `DEIDENTIFICATION_METHOD (0012,0063)`, `DEIDENTIFICATION_METHOD_CODE_SEQUENCE (0012,0064)`, `LONGITUDINAL_TEMPORAL_INFORMATION_MODIFIED (0028,0303)`, `BURNED_IN_ANNOTATION (0028,0301)`, `RECOGNIZABLE_VISUAL_FEATURES`, `ENCRYPTED_ATTRIBUTES_SEQUENCE`, `ORIGINAL_ATTRIBUTES_SEQUENCE`. The dictionary comes from DCMTK's `dicom.dic`. It contains **no** confidentiality-profile data.
  - `dicom-core::ops` (`AttributeOp`/`AttributeAction::{Remove, Empty, Set, ReplaceStr, …}`) works on single selectors only: no masks, no recursion into every sequence item. It does not fit the profile walker.
  - There is **no UID generator** in 0.8 (nor in the 0.10 crates in the registry). `uuid`, `getrandom` and `rand` are not in `Cargo.lock`.
  - Useful APIs: `InMemDicomObject::{retain, take_element, put, remove_element, private_element, iter}`, `DataElement::items_mut()` for sequence items, `FileDicomObject: DerefMut`, `meta_mut()`, `FileMetaTable.media_storage_sop_instance_uid` (pub field), `update_information_group_length()`.

## Design

### 1. UX

- New key `A` (browse mode, free) opens the **Anonymize popup**: `Mode::Anonymize(Box<AnonymizeDialog>)`, a module like `tag_edit.rs`.
- Target, shown as the first line:
  - default: the files below the selected node. The root means all files. A directory, patient, study or series node means its files. A file node or any node inside a file means that file. A tag-order series or tag-header node means the files of that series.
  - `a` toggles "all loaded files".
  - The line shows the count, e.g. `Target: series "CT Thorax" – 214 files`.
- Option checklist: `j`/`k` move, `Space` toggles. Phase 1 shows only "Basic Profile (always)". Phase 2 adds Retain Safe Private, Retain UIDs, Retain Device Identity, Retain Institution Identity, Retain Patient Characteristics, Retain Long. Full Dates, Retain Long. Modified Dates (mutually exclusive with Full Dates; adds a date-offset field) and Clean Descriptors (see Open questions). Clean Structured Content, Clean Graphics and Clean Pixel Data are listed greyed out as "not supported".
- Optional "Pseudonym" text field (empty by default). If set, it is used for PatientName and PatientID instead of an empty value. This conforms: `Z` allows a dummy value.
- Warnings in the popup before applying:
  - number of target files with `BurnedInAnnotation = YES`;
  - number of US/SC/XC/ES/OT files where the attribute is missing;
  - number of files with `RecognizableVisualFeatures = YES`;
  - "Originals are overwritten when saving with `w`".
- `Enter` applies and `Esc` cancels. Afterwards the footer shows `Anonymized N files (M UIDs remapped) – w to save, u to undo`.
- Entries in `help.rs` **and** `README.md` (same section and line), for `A` and the popup keys.

### 2. Profile/options model (`src/deid.rs`)

```rust
pub enum Action { D, Z, X, K, C, U }          // resolved, single
pub enum RawAction { D, Z, X, K, C, U, ZD, XZ, XD, XZD, XZUStar }   // as in the table
pub struct DeidOptions { retain_safe_private, retain_uids, retain_device_identity, retain_institution_identity,
                         retain_patient_characteristics, dates: DateMode /* Remove | Full | Shift(i32 days) */,
                         clean_descriptors, pseudonym: Option<String> }
pub struct Rule { tag: TagPattern, basic: RawAction, safe_private: Option<RawAction>, uids: Option<..>, device: Option<..>,
                  institution: Option<..>, patient_chars: Option<..>, full_dates: Option<..>, modified_dates: Option<..>,
                  clean_desc: Option<..>, clean_struct: Option<..>, clean_graph: Option<..> }
pub enum TagPattern { Exact(Tag), Masked { group: u16, group_mask: u16, elem: u16, elem_mask: u16 } }
```

- Lookup: exact rules are sorted by tag and found by binary search. The few masked rules (`50xx,xxxx`, `60xx,3000`, `60xx,4000`, `gggg,eeee` private, …) are checked linearly after that. All of this happens behind `fn rule_for(tag) -> Option<&Rule>`.
- Resolving one tag: start with `basic`. For each enabled option whose column is non-empty, take that action. If two enabled options both have a column for the tag, **K beats C beats the basic action**. Check this against the E.3 text during implementation. Then reduce composites to a single action (§3).
- Tags with no rule are kept (K), and the walker recurses into them if they are sequences.

### 3. Action codes and composites

Without IOD/module-type knowledge, a composite resolves to its IOD-safest member. Privacy is equal within a composite (removing and emptying hide the same information), so only IOD validity decides:

| Table | Resolved | Reason |
|---|---|---|
| `D` | D | dummy value of the same VR (see below); for SQ: keep it and clean the items recursively |
| `Z`, `X/Z` | Z | zero length (SQ: zero items); keeps Type 2 attributes valid. If a pseudonym is set and the tag is PatientName/PatientID, use the pseudonym |
| `Z/D`, `X/D`, `X/Z/D` | D | keeps Type 1 attributes valid |
| `X` | X | remove |
| `K` | K | keep; SQ: recurse |
| `C` | C | Clean Descriptors without cleaning logic means keep plus a "needs review" list (see Open questions); dates with the Modified Dates option: shift |
| `U`, `X/Z/U*` | U | remap every UID value through the shared map (§4). For an SQ (the `*` case, e.g. referenced sequences): keep it and recurse, so nested UIDs get remapped too |

Dummy values for `D`, by VR:

| VR | Dummy value |
|---|---|
| `PN` | `ANONYMIZED` |
| `LO SH LT ST UT UC` | `ANONYMIZED` (cut to the VR's maximum length) |
| `CS` | `ANONYMIZED` cut to 16 characters |
| `DA` | `19000101` |
| `TM` | `000000` |
| `DT` | `19000101000000` |
| `AS` | `000D` |
| `DS IS` | `0` |
| `UI` | remapped UID (as U) |
| `US SS UL SL FL FD` | 0 |
| `AE` | `ANONYMIZED` |
| binary or `UN` | remove (X), since a dummy cannot be produced safely |

### 4. UID remapping

- `UidMap { map: HashMap<String, String> }` lives in `App` (`deid_uids`) for the whole session. Anonymizing series A now and series B later still keeps the shared Study/Frame of Reference UIDs consistent.
- `map.entry(old_trimmed).or_insert_with(new_uid)`: the same input UID gives the same new UID in every file, every tag and every nesting depth. That covers `ReferencedSOPInstanceUID` inside `ReferencedSeriesSequence`/`SourceImageSequence`, `FrameOfReferenceUID`, `ReferencedFrameOfReferenceUID`, and so on. Multi-valued UI elements are mapped value by value. Empty values stay empty.
- `new_uid()`: `format!("2.25.{}", uuid::Uuid::new_v4().as_u128())`. This adds the dependency `uuid = { version = "1", default-features = false, features = ["v4"] }`. Put it in a small `src/uid.rs` (the move-series task needs it too).
- The command stores the finished new headers, so redo is deterministic. Undo does not shrink the map (harmless, and re-applying stays consistent).
- File meta: `meta.media_storage_sop_instance_uid` is set to the new `SOPInstanceUID` (the same map entry). `source_application_entity_title`, `sending_…`, `receiving_…`, `private_information_creator_uid` and `private_information` are set to `None`. Then `update_information_group_length()` is called. The transfer syntax and the SOP class are unchanged.

### 5. Where the attribute table comes from

- Source: the official DocBook XML of PS3.15, `https://dicom.nema.org/medical/dicom/<edition>/source/docbook/part15/part15.xml`.
  - `table_E.1-1` gives the attributes with the Basic Profile column and the 10 option columns.
  - `table_E.3.10-1` gives the Safe Private Attributes (creator string, `(gggg,xxee)`, VR).
- Generator: `tools/gen_deid_table.py`, Python 3 stdlib only (`xml.etree`), run by a developer **offline from a downloaded XML file** (`python3 -I tools/gen_deid_table.py part15.xml > src/deid_table.rs`). No network access and no build script at runtime or build time. This adds no Cargo dependency.
- Output: a checked-in `src/deid_table.rs` with an `// @generated by tools/gen_deid_table.py from PS3.15 <edition>; do not edit` header, `#[rustfmt::skip]`, `pub const EDITION: &str = "2026d";`, `pub static RULES: [Rule; N]` (exact rules sorted, masked rules in a second array) and `pub static SAFE_PRIVATE: [SafePrivate; M]`.
- Edition: the current edition at implementation time (e.g. 2026d), recorded in `EDITION` and written into DeidentificationMethod. Updating means re-running the script and reviewing the diff.
- Parser notes:
  - Tags contain `x` wildcards, which become masks.
  - Cells may hold footnote markers or line breaks; normalize whitespace.
  - Skip the "In Std Comp IOD" and "Retd." columns.
  - Fail loudly when the column header count is not 15.

### 6. Private tags, curves, overlays, other content

- Private elements (odd group, including creators `(gggg,0010-00FF)`) are removed. With Retain Safe Private, the walker keeps an element only if its block's creator (looked up through `(gggg,00xx)`) and element match `SAFE_PRIVATE`. The creator element is kept whenever at least one element of its block is kept. Private elements inside sequences are handled the same way.
- Curves `(50xx,xxxx)` and Overlay Data/Comments `(60xx,3000/4000)` follow their table rules (X in Basic). Clean Graphics is not supported, so they are always removed. Other overlay attributes (rows/columns/origin) stay as the table says.
- Pixel data (`7FE0,0010`), Float/Double Float Pixel Data and their encapsulation are never touched. `BurnedInAnnotation`/`RecognizableVisualFeatures` are **not** changed, since we cannot claim the pixels are clean. The popup only warns.
- Added to every processed top-level dataset:
  - `PatientIdentityRemoved = YES`
  - `DeidentificationMethod` (LO 1-n, at most 64 characters per value, split into values): `"dcmtagger PS3.15 E Basic Profile <EDITION>"` plus one value per option
  - `DeidentificationMethodCodeSequence`: items with CodingSchemeDesignator `DCM`, CID 7050 codes:
    - 113100 Basic
    - 113111 Retain Safe Private
    - 113110 Retain UIDs
    - 113109 Retain Device Identity
    - 113112 Retain Institution Identity
    - 113108 Retain Patient Characteristics
    - 113106 Full Dates
    - 113107 Modified Dates
    - 113105 Clean Descriptors
  - `LongitudinalTemporalInformationModified`: `REMOVED` (basic), `UNMODIFIED` (full dates) or `MODIFIED` (shift).
- `EncryptedAttributesSequence`/`OriginalAttributesSequence` are removed (as the table says). Storing originals encrypted is out of scope.

### 7. Dates

- Basic: dates and times follow the table (mostly Z/X/D).
- Retain Long. Full Dates: `K` for the attributes with a value in that column.
- Retain Long. Modified Dates: for attributes whose column is `C`:
  - `DA` and the date part of `DT` move by a fixed number of days. The user enters the offset; the default is a random −3650…−365 days shown in the field and editable. The offset is the same for all files of the operation, so intervals between studies stay intact.
  - `TM` stays unchanged, and the timezone suffix of a `DT` is kept.
  - Unparseable values become the `D` dummy.
  - Multi-valued elements are shifted value by value.
- Per-patient offsets are an open question.

### 8. Output and saving (recommendation)

Recommendation: change the data **in place, in memory, as one undoable command**, saved with the existing `w`. This matches the house style (AppCmd, undo, review in the TUI, atomic write, "changed on disk" check). An "export to directory" step comes later (Phase 3) as a general *Save modified files to…* feature, which the DICOM-send task can reuse.

Required change to `full_dataset`/`save_file`: `DicomData` gets `tail_filters: HashMap<String, Arc<DeidSpec>>` (`DeidSpec` = options + `Arc<UidMap>` snapshot). When a file has an entry, `with_pixel_data_of` passes the disk elements `> (7FE0,0010)` (and `7FE0,0010` itself untouched) through the same walker. That removes private `7FE1`, `(FFFA,FFFA)` and `(FFFC,FFFC)`. The command sets and clears the entry in `execute`/`undo`. The image (`load_image_dataset`) uses the same path, so the shown data matches what gets saved.

### 9. Command, tree cache, sort orders, image

- `ReplaceHeadersCmd { label, files: Vec<(String, Arc<Dataset> /*old*/, Arc<Dataset> /*new*/)>, tail: Option<Arc<DeidSpec>> }` in `app_cmd.rs`. It is generic, so multi-file edit and move series can reuse it.
  - `execute`/`undo` swap the Arcs through the new `DicomData::replace_header(key, Arc<Dataset>) -> Option<Arc<Dataset>>`. This is O(files) and needs no deep copies; the user explicitly said memory is not a concern.
  - Both mark the files in `modified_files` (as `TagEditCmd` does) and call `refresh_image_dataset` for the shown file.
  - Then `App::refresh_all_trees()`.
- New `App::refresh_all_trees()`:
  1. bump `prebuild.generation`;
  2. drop all `tree_cache` entries (`drop_in_background`);
  3. rebuild the active tree: in study/filename order through `tree_state()` + `replace_tree(build)` + `restore_tree_state(&state, true)` (`FileAnchor`s stay valid because file keys do not change); in tag order through `rebuild_tag_tree()`;
  4. `start_prebuild()`.
  Patient, study and series labels change, so a full rebuild is unavoidable.
- The new headers are computed before the command is created (`deid::anonymize_header(&Dataset, &DeidSpec, &mut UidMap) -> Dataset`):
  - Pass 1 runs sequentially and fills the UID map. Pass 2 runs in parallel with `std::thread::scope` (as in `read_headers`) against the read-only map, only if the sequential version takes more than about 1 s on about 11k files (measure with `DCMTAGGER_BENCH_DIR`).
- Target file set: new `TreeWidget::files_below(id) -> BTreeSet<Arc<str>>`. It collects the `file` markers and `source.filename` in the subtree. The root short-circuits to all keys.

## Implementation steps

**Phase 0 – table.**
1. Write `tools/gen_deid_table.py`.
2. Download PS3.15 XML locally, generate and check in `src/deid_table.rs` (rules plus safe private). Add a `mod deid_table;`.
3. Add table sanity tests.

**Phase 1 – Basic Profile.**
1. `src/uid.rs` (`new_uid`) and the `uuid` dependency.
2. `src/deid.rs`:
   - `RawAction`/`Action` resolution and `rule_for`;
   - dummy values per VR;
   - recursive walker over `InMemDicomObject`: collect the tags, then `take_element` → transform → `put`; recurse into `items_mut()`;
   - private removal;
   - UID map; file meta update; added identity attributes.
3. Tail filter in `DicomData::full_dataset` (`tail_filters`), `replace_header`.
4. `ReplaceHeadersCmd` and `App::refresh_all_trees`.
5. `AnonymizeDialog` (target line, Basic only, pseudonym field, warnings), `Mode::Anonymize`, key `A`, rendering as a centered popup like the edit popup (hide the image placement while open), help/README.

**Phase 2 – options.**
1. Option checkboxes and column resolution with precedence.
2. Retain Safe Private (SAFE_PRIVATE matching through the creator).
3. Date modes, including the shift with an offset field.
4. Clean Descriptors as decided in Open questions.
5. Show the option codes and texts in DeidentificationMethod(CodeSequence).

**Phase 3 – later.** Export to a new directory, with optional UID-based file names (paths often contain patient names). Clean Graphics (remove `GraphicAnnotationSequence` content). Per-patient date offsets. Clean Pixel Data (needs compressed decode and pixel editing).

## Tests

- Table (`deid_table`): rule count > 500; exact rules sorted with no duplicates. Spot checks:

  | Attribute | Basic action |
  |---|---|
  | PatientName | Z |
  | PatientID | Z |
  | PatientBirthDate | Z |
  | AccessionNumber | Z |
  | SOPInstanceUID | U |
  | StudyInstanceUID | U |
  | ReferencedSOPInstanceUID | U |
  | InstitutionName | X/Z/D (Inst. option K) |
  | StudyDate | Z (Full Dates option K, Modified C) |
  | `(50xx,xxxx)` | X (masked) |
  | `(60xx,3000)` | X (masked) |

  `SAFE_PRIVATE` is not empty.
- `deid` unit tests, built in memory like the existing test dataset helpers in `dicom.rs`:
  - each composite resolves as in the table in §3;
  - dummy values are valid for their VR (lengths, `DA` parses);
  - a nested sequence 3 levels deep with PatientName inside an item is cleaned;
  - `ReferencedSOPInstanceUID` in a nested item maps to the same new UID as the referenced file's `SOPInstanceUID` in a second dataset;
  - multi-valued UI is mapped per value;
  - `meta.media_storage_sop_instance_uid == SOPInstanceUID` after processing;
  - PatientIdentityRemoved, DeidentificationMethod (split at 64 characters), CodeSequence and LongitudinalTemporalInformationModified are present;
  - private elements and creators are removed; with Retain Safe Private a matching element and its creator are kept and a non-matching one in the same block is removed;
  - `UN` elements with a D/U rule are removed;
  - pseudonym replaces PatientName/ID;
  - Phase 2: date shift for `DA`, `DT` with timezone, an invalid date, multi-value; options override basic; precedence K > C.
- Tail filter: build a file with PixelData plus `(7FE1,0010)` private plus `(FFFA,FFFA)`. Check that `full_dataset` with a filter returns identical PixelData bytes and neither of the other two. Without a filter the output is unchanged (regression guard for normal saves).
- App tests (headless, temp copy of `testdata/test.dcm`/`test2.dcm`, like the existing save tests):
  - `A` opens the popup;
  - `Enter` on the root anonymizes all files;
  - the study-order tree shows the new labels; cached trees are dropped and the generation is bumped;
  - `u` restores headers (`Arc::ptr_eq` with the old ones) and `r` re-applies the identical new UIDs;
  - target = a file node changes only that file;
  - `w` writes, and a re-read file has the new UIDs, no PatientName value and identical PixelData;
  - a second anonymize of another subtree in the same session reuses the Study UID mapping;
  - `help.rs` ↔ README sync tests pass.

## Edge cases

- **Sequences:** recurse into every item of every SQ that is kept (no rule, K, D, U*). Z gives an SQ with zero items, X removes it. Recursion uses the same rules at every depth, so nested references are handled because the UID map is global.
- **Nested or external references:** files outside the target set that reference target UIDs (e.g. a presentation state or SR in another series) keep the old UIDs. The popup notes this when the target is not "all".
- **PixelData untouched:** the header never contains it. The tail filter skips `(7FE0,0010)` and processes only what follows. The Float/Double Float Pixel Data and Pixel Data Provider URL rules come from the table.
- **File meta:** MediaStorageSOPInstanceUID must equal the new SOPInstanceUID. If SOPInstanceUID is missing but meta has one, map the meta UID through the same map. Recompute the group length.
- **Added attributes:** PatientIdentityRemoved, DeidentificationMethod, DeidentificationMethodCodeSequence and LongitudinalTemporalInformationModified are always top level, and existing values are replaced. When re-anonymizing, append to DeidentificationMethod instead of replacing? Recommendation: replace, keep it simple.
- Trim trailing `\0`/space before the UID map lookup. Leave invalid UIDs (non-digit) mapped as opaque strings.
- **SpecificCharacterSet** is kept. Dummy values are ASCII, so they work under every character set.
- Files without PixelData (SR, KO, PR): the header is the whole file. The SR content tree is handled by recursion. TextValue / Clean Structured Content follow the table, so free-text content items are cleaned by their rules (e.g. X for `TextValue` in basic if listed). Otherwise they are listed as a limitation.
- Directory and file names may contain patient names; the in-place approach cannot fix that. Phase 3 export solves it. Mention this in the popup and README.
- `SortOrder::Study` "Unknown …" buckets: emptied PatientName/ID end up there (or under the pseudonym). This is expected.
- Anonymizing during cine/image mode: `A` is only available in browse mode; `stop_playback` runs first.
- Header files modified on disk after loading: `w` still refuses with "changed on disk" (unchanged behaviour).
- About 11k files: the command holds about 2 × header memory at most (old Arcs are shared). This is fine per the user.

## Touched files and conflict risk

| File | Change | Conflict risk / dependency |
|---|---|---|
| `src/deid.rs`, `src/deid_table.rs`, `src/uid.rs`, `tools/gen_deid_table.py` | new | none |
| `src/anonymize_dialog.rs` (new), `src/theme.rs` (popup styles) | new UI | low |
| `src/app_cmd.rs` | `ReplaceHeadersCmd` | **Multi-file edit** (MacroCmd) and **Move series** want the same bulk command, so define it once. Whoever lands first owns it; the others reuse it |
| `src/app.rs` | `Mode::Anonymize`, key `A`, `refresh_all_trees`, `deid_uids` | medium: every open task touches `handle_key_event`/`Mode`. `refresh_all_trees` is shared with multi-file edit and move series. **Performance B** (lazy subtrees) would change `files_below`/rebuild; not planned now |
| `src/dicom.rs` | `replace_header`, `tail_filters` in `full_dataset`/`with_pixel_data_of` | medium: **Compressed decode** and **DICOM send** read through `full_dataset`; send benefits (sends what gets saved). **Editing all tag types (SQ editing)** adds sequence paths to `TagSource`; no direct overlap |
| `src/tree_widget.rs` | `files_below` | low; **visible_nodes performance** touches rendering parts of this file |
| `src/help.rs`, `README.md` | key docs | low, but every task adds lines; rebase carefully |
| `Cargo.toml`/`Cargo.lock` | `uuid` | low |
| `kitty_image.rs` | none | **cine zlib** unaffected |

Suggested order: implement independently. If multi-file edit or move series is merged first, rebase onto its bulk command and refresh helper instead of adding a second one. `src/uid.rs` is useful for move series (new Study UID).

## Open questions

1. **Output: in place vs new directory?** Recommendation: in place, undoable, saved with `w` (Phase 1), with a clear warning in the popup. Add "export to directory" in Phase 3 (also fixes identifying path names).
2. **Composite resolution without IOD knowledge** (X/Z → Z, X/D, Z/D, X/Z/D → D, X/Z/U* → U plus recursion)? Recommendation: yes, the IOD-safe choice with equal privacy.
3. **New dependency `uuid` (v4) for `2.25.` UIDs?** Recommendation: yes. The alternative without a dependency (SipHash with a random `RandomState` key) is weaker and hackier.
4. **Table generator in Python (stdlib) vs a Rust example plus an XML crate?** Recommendation: a Python script in `tools/`, generated source checked in. It adds no Cargo dependency, has no runtime or network needs, and is run once per edition.
5. **Clean Descriptors:** the cleaning cannot be automated. Recommendation: Phase 2 offers it as "keep descriptors plus list them for manual review" (popup list after applying, editable with `i`). The option code goes into DeidentificationMethodCodeSequence only when the option is enabled. Alternative: do not offer it at all.
6. **Option precedence when two enabled options disagree:** recommendation K > C > basic. Verify against the PS3.15 E.3 text.
7. **Date shift:** one offset per operation, or per patient? Recommendation: one per operation (simple, keeps intervals across patients). Per patient later.
8. **Pseudonym field for PatientName/ID:** recommendation: yes, optional, empty by default.
9. **Clean Pixel Data / Recognizable Visual Features / Clean Graphics / Clean Structured Content:** recommendation: out of scope; warn on BurnedInAnnotation.

## Kurzfassung (Deutsch)

- Neue Taste `A` öffnet einen Anonymisieren-Dialog. Ziel sind die Dateien unter dem gewählten Knoten (Root = alle, Serie, Datei); mit `a` lassen sich alle Dateien wählen.
- Phase 1: Basic Profile nach PS3.15 Tabelle E.1-1. Die Tabelle wird per Python-Skript offline aus dem offiziellen DocBook-XML generiert und als `src/deid_table.rs` eingecheckt, mit Edition-Konstante.
- Phase 2: Optionen (Retain Safe Private, UIDs, Device, Institution, Patient Characteristics, Full/Modified Dates mit Tages-Offset, Clean Descriptors als „behalten + Review-Liste“). Clean Pixel/Graphics/Structured Content sind out of scope.
- Composites werden IOD-sicher aufgelöst: X/Z→Z, X/D/Z/D/X/Z/D→D, X/Z/U*→U plus Rekursion. Sequenzen werden immer rekursiv bereinigt, private Tags entfernt.
- Eine UID-Map pro Sitzung gilt über alle Dateien und Verschachtelungen (`2.25.<uuid v4>`, neue Abhängigkeit `uuid`). MediaStorageSOPInstanceUID im File Meta wird nachgezogen.
- PatientIdentityRemoved=YES, DeidentificationMethod(+CodeSequence, CID 7050) und LongitudinalTemporalInformationModified werden gesetzt. BurnedInAnnotation bleibt unverändert, der Dialog warnt nur.
- Ausführung als ein undo-fähiges `ReplaceHeadersCmd` (Arc-Swap der Header), danach `refresh_all_trees` (Generation erhöhen, Cache verwerfen, aktiven Baum mit Zustand neu bauen). Gespeichert wird in-place mit `w`.
- Wichtig: `full_dataset` übernimmt aktuell alles ab PixelData von der Platte. Für anonymisierte Dateien filtert ein Tail-Filter private Tags (z. B. 7FE1), FFFA und FFFC; PixelData selbst bleibt unangetastet.
- Konfliktpotenzial: Multi-File-Edit und Move-Series brauchen dasselbe Bulk-Command und denselben Refresh, also nur einmal bauen. `full_dataset` wird auch von DICOM-Send und Compressed-Decode genutzt.
- Offene Entscheidungen (mit Empfehlung): in-place statt Export (Export später), `uuid`-Crate, Python-Generator, Clean Descriptors, ein Datums-Offset pro Vorgang, optionales Pseudonym.
