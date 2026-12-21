# A simple DICOM tag viewer

## Usage

```
dcmtagger [OPTIONS] <INPUT_PATH>
```

`<INPUT_PATH>` is a DICOM file or a directory; a directory is loaded recursively (symlinked directories are not followed).
Hidden files and directories (name starting with `.`) and `DICOMDIR` files are ignored; other files that are not DICOM are skipped
and reported. Only the headers are kept in memory; the pixel data of a file is read when its image is shown or it is saved.

```
  -d, --debug                   Enable debug mode (also shows debug messages in the footer and upload stats in the image title)
      --image-transport <MODE>  Image upload: zlib-compressed (auto) or direct [default: auto] [possible values: auto, direct, zlib]
  -h, --help                    Print help
  -V, --version                 Print version
```

Images are sent zlib-compressed by default. If a terminal shows no image, try `--image-transport direct`. During cine playback, frames
are downscaled to the pixel size they are shown at (if the terminal reports its pixel size).

## Key bindings

### Global

```
  Q                    - Quit (press twice to discard unsaved changes)
  1                    - Sort tree by directory and filename
  2                    - Sort tree by tags per series
  3                    - Sort tree by tags per series, only showing tags with different values
  4                    - Sort tree by patient/study/series (compact); press again to toggle all levels
  i                    - Edit selected tag; on a tag header or a node with several files: set a tag in many files
  a                    - Add an element next to the selection (on a sequence: add an empty item)
  d                    - Delete the selected element or sequence item
  A                    - Anonymize the files below the selected node (DICOM PS3.15 Basic Profile and options)
  w                    - Save modified files (nodes changed since loading or saving are shown in yellow)
  D                    - Show all unsaved changes, by file or by tag (Enter jumps to the element)
  s                    - Send files to a DICOM receiver (C-STORE)
  u                    - Undo last edit
  r                    - Redo last edit
  I                    - Toggle image display (Kitty graphics protocol)
  o                    - Toggle DICOM overlays (60xx) on the image
  /                    - Enter search mode
  ?                    - Show help
```

### Tree view browsing

```
  Enter/Space          - Toggle expand/collapse
  j/↓/ctrl+n           - Move down visible tree structure over all hierarchy levels
  k/↑/ctrl+p           - Move up visible tree structure over all hierarchy levels
  h/←                  - Collapse node or move to parent
  l/→                  - Expand node or move to first child
  H/shift+←            - Move to parent
  L/shift+→            - Move to first child (expand if collapsed)
  J/shift+↓            - Move to next sibling (same level)
  K/shift+↑            - Move to previous sibling (same level)
  g                    - Move to first element
  G                    - Move to last element
  0/^                  - Move to first sibling
  $                    - Move to last sibling
  c                    - Collapse current node and siblings
  e                    - Expand current node and siblings
  E                    - Expand current node recursively
  C                    - Collapse current node recursively

  ctrl+u               - Move half page up
  ctrl+d               - Move half page down
  ctrl+f/page-down     - Move page down
  ctrl+b/page-up       - Move page up

  n                    - Search for next occurrence if search text present
  N                    - Search for previous occurrence if search text present

  Tab                  - Enter image mode (when an image or a series grid is shown)
  ,/.                  - Previous/next frame of a multi-frame image
```

### Search

```
  any text             - Search incrementally (case-insensitive) while typing
  Esc                  - Leave and clear search text
  Backspace            - Leave and clear search text if it is empty
  Enter                - Leave and keep search text
```

### Edit

Values are checked against their VR (DICOM PS3.5 6.2): format (DA, TM, DT, AS, CS, UI, PN, ...), length per value and the characters the file's Specific Character Set (0008,0005) can represent.
OB/UN values are edited as hex bytes, OW values as 16-bit hex words and OF/OD/OL/OV values as numbers (binary values up to
4096 bytes; pixel data cannot be edited). Confirming an unchanged value changes nothing.
Person names (PN) get one field per component (family, given, middle name, prefix, suffix); the value is joined with `^`
without trailing empty components. A name with several values or ideographic/phonetic groups (`=`) is edited as raw text.
In the tag orders (`2`/`3`) select the element node of a file below the tag header (`i` on the header opens the
multi-edit). Elements inside sequence items are edited in place; undo restores the whole sequence.

For a top-level element (not SQ or binary) the popup has a Scope row: `This file`, its series, its study and the
directory/hierarchy node above the file (scopes with the same files are offered once). `Tab` focuses it; choosing a wider
scope continues in the multi-edit for that element and scope with the value typed so far (a multi-line value stays in
this file), and choosing `This file` there returns to the editor.

