# Move series/files to another patient or study

Goal: let the user move one series, several series, a whole study or single files to another patient or study. The move rewrites the Patient module and study-level attributes of every affected file in memory. It is one command, so one `u` undoes it and one `r` redoes it. The tree regroups right away and `w` saves the files as usual. Values are copied from a reference file of the target, so the moved files match the target exactly. When the move needs a new Study or Series Instance UID (moving to a new study, or splitting a study or series), the UID is generated (`2.25.<uuid-as-decimal>`).

## Current state

- `app_cmd.rs`: `AppCmd { execute, undo }`. `TagEditCmd { filename, old_element, new_element }::apply` does `put_element`, `refresh_image_dataset`, `refresh_nodes_for(source)`, `modified_files.insert` and `info`. It only replaces elements that already exist; it cannot insert or remove one. `MacroCmd<Cmd>` exists but is unused (`_new`).
- `app.rs:App::refresh_nodes_for` runs **once per element**: it bumps `prebuild.generation`, calls `refresh_cached_trees` and `refresh_active_tree` (a `STUDY_LAYOUT_TAGS` tag means a full rebuild in order 4, `rebuild_tag_tree` in orders 2/3, and dropped caches), then `start_prebuild`. `MacroCmd<TagEditCmd>` over N files × M tags would rebuild the tree N×M times, so it is not usable here.
- `dicom::DicomData::refresh_nodes_for` only updates the text of existing element nodes. Adding or removing an element changes the file subtree, so the tree must be rebuilt.
- `dicom.rs:group_by_patient` sets the hierarchy: patient key = PatientID, else PatientName; study = StudyInstanceUID; series = SeriesInstanceUID. `add_patient_nodes` / `add_study_nodes` / `add_series_nodes` create hierarchy nodes **with no kind marker**. In the compact layout one node can stand for patient+study+series. File nodes carry `TreeNode.file`.
- `dicom.rs:STUDY_LAYOUT_TAGS` lists the tags that change grouping. `DicomData::dicom_obj_for_source_mut` does copy-on-write through `Arc::make_mut`. `save_file` writes one file at a time (header from memory, pixel data from disk).
- `app.rs`: `tree_state` / `restore_tree_state` (`FileAnchor`), `replace_tree`, `rebuild_tag_tree`, `drop_in_background`, `start_prebuild`, `execute_cmd` / `undo_cmd` / `redo_cmd` (each calls `invalidate_image`). `quit_confirmation_pending` is the existing "press again" pattern. `StatusLine` is cleared on every key press. `app_title` shows `● N modified`.
- Free keys in Browse: `m`, `p`, `P`, `x`, `y`, `Esc`, among others. `Esc` does nothing in Browse.
- `dicom-dictionary-std 0.8.1` has all the tags needed. Note the spelling `OTHER_PATIENT_I_DS_SEQUENCE`.
- `dicom-object 0.8.2` tracks `charset_changed` when SpecificCharacterSet is put or removed, and re-encodes strings when writing.
- No UID generator and no `rand`/`uuid` dependency yet.

## Design

### UX (cut/paste style, sort orders 1 and 4)

| Key | Mode | Action |
|---|---|---|
| `m` | Browse | Mark all files below the selected node as the move source: hierarchy node → all files below; file node or a node inside it → that file; directory node (order 1) → all files below. `m` on a node with the same file set unmarks. |
| `p` | Browse, mark set | Move the marked files **into the study** of the selected node (target study). |
| `P` | Browse, mark set | Move the marked files **to the patient** of the selected node, as a **new study**. |
| `Esc` | Browse, mark set | Clear the mark. |

