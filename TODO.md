# TODO

Open tasks for dcmtagger. Work on them following `.agents/skills/work-on-task/SKILL.md`; items being worked on are marked
`(in progress: <worktree>)`. Add new ones at the end of the matching section.

## Open

- [ ] Fix formatting of multiline strings (e.g. Institution Address in `local_testdata/spine-phantom`)
- [ ] Additional sort order by study/series, not only file-based
- [ ] Multi-file edit, e.g. set Slice Location for a whole series in one go (start value + offset)
  - [ ] Use the prepared but unused `MacroCmd` (`app_cmd.rs`) for batch edits across a series
- [ ] Support editing of all tag types (larger task, sub-items from code analysis of `tag_edit.rs`, to be refined):
  - [ ] Binary VRs (`OB`, `OD`, `OF`, `OL`, `OV`, `OW`, `UN`), currently blocked
  - [ ] Sequences (`SQ`), currently blocked
  - [ ] Multi-valued elements (VM > 1, backslash-separated)
  - [ ] Validation for `IS` (currently plain single-line text)
  - [ ] Validation for date/time VRs (`DA`, `TM`, `DT`)
  - [ ] Validation for `AT`, `PN`, `UI`, `AS`, `CS` and other string VRs with format rules
  - [ ] Editing in tag sort orders (`2`/`3`), currently only in filename sort order
- [ ] Improved image preview with zoom, pan and window/level support
  - [ ] Replace the crude 8-bit reduction (`v / 16`) with proper window/level
  - [ ] Set `shown_image_id` so the image is not re-uploaded every frame (also fixes the message in `toggle_images`)
- [ ] Multi-frame support in image preview
  - [ ] No `unwrap()` panics in the image render path (`COLUMNS`/`ROWS`/`uint16_slice()`) on 8-bit, compressed or (in progress: dcmtagger-image-unwrap)
        multi-frame data, or with `--skip-pixel-data`
- [ ] `tree_sorted_by_tag`: remove `to_int::<i32>().unwrap()` on `NUMBER_OF_FRAMES` (in progress: dcmtagger-frames-unwrap)
- [ ] Keep help text (`help.rs`) and `README.md` in sync; key `I` is missing in both (in progress: dcmtagger-help-sync)
- [ ] Performance: `visible_nodes()` traverses the whole visible tree on every render (problematic for >150k nodes)
- [ ] Edit popup starts with the truncated display value (`get_value_string`, >80 chars + `...`); saving unchanged writes (in progress: dcmtagger-edit-popup-truncation)
      the truncated value back to the file (data loss)
- [ ] `dicom_obj_and_path_for_filename` and `tree_sorted_by_filename` decide folder vs. single file via `path.is_dir()` at save time; if the loaded
      folder was removed/renamed, saving writes to the folder path instead of failing. Remember the input type at load time
- [ ] `read_dataset` names files with non-UTF-8 filenames `"unknown"`; several such files overwrite each other and saving
      writes to `<dir>/unknown`

## Done

- [x] No crash/panic on invalid files in the data folder (e.g. `.DS_Store`); skip them and report instead
- [x] `get_value_string`: `&value_str[..77]` can panic on a non-char boundary with multibyte UTF-8
- [x] `save_modified_files` must not clear `modified_files` if writing failed