`a` asks for the tag (`(gggg,eeee)` or a keyword, followed by the VR if the dictionary does not know the tag) and then
opens the editor with an empty value; a sequence (SQ) is added empty. The element goes into the dataset or sequence item
that contains the selection (on a file or group node: the dataset, on an "Item n" node: that item). `a` on a sequence
adds an empty item to it. `d` deletes the selected element or item without asking (`u` undoes it); SOP Class UID and SOP
Instance UID cannot be deleted.

```
  Esc                  - Leave and discard changes
  Enter                - Leave and apply changes (inserts a newline for LT/ST/UT; confirms hex values)
  alt+Enter            - Leave and apply changes for LT/ST/UT
  Tab/shift+Tab        - Next/previous field: scope (if offered) and value (person names: each component)
  ↑/↓                  - Next/previous person name (PN) component field
  ←/→/h/l/Space        - On the scope: series, study or subtree continue in the multi-edit with the value
  \                    - Separates values of multi-valued elements
```

### Multi-edit

The multi-edit sets one top-level tag in many files at once. From the Scope row of the editor the tag comes from that
element and the scope is the chosen one (still switchable); `i` on a tag header (sort orders 2 and 3) opens it for the
whole series; `i` on any other node without an element (file, group, directory, patient, study, series, root) opens it
with the tag typed in (`gggg,eeee` or a keyword such as `SliceLocation`) and the
scope is the files below the node. Keywords are found case-insensitively and fuzzy (`pat id` finds PatientID); the popup
shows the chosen match and others to choose from with `↑`/`↓` or `ctrl+n`/`ctrl+p`; the same applies to `a`. Modes: the same value for all files, a sequence (start + step, ordered by
InstanceNumber, tree order or slice position; text VRs put `{n}` where the counter goes) or the slice position
(ImagePositionPatient projected onto the normal of ImageOrientationPatient, for DS/FL/FD). For numeric elements with
several values (e.g. ImagePositionPatient) start and step have one `\`-separated value each (start: the first file's
value, step: zeros). Person names are entered per component as in the editor; `{n}` works in any component. Files without the tag get it
added unless "Add missing" is off. The preview shows every file with its old and new value; files whose value does not
change are skipped.

```
  Tab/shift+Tab        - Next/previous field (a person name has one per component)
  ←/→/h/l/Space        - Change the focused choice (scope, mode, order, add missing); scope This file: back to edit
  ↑/↓/page-up/down     - Scroll the preview
  j/k                  - Scroll the preview (outside text fields)
  ctrl+n/ctrl+p        - Scroll the preview down/up (also in text fields)
  ↑/↓/ctrl+n/ctrl+p    - In the tag field: choose among the matching keywords (also when adding with a)
  Enter/Tab            - In the tag field: take the chosen keyword (selected again when refocused)
  Enter                - Apply to all listed files as one undo step (blocked while a file shows an error)
  Esc                  - Leave and discard changes
```

### Move

`x` marks the files below the selected node (a patient, study, series, directory or single file) for moving; the title
shows how many are marked. Then select a node of the target: `p` moves the marked files into its study, `P` to its patient
as a new study. The first press shows what will happen, the second one moves; any other key cancels. The move is one undo
step and `w` saves the files as usual.

To move several nodes together, collect them first: `v` adds the selected node to the selection (or removes it), `V`
starts a block that follows the cursor and `V` again adds all nodes of the block. Selected nodes are highlighted and the
title shows their count; `x` then marks the files below all of them. Nodes inside a file (groups, elements) cannot be
selected. Marking, selecting and moving work in sort orders 1 and 4 of a directory.

The Patient module (PS3.3 C.7.1.1) and, for `p`, the General Study and Patient Study modules (C.7.2.1, C.7.2.2) are
copied from the first file of the target; tags that file lacks are removed from the moved files. With `P` a study keeps
its StudyInstanceUID only if all its loaded files move, otherwise it gets a new one (`2.25.<uuid>`); a series that moves
only partly gets a new SeriesInstanceUID. Only loaded files count. SOPInstanceUID, FrameOfReferenceUID, references inside
other sequences (e.g. RequestAttributesSequence), the Clinical Trial modules and private tags are not changed.

```
  v                    - Add the node to the selection or remove it (patients, studies, series, directories, files)
  V                    - Start a block selection; moving extends it, V again adds the block to the selection
  x                    - Mark files below the selected nodes, else below the cursor, for moving (again to unmark)
  p                    - Move marked files into the study of the selected node (press twice)
  P                    - Move marked files to the patient of the selected node as a new study (press twice)
  Esc                  - Clear the block, else the selection, else the move mark