- **Confirmation (press again, like `Q`):** the first `p`/`P` checks everything and shows a warning like `Move 120 files (Series 3 CT) into Study 2024-01-02 Thorax · Doe^John (ID 1)? Press p again to confirm`. Any other key cancels. `move_confirmation_pending: Option<MoveKind>` is taken at the start of `handle_key_event`, like `quit_confirmation_pending`. The target node id is not stored: the second press re-resolves the selected node.
- **Persistent indicator:** `app_title` shows ` ✂ 120 files marked ` (orange, like `● modified`), because status messages are cleared on every key.
- **Footer while a mark is set:** prepend `("p", "into study")`, `("P", "new study")`, `("esc", "unmark")`. Normal Browse hints are unchanged otherwise. Add `("m", "move")` after `("i", "edit")`.
- **Help / README:** add a new section `Move:` / `### Move` after `Edit`, with the same lines in both:
  ```
    m                    - Mark files below the selected node for moving (sort orders 1 and 4; again to unmark)
    p                    - Move marked files into the study of the selected node (press twice)
    P                    - Move marked files to the patient of the selected node as a new study (press twice)
    Esc                  - Clear the move mark
  ```
- **Order restriction:** `m`/`p`/`P` only work in sort orders 1 and 4 (`has_file_subtrees`). Otherwise warn `moving currently only possible in sort orders '1' and '4'`. Order 4 is the natural one; order 1 is allowed for file and directory selection. A single-file input warns `moving needs a directory`.
- **After the move:** the mark is cleared. The status shows `Moved 120 files into <study label>: <k> attributes changed, w to save`. The node holding the first moved file is selected and its ancestors are opened: the parent of the file node (the series node) if the selection was a hierarchy node, else the file anchor.

### Mark data model

`move_mark: Option<MoveMark { files: Vec<Arc<str>>, label: String }>`, stored as file keys, not node ids, because trees get rebuilt. The label is the selected node text, truncated. A new `TreeWidget::files_below(id) -> Vec<Arc<str>>` does a DFS that stops at file nodes, in tree order. Edits do not invalidate the mark. Files that disappear do not exist (files are never unloaded).

### Target resolution (`p`)

1. `target_files = files_below(selected)`, minus the marked files.
2. All of them must share one non-empty StudyInstanceUID. Otherwise:
   - `select a single study as target`, or
   - `target study has no StudyInstanceUID`.
   - Empty after removing the marked files: `already in this study` / `select a target outside the marked files`.
3. Reference file = first of `target_files` in tree order (lowest InstanceNumber).

`P` works the same way, but the files must share one patient key (PatientID, else PatientName, using the same logic as `group_by_patient`). An unknown patient is refused with `target patient has no PatientID/PatientName`.

### Attribute sets (new consts in `dicom.rs`)

- **`PATIENT_MODULE_TAGS`** (PS3.3 C.7.1.1, top level):
  - PatientName, PatientID, IssuerOfPatientID, IssuerOfPatientIDQualifiersSequence, TypeOfPatientID, OtherPatientIDsSequence, OtherPatientNames
  - PatientBirthDate, PatientBirthTime, PatientSex, QualityControlSubject, ReferencedPatientSequence, ReferencedPatientPhotoSequence
  - EthnicGroup, EthnicGroupCodeSequence, PatientComments
  - PatientSpeciesDescription, PatientSpeciesCodeSequence, PatientBreedDescription, PatientBreedCodeSequence, BreedRegistrationSequence
  - ResponsiblePerson, ResponsiblePersonRole, ResponsibleOrganization
  - PatientIdentityRemoved, DeidentificationMethod, DeidentificationMethodCodeSequence
