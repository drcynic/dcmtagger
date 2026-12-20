# Series thumbnail grid (image preview on study and patient nodes)

Goal: when the selected node contains several series (a study or patient node, also a directory with several series),
the image panel shows a grid of small thumbnails, one per series, each the middle slice of its series. Each thumbnail
has a short label (series number, modality, description). Thumbnails are decoded in the background from disk, cached as
small RGB images and placed with one Kitty image per thumbnail. Fast navigation must never block on decoding.


**Status: approved by the user on 2026-12-20 with all recommendations of the open questions.**

## Current state

- `App::wanted_image` → `selected_file()` (`nearest_source` of the selection) → one `ImageKey { file, frame }`.
  Hierarchy nodes show their first file, the root shows none. The parallel task **middle slice**
  (`task/middle-slice`) changes series and directory nodes to the middle file (by InstanceNumber or slice position, else
  tree order) and the middle frame of a single multi-frame file. This concept assumes its helper, here called
  `middle_image_of(files) -> ImageKey`.
- `update_image` handles one image only: `image_action` (Keep/Clear/Load), `load_image_dataset` reads the whole file
  (`DicomData::full_dataset`: header from memory, PixelData and the elements after it from disk) into `image_dataset`.
  Then `DecodedImage::from_dataset_frame` → `to_rgb` → `upload_decoded_image` (zlib via `UploadBuffers`, or downscaled
  during cine with `downscale_rgb` / `cine_upload_size`).
- `KittyImage` uses the fixed `IMAGE_ID = 100` and `PLACEMENT_ID = 100`. `upload` (`a=t`, chunked, `o=z` for at least
  16 KiB), `place` (`a=p` with a source rect from `compute_placement` plus `scale_source_rect`, `C=1`), `hide`
  (`a=d,d=i`), `delete` (`a=d,d=I`). `place_image` places it into `image_area` (inner panel minus borders, last row
  left for the note) unless `image_covered_by_overlay`.
- `compute_placement(img_w, img_h, cols, rows, cell_ratio, view)` fits an image into a cell rect and centers it.
  `fit_size`, `downscale_rgb` (box filter) exist. `cell_pixel_size: Option<(f64, f64)>` is `None` when the terminal does
  not report pixel sizes. `cell_ratio` then falls back to `DEFAULT_CELL_WIDTH_OVER_HEIGHT`.
- `FrameCache` (4 GiB budget) belongs to the single `image_dataset`. Decoding a compressed frame needs the whole file in
  memory.
- Background patterns: `Prebuild` (thread on a cheap `DicomData` clone, generation counter, polled in `App::run` via
  `receive_prebuilt_trees`) and `SendJob` (channel polled by `receive_send_events`). `App::run` polls at least every
  `IDLE_POLL_TIMEOUT` = 100 ms.
- Series grouping: `DicomData::series_files(key)` / `series_files_of(keys)`, `TreeWidget::files_below(id)`. In order 4,
  `App::hierarchy_key` tells patient, study and series nodes apart. Orders 2/3 use the compact study hierarchy as well.
- In progress in parallel: **overlays** (`task/overlays`) changes the pixel pipeline (`DecodedImage`/`to_rgb`) and adds a
  toggle key.

## Design

### When the grid is shown (order-independent rule)