```

### Anonymize

`A` de-identifies the files below the selected node (the root means all files; in sort orders 2 and 3 whole series) following
the DICOM PS3.15 Annex E Basic Application Level Confidentiality Profile, with the table generated from the standard (edition in
DeidentificationMethod). Options: Retain Safe Private, Retain UIDs, Retain Device Identity, Retain Institution Identity, Retain
Patient Characteristics, Retain Longitudinal Temporal Information with Full Dates or with Modified Dates (all dates shifted by one
offset in days, random by default; times are kept) and Clean Descriptors (descriptors are kept and listed for manual review).
An optional pseudonym replaces PatientName and PatientID. UIDs are replaced by new `2.25.` UIDs, consistently across files,
nested references and later runs in the same session; private elements are removed unless retained as safe. The change is
one undo step in memory and overwrites the originals only when saved with `w`. Pixel data is never changed (burned-in
annotations are only warned about), and file and directory names stay as they are.

```
  j/k/↑/↓/Tab          - Move between target, options and fields
  Space/←/→            - Toggle the focused option, or the target between selection and all files
  a                    - Toggle the target between selection and all loaded files
  Enter                - Anonymize the target as one undo step
  Esc                  - Leave without changes (after applying: any key closes the review list)
```

### Modifications

`D` lists every unsaved change since loading or the last save: changed elements (`old → new`), added (`+`) and removed (`-`)
elements, changes inside sequence items (by item, if the item count stayed the same; else the whole sequence), file meta
changes and anonymized elements after PixelData (only noted, they are filtered on save). The list is the difference between
the saved state and the data in memory, so it shows what `w` would write; after undo it shows the net change. By file
lists the files (expanded up to 20 files) with their changes; by tag (`t`) groups all files with a change of the same tag and
shows the most frequent `old → new` values. The selected row shows the full old and new value at the bottom. `Enter` on a
change selects the element in the tree of the active sort order; a removed element selects the item or file that contained
it, and an element the sort order does not show (e.g. in sort order 3) selects a node of its file with a warning.

```
  j/k/↑/↓              - Move (ctrl+d/u/f/b, page-up/down and g/G as in the tree)
  Enter                - Expand/collapse a file or tag row; on a change: jump to its element in the tree
  Space/h/l            - Toggle/collapse/expand the file or tag row (h on a change: back to its row)
  t                    - Group by file or by tag (one row per tag with its files and old → new values)
  /                    - Filter rows by tag, keyword, file or value (Enter keeps, Esc clears the filter)
  Esc/D/q              - Close (reopening keeps the view until the data changes)
```

### Image

Image mode (`Tab`) controls the image panel; `Q`, `?`, `I` and `o` keep working. Zoom, window and (for multi-frame images) the frame and the playback rate are shown in the panel title.
Playback runs at 1 to 60 fps (default 10) and stops when image mode is left, the help is opened or images are toggled off.
A window changed with `H`/`J`/`K`/`L` is kept for further files of the same series and for all frames of a file. Window/level only applies to monochrome images; for palette color, RGB and YBR images the W/L keys show a hint instead.
Overlays (Overlay Plane Module, groups 6000–601E) are drawn over the windowed image in yellow, cyan, magenta and green (by group),
per frame for multi-frame overlays; "overlay" in the panel title marks an image with overlays. Embedded overlays (retired) are
shown for uncompressed monochrome images only.
A node holding several series (a study, a patient, or a directory; not the root) shows a grid of thumbnails, one per series
(its middle image) labeled with series number, modality, description and image count. Thumbnails are read in the
background right after startup (up to a 64 MiB cache) and, for those not read yet, once the selection stays on the node;
series without pixel data show "no image", files above 256 MiB are skipped. In image mode the grid has a cursor; `Enter` selects that series in the tree and shows its image.
Supported transfer syntaxes: uncompressed (native and encapsulated), RLE Lossless, JPEG Baseline, JPEG Extended (8 bit only), JPEG Lossless
and JPEG Lossless SV1. Other compressed images (e.g. JPEG 2000, JPEG-LS) show "Image not supported" with the transfer syntax name.

```
  h/←/l/→              - Pan left/right (when zoomed in)
  k/↑/j/↓              - Pan up/down (when zoomed in)
  +/=/-                - Zoom in (+/=) or out (-), at most down to fit
  z                    - Reset zoom and pan
  H/L                  - Decrease/increase window width
  J/K                  - Decrease/increase window level (center)
  a                    - Reset window to the dataset window (or min/max)
  o                    - Toggle DICOM overlays (60xx)
  Space                - Play/stop a multi-frame image (loops)
  ,/.                  - Previous/next frame; slower/faster while playing
  Home/End             - First/last frame
  h/j/k/l/arrows       - Grid: move the cursor between the series
  PageUp/PageDown      - Grid: previous/next page
  Enter                - Grid: show the series under the cursor
  Tab/Esc              - Leave image mode