- **`STUDY_MODULE_TAGS`**, made of:
  - General Study (C.7.2.1): StudyInstanceUID, StudyDate, StudyTime, ReferringPhysicianName, ReferringPhysicianIdentificationSequence, ConsultingPhysicianName, ConsultingPhysicianIdentificationSequence, StudyID, AccessionNumber, IssuerOfAccessionNumberSequence, StudyDescription, PhysiciansOfRecord, PhysiciansOfRecordIdentificationSequence, NameOfPhysiciansReadingStudy, PhysiciansReadingStudyIdentificationSequence, RequestingServiceCodeSequence, ReferencedStudySequence, ProcedureCodeSequence, ReasonForPerformedProcedureCodeSequence
  - Patient Study (C.7.2.2): AdmittingDiagnosesDescription, AdmittingDiagnosesCodeSequence, PatientAge, PatientSize, PatientSizeCodeSequence, PatientWeight, PatientBodyMassIndex, MeasuredAPDimension, MeasuredLateralDimension, MedicalAlerts, Allergies, SmokingStatus, PregnancyStatus, LastMenstrualDate, AdditionalPatientHistory, Occupation, PatientState, AdmissionID, IssuerOfAdmissionIDSequence, ServiceEpisodeID, ServiceEpisodeDescription, IssuerOfServiceEpisodeIDSequence, ReasonForVisit, ReasonForVisitCodeSequence, PatientSexNeutered

**Copy rule per tag:** if the reference file has the tag, the destination gets a clone of it. If the reference lacks it, the destination's element is **removed**. This way the moved files match the target exactly, and an old patient name cannot survive in an optional tag.

### Move semantics

- **`p` (into an existing study):** apply `PATIENT_MODULE_TAGS` and `STUDY_MODULE_TAGS` from the reference file.
- **`P` (new study for the target patient):**
  - Apply only `PATIENT_MODULE_TAGS` from the reference file. The study attributes (date, description, accession, …) stay with the moved files.
  - StudyInstanceUID, for each distinct source StudyInstanceUID: if **all** loaded files of that study are marked, keep the UID (a whole study moves to another patient). Otherwise generate **one** new UID per source study, so the files stay grouped together.
  - Files without a StudyInstanceUID all get one shared new UID.
- **Series split rule (`p` and `P`):** for each source SeriesInstanceUID that is only partly marked, the moved files get one new SeriesInstanceUID. A series UID never ends up under two studies.
- **Unchanged:** SOPInstanceUID, file meta (MediaStorageSOPInstanceUID), FrameOfReferenceUID and series-level references.
- **No-op:** files whose resulting elements are all equal to their current ones produce no change. If nothing changes at all, show `nothing to change` and push nothing.
- **UIDs:** `dicom::new_uid() -> String` returns `"2.25." + u128` (PS3.5 B.2). The 128 bits come from two `std::hash::RandomState` hashers fed with nanos, pid and an atomic counter. No new dependency (see open question 2). The planner gets the generator as `&mut dyn FnMut() -> String` so tests are deterministic.

### Planning function (pure, in `dicom.rs`)

```rust
pub enum MoveTarget<'a> { IntoStudy { reference: &'a str }, NewStudy { reference: &'a str } }
pub struct ElementChange { pub filename: Arc<str>, pub tag: Tag, pub old: Option<TagElement>, pub new: Option<TagElement> }
impl DicomData {
    pub fn plan_move(&self, files: &[Arc<str>], target: MoveTarget, new_uid: &mut dyn FnMut() -> String) -> Result<Vec<ElementChange>, String>;
}
```

It only returns entries where `old != new`. "Complete study/series" is decided from `datasets_by_filename`.

### Command / undo

- New `BatchEditCmd { label: String, changes: Vec<ElementChange> }` in `app_cmd.rs`, implementing `AppCmd` directly:
  - **execute:** put or remove `new` for each change through `dicom_obj_for_source_mut` (`put_element` / `remove_element`).
  - **undo:** the same with `old`, in reverse order.
  - **then, once:** `app.refresh_after_batch(&changed_files)`, `modified_files.extend`, and one `info`.
- Why not `MacroCmd<TagEditCmd>`: it refreshes per element and cannot insert or remove elements. `MacroCmd` can stay for the multi-file edit task, or that task can also use `BatchEditCmd` (see Touched files).
- **`App::refresh_after_batch(files)`:**
  1. Bump `prebuild.generation`.
  2. Drop the whole `tree_cache` (`drop_in_background`), because structure and layout change.
  3. Rebuild the active tree: orders 1/4 use `tree_state` → `replace_tree(build_tree)` → `restore_tree_state(.., true)`; orders 2/3 use `rebuild_tag_tree`.
  4. `refresh_image_dataset(f)` for the shown file if it is among the changed files.
  5. `start_prebuild`.

  This is one build per execute/undo/redo. For about 11k files that costs one order-4 build, which is acceptable.
