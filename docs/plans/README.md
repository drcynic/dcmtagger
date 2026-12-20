# Implementation concepts

One concept per larger open task in `TODO.md`. Each file covers the current state, the design, the implementation steps,
tests, edge cases, touched files with conflict risk, and open questions. Every open question needs a user decision
before implementation starts.

**Status (2026-12-20):** the user approved all recommendations in the concepts, the cross-cutting decisions below
and the key assignment. The `uuid` crate is used for UIDs. Send UX amendment: see `dicom-send.md`, "Approved amendment".

| Concept | Task |
| --- | --- |
| [multi-file-edit.md](multi-file-edit.md) | Set a tag in many files at once (same value, start + step, slice position) |
| [edit-all-tag-types.md](edit-all-tag-types.md) | String VR validation and multi-values, editing in orders 2/3, binary VRs, sequence items, add/delete |
| [move-series.md](move-series.md) | Move series/files to another patient or study |
| [anonymization.md](anonymization.md) | De-identification per PS3.15 Annex E |
| [dicom-send.md](dicom-send.md) | C-STORE/C-ECHO to configured receivers, TLS/mTLS |
| [compressed-decode.md](compressed-decode.md) | Decode RLE/JPEG (later JPEG 2000 etc.) for the image panel |
| [visible-nodes-performance.md](visible-nodes-performance.md) | Viewport-only rendering with incremental visible-row counts |
| [cine-upload.md](cine-upload.md) | Faster cine upload: single write, zlib, downscaling, optional shm |

## Cross-cutting decisions (approved 2026-12-20)

- **Shared batch command:** multi-file edit, move series and anonymization all need "many element changes, one undo
  step, one tree refresh, insert/remove support". Only one such command should exist: element changes with
  `Option<TagElement>` old/new values, plus one batched refresh (`refresh_after_batch`: bump the generation, drop or
  refresh the cached trees, rebuild the active tree with its state restored, restart the prebuild). The first of these
  tasks to land introduces it; the others reuse it.
- **UID generator:** move series and anonymization need new UIDs (`2.25.<128-bit random>`), so add one shared
  `src/uid.rs` using the `uuid` crate (v4).
- **Keys (browse mode):** these override the keys proposed in the individual concepts:
  - `m`: multi-file edit popup
  - `x`: mark files for moving (cut); `p` / `P`: move into the study / to the patient as a new study; `Esc`: clear the mark
  - `A`: anonymize popup
  - `s`: send popup
  - `a` / `d`: add / delete element or item (edit-all-tag-types phase E; `a` in image mode stays "reset window")
- **Element paths into sequences** (edit-all-tag-types phase D) should be reused by anonymization instead of a second
  mechanism.

## Suggested scheduling

Wave 1, low mutual conflict, can run in parallel:
- visible-nodes-performance (`tree_widget.rs`)
- compressed-decode (`kitty_image.rs`, new `pixel_codec.rs`)
- dicom-send phase 1 (new modules, small `app.rs` hooks)
- edit-all-tag-types phases A + C (`tag_edit.rs`)
- multi-file-edit (introduces the shared batch command)

Wave 2, after the shared batch command is in `main`:
- move-series
- anonymization
- edit-all-tag-types phases B, D, E
- cine-upload (after compressed-decode, both change `kitty_image.rs`)
- dicom-send phases 2 + 3