```

### Send

`s` opens the send popup (see [Sending to DICOM receivers](#sending-to-dicom-receivers)). The last used receiver and the
selected node (or else the selected file) are preselected, so a single `Enter` starts sending.

```
  j/k/↑/↓              - Select the receiver (the last used one is preselected)
  Tab/shift+Tab        - Next/previous scope: selected file, selected node, modified files, all files
  Enter                - Send the scope to the selected receiver
  t                    - Test the selected receiver (C-ECHO)
  a                    - Add a receiver (form: Tab/shift+Tab field, ←/→ TLS mode, Enter save, Esc cancel)
  e                    - Edit the selected receiver
  d d                  - Delete the selected receiver (press d twice)
  r                    - Show the results of the last send
  x                    - Cancel the running send (progress view)
  Esc/q                - Close (a running send continues, s shows its progress)
```

### Help

```
  j/↓                  - Scroll down
  k/↑                  - Scroll up
  ?/q/Esc              - Close help
```

## Sending to DICOM receivers

dcmtagger sends files to DICOM storage SCPs (storescp, Orthanc, a PACS, …) with C-STORE and tests them with C-ECHO.
It sends what you see: the header in memory, edited or not, plus the pixel data from disk; saving first is not needed.
A file that changed on disk since it was loaded is not sent. Files are sent one after the other in the background; the
title shows the progress (`⇡ 12/200 → Orthanc local`), and the result goes to the status line. While a send runs, `w`
is blocked and `Q` asks for confirmation.

The stored transfer syntax is proposed first; uncompressed data can also be re-encoded to Explicit or Implicit VR Little
Endian if the receiver does not accept it. Compressed data is only sent as it is.

Receivers are read from a TOML file: `$DCMTAGGER_CONFIG`, else `$XDG_CONFIG_HOME/dcmtagger/config.toml`, else
`~/.config/dcmtagger/config.toml` (also on macOS). Add, edit and delete receivers in the send popup (`a`/`e`/`d`) or
edit the file by hand; the popup changes only the affected receiver in place, so comments and formatting are kept. The
last used receiver is remembered in `state.toml` next to it. Invalid receivers are listed with the reason in the send
popup, the others can still be used.

```toml
calling_ae_title = "DCMTAGGER"         # default for all receivers (default DCMTAGGER)

[[receiver]]
name = "Orthanc local"                 # unique, shown in the popup
ae_title = "ORTHANC"                   # called AE title
host = "127.0.0.1"
port = 4242                            # default 11112
# calling_ae_title = "OTHER"           # optional per-receiver override
# timeout_secs = 30                    # connect/read/write timeout, default 30
# max_pdu = 16384                      # optional maximum PDU length we accept
tls = "off"                            # "off" (default) | "tls" | "mtls"

[[receiver]]
name = "PACS TLS"
ae_title = "PACS"
host = "pacs.example.org"
port = 2762
tls = "tls"
ca = "~/certs/ca.pem"                  # required for tls/mtls: trusted CA certificate(s), PEM
# server_name = "pacs.example.org"     # name the server certificate is checked against, default: host

[[receiver]]
name = "PACS mTLS"
ae_title = "PACS"
host = "pacs.example.org"
port = 2762
tls = "mtls"
ca = "~/certs/ca.pem"
cert = "~/certs/client.pem"            # mtls: client certificate chain, PEM
key = "~/certs/client.key.pem"         # mtls: unencrypted private key (PKCS#8, PKCS#1 or SEC1), PEM
```

With TLS the server certificate must chain to the `ca` file and match `server_name` (or `host`; an IP address only
works if the certificate has it as a subject alternative name). There is no option to skip verification. Paths may start
with `~`; relative paths are relative to the directory of the config file. The files are read at the start of every
send or echo, so renewed certificates take effect without a restart. The send popup marks TLS receivers with `[TLS]` or
`[mTLS]`.

## License

MIT, see [LICENSE](LICENSE).