- **Selection fix-up:** `execute_cmd` / `undo` / `redo` are generic, so the move-specific selection step lives in `BatchEditCmd` as an optional `select_file: Option<Arc<str>>`. `refresh_after_batch` takes it and selects the parent series node in order 4, or keeps the anchor.

### Saving

No change. `w` saves `modified_files` one after the other. Files changed on disk are refused per file, as today. The UI blocks during a large save (see open question 4).

### Character set

The values are decoded strings in memory. If a copied text value is non-ASCII and the destination's SpecificCharacterSet differs from the reference file's:
- If the destination has no SpecificCharacterSet or `ISO_IR 6`, also copy the reference's SpecificCharacterSet, as an extra `ElementChange`.
- Otherwise refuse with `character sets differ (ISO_IR 100 vs ISO_IR 192) in <file>`.

dicom-object then re-encodes the strings on write (`charset_changed`). A test checks this round trip.

## Implementation steps

1. `dicom.rs`: add `PATIENT_MODULE_TAGS`, `STUDY_MODULE_TAGS`, `new_uid()`, `ElementChange`, `MoveTarget`, `plan_move` (copy rule, UID rules, charset rule) and a helper `patient_key(dataset)`, factored out of `group_by_patient` and reused there.
2. `tree_widget.rs`: add `files_below(id)`.
3. `app_cmd.rs`: add `BatchEditCmd` (execute/undo through a shared `apply(changes, use_new)`).
4. `app.rs`:
   - `refresh_after_batch`
   - fields `move_mark` and `move_confirmation_pending`
   - methods `mark_for_move`, `clear_move_mark`, `move_marked(kind, confirmed)` (resolve target → `plan_move` → confirm → `execute_cmd(Box::new(BatchEditCmd{..}))`)
   - keys `m` / `p` / `P` / `Esc` in `Mode::Browse`
   - footer hints, title indicator
5. `help.rs` and `README.md`: add the `Move` section with identical lines.
6. `AGENTS.md`: Data Flow gets a "Move" item, Core Types list `BatchEditCmd`. `TODO.md`: tick the task.
7. Run fmt, clippy and tests.

## Tests

All headless and inline.

**`dicom.rs`** (`dir_data_from` + `study_dataset`, extended with PN/DA/LO tags):
- `plan_move_into_study_copies_patient_and_study_attributes`: the target values arrive; a tag missing in the reference is removed in the destination.
- `plan_move_into_same_study_is_empty_or_refused`.
- `plan_move_new_study_keeps_uid_for_complete_study_and_generates_one_for_partial`, using a deterministic `new_uid` closure (`"1.2.3.1"`, `"1.2.3.2"`, …).
- `plan_move_partial_series_gets_new_series_uid`: moving a single file.
- `plan_move_multiple_source_studies_keep_their_grouping` (`P`).
- `plan_move_skips_unchanged_elements`.
- `plan_move_refuses_differing_charsets_with_non_ascii_values`, and copies SpecificCharacterSet when the destination has none.
- `new_uid_is_valid`: starts with `2.25.`, ≤ 64 chars, digits only, two calls differ.
- After applying a plan, `tree_sorted_by_study` shows the moved series under the target study (`outline`).

**`tree_widget.rs`:**
- `files_below_returns_files_in_tree_order_and_stops_at_file_nodes`.