- For the selected node, compute `series = distinct SeriesInstanceUIDs of files_below(node)` (files without a UID form
  one "unknown" group, as in the trees). Then:
  - file node or element: unchanged (that file's image);
  - non-file node with exactly one series: middle slice (middle-slice task);
  - non-file node with two or more series: **grid**;
  - root: unchanged (no image), see open question 3.
- This covers study and patient nodes in orders 2/3/4 and directories with several series in order 1, without asking
  for the node kind. A compact study node with one series is a series node and shows one image.
- Cost: `files_below` plus grouping is O(files below). Cache the result per (tree generation, node id) in
  `GridTarget { node, series: Vec<SeriesThumb { uid, files, image: ImageKey, label }> }`. The middle image per series
  comes from `middle_image_of`. Order the series by SeriesNumber, then tree order.

### Thumbnail cache and background decoding

- `ThumbnailCache` in `App`: `HashMap<ImageKey, ThumbState>` with `ThumbState = Pending | Ready(RgbImage) |
  Failed(String)`. Ready thumbnails are at most `THUMB_MAX_PX` = 256 px on the long side (`fit_size` plus
  `downscale_rgb` in the worker). Budget about 64 MiB (≈ 1000 thumbnails of 256×256 RGB) with LRU eviction.
  Thumbnails are small and cheap to keep.
- `ThumbnailWorker`: 2 threads (`std::thread`, like `Prebuild`) on a `DicomData` clone. Each job takes one `ImageKey`:
  `full_dataset(file)` → `DecodedImage::from_dataset_frame(PixelSource::file(&ds, None), frame)` → `to_rgb()` →
  downscale. The whole dataset is dropped right after decoding. No `FrameCache` is involved. The default window applies
  (dataset W/L or min/max). The user window of the main image is not used.
- Queue: a `Mutex<VecDeque<Job>>` plus a channel back. On every selection change the queue is **replaced** with the jobs
  of the current grid (visible thumbnails first). Jobs already running finish and are cached. Nothing is cancelled
  mid-decode, because the decode cannot be interrupted and the results stay useful. Moving quickly over 20 studies
  therefore decodes at most 2 extra thumbnails.
- Debounce: jobs are queued only after the selection has stayed on the node for about 150 ms (checked in the run loop).
  Holding `j` does not start reads. Cached thumbnails show immediately without the delay.
- Invalidation: `refresh_after_batch` drops the cached thumbnails of the changed files (window, rescale or photometric
  tags may change), and the `GridTarget` cache via the generation. An outdated result (file changed after the job
  started, checked with the generation) is discarded.
- `App::run` gets `receive_thumbnails()` next to `receive_prebuilt_trees`. A newly ready thumbnail of the shown grid
  triggers its upload and placement on the next draw. The 100 ms poll is fast enough.
- Large single files (multi-frame enhanced series, hundreds of MB): one thumbnail costs reading the whole file. Files
  above `THUMB_MAX_FILE_BYTES` (default 256 MiB) get a placeholder `large file, Tab to view`. See open question 5.

### Kitty: several images and placements

- Generalize `KittyImage` with `image_id` and `placement_id` fields (`KittyImage::with_ids`). The main image keeps
  100/100. Thumbnails use ids from `THUMB_ID_BASE` = 1000 up. Each terminal-side thumbnail id maps to an `ImageKey` in an
  `UploadedThumbs` table (LRU, at most 128 uploaded at once). Evicted ones are deleted with `a=d,d=I,i=<id>`.
- Upload once per thumbnail (zlib only pays off for at least 16 KiB, as today), then place one placement per grid cell
  with `compute_placement(thumb_w, thumb_h, cell.width, cell.height, cell_ratio, ImageView::default())`.
- While the grid is shown, the main image placement is hidden (`hide`, not deleted, so returning to the same file needs
  no re-upload). Leaving the grid hides all thumbnail placements (`a=d,d=i,i=<id>,p=1` each, written in one buffer and
  one `write_all`). Uploaded thumbnails stay in the terminal, so going back to the study shows them without uploading
  again. On exit, delete all thumbnail ids.
- `image_covered_by_overlay` hides the thumbnails exactly like the main image.
- Range delete (`d=r`) is not used. Per-id deletes work in kitty, WezTerm and Ghostty alike.

### Layout (pure, `kitty_image::grid_layout`)

- Input: series count `n`, inner panel rect (cols × rows), `cell_ratio`, label rows (1). For each column count
  `c in 1..=n`: `r = ceil(n / c)`, cell = `(cols / c) × (rows / r)`, image rect = cell minus 1 label row and 1 column
  gap. Score = the side length of the largest square image in pixel-equivalent units (`min(w * cell_ratio, h)`). Pick
  the best `c`, preferring fewer empty cells on ties.
- Minimum cell size: 8 cols × 4 rows (3 image rows). If `n` does not fit, show the first page that fits, plus a last
  cell `+N more` (paged in image mode, below).
- Label below each thumbnail, truncated to the cell width: `#<SeriesNumber> <Modality> <SeriesDescription>`, then
  `· <n> img`. If the thumbnail failed: the error text in the cell (`not supported: JPEG 2000`). While pending: `…`
  centered.
- Panel title: `Study · 7 series` (patient node: `Patient · 3 studies · 12 series`).
- Without pixel size (`cell_pixel_size == None`): the layout only needs `cell_ratio`, which has a fallback. Thumbnails
  are always decoded at up to 256 px, and Kitty scales them into the cell rect. So no special case is needed. Only the
  cine-style "upload at shown size" optimization is skipped, which the grid does not need.

### Image mode (`Tab`) on a grid

- `Tab` on a grid enters image mode with a **grid cursor** (accent border around the selected cell, drawn as text cells
  around the placement):
  - `h`/`j`/`k`/`l` and arrows move the cursor;
  - PageUp/PageDown change the page when there are more series than cells;
  - `Enter` selects that series' node in the tree, opening its ancestors. The grid is replaced by the series' middle
    image and image mode continues on it (zoom, W/L, cine work as today);
  - `Tab`/`Esc` leave.
- W/L, zoom and cine keys show the hint `select a series with Enter` in grid mode.
- `enter_image_mode` today requires `decoded_image`. It also accepts an active grid with at least one thumbnail.

### Data flow summary

1. Selection change → `wanted_preview()` returns `Preview::Single(ImageKey) | Preview::Grid(GridTarget) | None`.
2. `Single` follows the existing path. `Grid` hides the main placement, computes the layout, and for each visible cell:
   Ready and uploaded → place; Ready but not uploaded → upload and place; missing → queue (after the debounce) and draw
   the label with `…`.
3. `receive_thumbnails` stores results. The next draw uploads and places them.
4. Leaving → hide the thumbnail placements. The main image path restores its placement (without re-upload if it is the
   same file).

## Implementation steps

1. `kitty_image.rs`:
   - `KittyImage` with configurable ids (`with_ids`; the default keeps 100/100) and `hide`/`delete` using them;
   - `grid_layout(n, area, cell_ratio) -> GridLayout { cells: Vec<GridCell { image: Rect, label: Rect }>, per_page }`;
   - `thumbnail(source, frame, max_px) -> Result<RgbImage, String>` (decode, `to_rgb`, `fit_size`, `downscale_rgb`).
2. New `src/thumbnails.rs`: `ThumbnailCache` (LRU by bytes), `ThumbnailWorker` (queue replace, 2 threads,
   generation), `UploadedThumbs` (id allocation, LRU, delete commands).
3. `app.rs`:
   - `wanted_preview`, `GridTarget` computation and its cache;
   - `update_grid` / `place_grid` next to `update_image` / `place_image`;
   - `receive_thumbnails` in `run`, debounce timestamp;
   - grid cursor in `Mode::Image` (`grid_cursor: Option<usize>`, page);
   - `render_image_panel` draws labels, placeholders and the cursor;
   - invalidation in `refresh_after_batch`, delete on exit.
4. `help.rs` + `README.md`: image section lines `h/j/k/l - Move the grid cursor (study/patient grid)`,
   `Enter - Show the selected series`, `PageUp/PageDown - Previous/next grid page`. A note in the image section text
   explains when the grid appears.
5. `AGENTS.md`: Image Display section (grid, thumbnail worker, ids). `TODO.md`: mark done.

## Tests

- `grid_layout`:
  - 1, 2, 3, 7 and 40 series in wide, tall and tiny panels;
  - minimum cell size and paging (`per_page`, `+N more`);
  - label row reserved;
  - `cell_ratio` fallback.
- `thumbnail`: synthetic monochrome 512×512 gives at most 256 px with aspect kept; a palette or RGB image works; an
  unsupported transfer syntax gives an error.
- `ThumbnailCache`: LRU eviction by bytes; invalidation per file.
- `ThumbnailWorker`: queue replace drops stale jobs; an outdated generation result is discarded. This uses a
  synchronous test mode (process the jobs in the calling thread), like the prebuild tests.
- `UploadedThumbs`: id reuse, delete commands for evicted ids.
- `app.rs`, with synthetic two-series data (written to temp files as in the image tests):
  - a study node gives `Preview::Grid` with 2 cells;
  - a series node gives `Single` (middle);
  - a file gives `Single`;
  - root gives `None`;
  - the escape output contains one `a=t` per thumbnail with ids ≥ 1000, `a=p` per cell, and the main image placement
    hidden;
  - leaving the grid writes hide commands for the thumbnail placements;
  - help and edit overlays hide the thumbnails;
  - `Tab` on the grid plus `l` plus `Enter` selects the second series node;
  - an edit of a file in the grid invalidates its thumbnail.

## Edge cases

- Series with unsupported or undecodable images (SR, PDF, JPEG 2000): their cell shows the reason text and they stay in
  the grid, so the series count matches the tree.
- Non-image series (e.g. SR, KO, PR): detected without reading from disk. Headers stop before PixelData, so the check
  is the absence of Rows/Columns/BitsAllocated in the header. Labeled `no image`, no job queued.
- Two series with the same UID in different directories (order 1): one cell, as in study order.
- Terminal resize: the layout is recomputed. Thumbnails do not need a re-upload, only new placements.
- Images toggled off (`I`): no jobs, all placements hidden. The worker queue is cleared.
- Overlays task: if overlays are burned in by `to_rgb`, thumbnails show them too (consistent, no extra work). The
  overlay toggle invalidates the thumbnail cache.
- tmux and terminals without Kitty graphics: same behavior as the main image (labels and placeholders only).

## Touched files and conflict risk

| File | Change | Risk |
| --- | --- | --- |
| `src/kitty_image.rs` | `KittyImage` ids, `grid_layout`, `thumbnail` | medium with **overlays** (pipeline/`to_rgb`; additive here) |
| `src/thumbnails.rs` (new), `src/main.rs` | cache, worker, uploaded ids | none |
| `src/app.rs` | `wanted_image` → `wanted_preview`, `update_image`/`place_image` siblings, image mode keys, panel render, `run` | **high with middle slice** (same `wanted_image`/`selected_file` area): implement after it is merged; medium with **overlays** (image state, toggle key) and **highlight modified** (render) |
| `src/help.rs`, `README.md`, `AGENTS.md`, `TODO.md` | image section | low-medium textual conflicts |

Recommended order: after **middle slice** (required helper) and preferably after **overlays**.

## Open questions

1. **Trigger rule**: any non-file node with two or more series, in all sort orders, including directories (recommended:
   uniform and order-independent), or only patient and study nodes in order 4?
2. **Image mode on a grid**: grid cursor with `Enter` jumping to the series (recommended), or v1 without image mode
   (`Tab` warns)?
3. **Root node**: keep no image (recommended: avoids decoding hundreds of series at startup or on `g`), or show the grid
   for the whole data set too?
4. **Thumbnail size and budget**: 256 px max, 64 MiB cache, 128 uploaded at once, 2 worker threads (recommended), or
   other values?
5. **Large multi-frame files**: skip thumbnails above 256 MiB with a placeholder (recommended), or always decode (slow
   reads), or make the limit configurable?
6. **Window for thumbnails**: dataset default window (recommended; the user window is per series of the main image), or
   apply a user window of the same series when one is set?
7. **Debounce**: 150 ms before queueing reads (recommended), or start immediately?
8. **Labels**: `#SeriesNumber Modality Description · n img` below each thumbnail (recommended), or description only?

## Kurzfassung (Deutsch)

- Auf Knoten mit zwei oder mehr Serien (Studie, Patient, auch Verzeichnis mit mehreren Serien, in allen Sortierungen)
  zeigt das Bildpanel ein Raster kleiner Vorschaubilder, eines pro Serie (jeweils die mittlere Schicht, über den Helper
  des Middle-Slice-Tasks). Darunter steht ein Label (`#Nummer Modalität Beschreibung · n Bilder`). Knoten mit nur einer
  Serie zeigen weiter ein einzelnes Bild, die Wurzel weiterhin keins.
- Die Thumbnails werden im Hintergrund dekodiert: 2 Worker-Threads auf einem `DicomData`-Klon, Datei lesen,
  dekodieren, auf maximal 256 px verkleinern, Datensatz sofort verwerfen. Sie liegen in einem LRU-Cache (~64 MiB). Beim
  schnellen Navigieren wird die Warteschlange ersetzt, gelesen wird erst nach ~150 ms Verweilen. Edits invalidieren die
  betroffenen Thumbnails.
- Kitty: `KittyImage` bekommt konfigurierbare IDs. Thumbnails nutzen IDs ab 1000, eine Platzierung pro Rasterzelle,
  einmal hochgeladen und im Terminal behalten (LRU, Löschen per ID). Beim Verlassen werden die Platzierungen nur
  versteckt.
- Layout als reine Funktion `grid_layout` (Spaltenzahl maximiert die Bildgröße, Mindestzellgröße, Seiten mit
  `+N weitere`). Ohne Pixelgröße des Terminals geht es auch, weil nur `cell_ratio` gebraucht wird.
- `Tab` auf dem Raster: Cursor mit `hjkl`, `Enter` wählt die Serie im Baum und zeigt ihr Bild, Seiten mit
  PageUp/PageDown.
- Konflikte: hoch mit Middle-Slice (gleiche Stelle in `app.rs`, daher danach umsetzen), mittel mit Overlays.
- Offene Entscheidungen mit Empfehlung: Regel "≥ 2 Serien" in allen Sortierungen, Raster-Cursor in v1, Wurzel ohne
  Bild, 256 px / 64 MiB / 2 Threads, Dateien über 256 MiB überspringen, Standard-Fenster für Thumbnails.