**`app.rs`** (`temp_copy_of_testdata` / `new_app` with test.dcm and test2.dcm, two patients; or `App::new` with an in-memory `DicomData` via a `#[cfg(test)] pub(crate)` constructor):
- `m_then_p_twice_moves_file_into_other_study`: one patient/study node remains, both files are modified, the selection is on the moved file's series.
- `p_once_only_warns_and_other_key_cancels`.
- `move_undo_redo_matches_fresh_build`: reuse `assert_matches_fresh_build` and `visit_all_orders`; the cache is used again afterwards.
- `move_is_one_undo_step`: one `u` restores all datasets (compare elements).
- `move_refused_in_tag_order` and `move_refused_without_mark` / `esc_clears_mark`.
- `title_shows_marked_count` and `footer_shows_move_hints_when_marked`.
- `moved_files_save_and_reload`: `w`, then `DicomData::load` again, the attributes persist.
- `help.rs` drift tests cover the new section automatically.

## Edge cases

- **Marked set includes the target node's files** (for example a patient node marked and one of its studies picked): `target_files` excludes the marked files; refuse if none are left.
- **Marked files span several patients or studies:** `p` merges them all into the target study. `P` keeps one group per source study.
- **Target study files disagree among themselves** (for example different PatientBirthDate): the first file wins and becomes the standard for all.
- **"Complete study/series" only knows loaded files:** files of the same study outside the loaded directory are not seen. Document this in the README line or the help.
- **Same SeriesInstanceUID already in the target study:** the files merge into that series. This is acceptable.
- **Undo after a save:** undo reverts in memory and marks the files modified again (same as `TagEditCmd`).
- **External changes:** a file changed on disk between move and save is refused at save as today; the other files are saved.
- **Index paths inside file subtrees** can shift when elements are inserted or removed. An anchored selection may land on a neighbouring element. This is acceptable.
- **Shown image** belongs to a moved file: `refresh_image_dataset` keeps the pixel data, and `invalidate_image` reloads it.
- **Copied sequences** (for example OtherPatientIDsSequence) are cloned as a whole. References inside other sequences, such as RequestAttributesSequence (0040,0275) with AccessionNumber/StudyInstanceUID, ReferencedStudySequence in series-level items and private tags, are **not** rewritten. Mention this in the help text and as an open question.
- **Large moves** (thousands of files × about 15 changed tags): only a few `ElementChange`s per file, so memory is fine. Exactly one tree rebuild per execute/undo/redo.

## Touched files and conflict risk

| File | Functions / areas | Conflict risk |
|---|---|---|
| `src/dicom.rs` | new consts, `new_uid`, `plan_move`, `ElementChange`; `group_by_patient` (extract `patient_key`) | medium: **anonymization** also needs a UID generator and batch changes; reuse `new_uid` and `ElementChange` |
| `src/app_cmd.rs` | new `BatchEditCmd` | **high with multi-file edit (MacroCmd)**: both need "many changes, one refresh". Agree that whichever lands first adds `BatchEditCmd` + `refresh_after_batch` and the other reuses them. Anonymization should reuse them too. |
| `src/app.rs` | `handle_key_event` (Browse arm), `render_footer`, `app_title`, new fields, `refresh_after_batch`, move methods, tests | medium: everyone adds keys and footer hints (multi-file edit, editing all tag types, anonymization, DICOM send). Merge conflicts are textual and local. |
| `src/tree_widget.rs` | `files_below` (additive) | low; **visible_nodes performance** and **Performance B** (lazy subtrees) touch this file. Performance B must keep file nodes materialized (it does) and keep anchors working after `refresh_after_batch`. |
| `src/help.rs`, `README.md` | new `Move` section | low-medium (other tasks add lines, so take care with section order) |
| `AGENTS.md`, `TODO.md` | docs | low |

No interaction with compressed decode, cine zlib or DICOM send (`kitty_image.rs` and networking are untouched). Recommended order: this task or multi-file edit first, so it defines `BatchEditCmd`; anonymization after both.

## Open questions

1. **Command type:** add a new `BatchEditCmd` with insert/remove support and a single refresh, or extend `MacroCmd` with deferred refresh? *Recommendation:* `BatchEditCmd`. Plain `MacroCmd<TagEditCmd>` rebuilds per element and cannot remove tags. `MacroCmd` can be deleted once multi-file edit also uses `BatchEditCmd`.
2. **UID root:** `2.25.<random u128>` from std, or add the `uuid` crate (v4), or an organization root? *Recommendation:* `2.25.` from std `RandomState` (no new dependency, standard-conformant). Switch to `uuid` if anonymization needs it anyway.
3. **Partial series move** (single files): generate a new SeriesInstanceUID, refuse, or keep the UID? *Recommendation:* new SeriesInstanceUID per split source series, so the data stays consistent.
4. **Saving many files** blocks the UI (sequential, reads pixel data). Add progress or parallel saving now? *Recommendation:* not in this task. Add a TODO item "parallel save with progress" if it becomes annoying.
5. **Confirmation:** press `p`/`P` twice, or a popup with a summary? *Recommendation:* press twice (no new `Mode`, so fewer conflicts). Undo exists as a safety net.
6. **Missing tags:** remove destination tags that the reference lacks, or keep them? *Recommendation:* remove, so the files match the target and no old patient identity is left behind.
7. **Extra modules:** also copy the Clinical Trial Subject/Study modules (0012,xxxx) and rewrite RequestAttributesSequence? *Recommendation:* no for now. List them as known limitations.

## Kurzfassung (Deutsch)

- Ablauf: `m` markiert alle Dateien unter dem gewählten Knoten (Serie, Studie, Patient oder Einzeldatei). Danach auf das Ziel gehen. `p` verschiebt in die Studie des Zielknotens, `P` legt beim Zielpatienten eine neue Studie an. Bestätigt wird durch zweimaliges Drücken, `Esc` hebt die Markierung auf.
- Nur in Sortierung 1 und 4. Eine Anzeige im Titel (`✂ N files marked`) und eigene Footer-Hinweise sind sichtbar, solange etwas markiert ist.
- Patient-Modul (C.7.1.1) und Studien-Attribute (General Study C.7.2.1 + Patient Study C.7.2.2) werden aus der ersten Datei der Zielstudie kopiert. Tags, die dort fehlen, werden in den verschobenen Dateien entfernt.
- `P`: Bei einer kompletten Studie bleibt die StudyInstanceUID, bei einer Teilmenge gibt es eine neue UID pro Quellstudie. Wird eine Serie nur teilweise verschoben, bekommen die verschobenen Dateien eine neue SeriesInstanceUID.
- UIDs werden als `2.25.<zufällige 128 Bit>` erzeugt, ohne neue Abhängigkeit.
- Neuer Befehl `BatchEditCmd` (kann Tags einfügen und entfernen) statt `MacroCmd<TagEditCmd>`: ein Undo-Schritt und genau ein Tree-Rebuild. Gecachte Bäume werden verworfen und im Hintergrund neu gebaut.
- Die Planungslogik `plan_move` in `dicom.rs` ist eine reine Funktion und ohne UI testbar. Zeichensatz-Konflikte bei Nicht-ASCII-Werten werden abgelehnt oder durch Mitkopieren von SpecificCharacterSet gelöst.
- Gespeichert wird wie bisher mit `w`, nacheinander. Paralleles Speichern mit Fortschrittsanzeige wäre eine spätere Option.
- Konfliktrisiko: hoch mit „Multi-file edit“ (gemeinsamer `BatchEditCmd`, wer zuerst fertig ist, legt ihn an), mittel mit Anonymisierung (nutzt `new_uid` und `BatchEditCmd` mit). Sonst gibt es nur lokale Konflikte in `handle_key_event`, im Footer und bei Hilfe/README.
- Offene Entscheidungen: Befehlstyp, UID-Root, Umgang mit Teil-Serien, Bestätigung, ob fehlende Tags entfernt werden, Zusatzmodule. Zu jedem Punkt steht oben eine Empfehlung.
