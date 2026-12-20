# Viewport-only tree rendering with incremental visible-row counts

Goal: rendering the tree and handling a key press should cost about the number of rows on screen, independent of how many nodes are visible. Today one action can show ~1.5M rows: `E` on the root of an 11k-file folder. In that state every render rebuilds the full visible list, which takes ~20 ms, and searches it linearly for the scroll position, ~1 ms. With more data or a slower machine this becomes noticeable lag on every key press. After this change render, scrolling, `G` and the `n/N` position indicator in the tree footer cost O(depth × siblings + height × depth). Opening or closing a node costs O(children + depth). Behaviour stays exactly as it is now.

## Current state

- `src/app.rs` `impl Widget for &mut App` → `render` (around line 1639) calls `tree_widget.visible_nodes()` on every frame. It needs the result for only two things:
  - `scroll_to_selection(&visible, page_size)`
  - the footer indicator `format!("{} · {}/{} ", sort_label, sel_idx + 1, visible.len())`.
  The line is still marked `// !todo: check if this is fast enough …`.
- `src/tree_widget.rs` `TreeWidget::visible_nodes` / `gen_visible_nodes_recursive`: a recursive pre-order walk over all visible nodes. It is O(visible) and allocates a `Vec` of all of them.
- `src/tree_widget.rs` `TreeWidget::scroll_to_selection`: two linear `visible.iter().position(..)` searches. This is O(visible).
- `src/app.rs` `move_to_last` (`G`): `visible_nodes().last()`. This is O(visible) per key press.
- `TreeWidgetRenderer::render` already draws only the viewport. It walks from `visible_start_id` with `next_visible` for `height` rows. `state.level(id)` per row is O(depth). Both are fine and stay unchanged.
- Already cheap, no change needed:
  - `select_next/prev(n)` (page up/down, Ctrl-d/u/f/b) is O(n × depth).
  - Sibling steps are O(1) through `sibling_index`.
  - `nearest_visible` is O(depth).
  - There is no mouse support.
- `open_nodes: HashSet<Id>` is a `pub` field. It is changed directly in these places:
  - `src/dicom.rs`: `tree_sorted_by_tag` (line ~491), `tree_sorted_by_study` (~514), `add_hierarchy_node` (~728)
  - `src/app.rs`: `rebuild_tag_tree` (`extend`), `restore_tree_state` (`insert`), `move_up_tree`, `move_into_tree`, `move_to_first_child`
  - tests in `app.rs`.
  It is read directly in `rebuild_tag_tree`, `tree_state` and tests.

## Design

### 1. Per-node visible row counts (the core of the change)

Define `rows(n) = 1 + (if is_open(n) { Σ rows(c) for c in children(n) } else { 0 })`. This is the number of rows the subtree of `n` takes when `n` itself is shown. It does not depend on the ancestors of `n`. From it:
- total rows = `rows(root)`
- the visible index of a visible node `x` = for each `(parent p, child c)` step on the path from `x` up to the root, add `1 + Σ rows(s)` over the siblings `s` before `c` (`children[..c.sibling_index]`). This is O(depth × preceding siblings). The worst case today is about 11k root files in a flat folder, around 10 µs. If that ever matters, a prefix-sum or Fenwick tree per parent can be added later; not needed now.

Storage, in `TreeWidget`:
- `rows: SecondaryMap<Id, u32>`
- `rows_valid: bool`.

Invariant: when `rows_valid` is true, `rows` matches the definition for every node.
- `add_child` sets `rows_valid = false`, the same way it already drops `search_index`. Building therefore pays nothing per node.
- `ensure_rows(&mut self)` recomputes everything when the flag is false. It uses an iterative post-order walk with an explicit stack (no recursion, because the depth is unbounded with nested sequences). Cost is O(N) once per tree, ~10–20 ms for 1.5M nodes; measure it with the benchmark.
- `mark_initial_state()` calls `ensure_rows()`. `SortOrder::build_tree` calls `mark_initial_state`, so every built tree has valid counts. For prebuilt trees this cost lands in the background thread.

Incremental update in `set_open(id, open)`. This is the only primitive that changes the open set:
1. If the state is unchanged, return.
2. Update the set.
3. If `!rows_valid`, return.
4. Compute `old = rows[id]` and `new = if open { 1 + Σ rows(children) } else { 1 }`, then `rows[id] = new`.
5. Propagate `d = new - old` upward: for each parent `p`, if `p` is open, `rows[p] += d` and continue; otherwise stop. A closed ancestor's own count does not include its children.

Cost: O(children + depth). Any order of single operations keeps the invariant.

Built on top of `set_open`:
- `toggle`, `open` (the node and its ancestors), `close`.
- `expand_recursive`: open every node with children in the subtree, recompute `rows` bottom-up for that subtree only, then propagate the delta of the subtree root once. Make it iterative instead of recursive with a cloned `children` vector.
- `collapse_recursive`: close the whole subtree, set `rows = 1` for every node in it, then propagate the delta once.

### 2. Encapsulate the open set

- Make `open_nodes` private.
- API:
  - `is_open(id)` (exists)
  - `set_open(id, bool) -> bool` (returns whether it changed)
  - `open_ids() -> impl Iterator<Item = Id> + '_`
  - `open_count()` (for tests).
- Replace every direct `open_nodes.insert/remove/extend/contains/iter` outside `tree_widget.rs`. These are mechanical one-line changes; see the list in Current state.

### 3. Reset view

Today `reset_view` restores `initial_open`. With counts it must also restore `rows`.
- `mark_initial_state` also stores `initial_rows = rows.clone()`.
- `reset_view` restores both, but only when the open set changed since the last `mark_initial_state`/`reset_view`. Track that with an `open_changed: bool` flag that `set_open` sets.
- Restoring is a memcpy-like clone of the `SecondaryMap`: a few ms for 1.5M nodes, and only after the user actually opened or closed something.
- An unchanged tree switches in O(1), as it does today.
- Memory: about 8 bytes × N × 2 per tree, roughly 120 MB for 5 cached trees of 1.5M nodes. The user said memory is not a concern.

### 4. New queries in `TreeWidget`

```rust
pub fn visible_count(&mut self) -> usize;              // ensure_rows(); rows[root]
pub fn visible_index(&mut self, id: Id) -> usize;      // id must be visible (callers pass nearest_visible(..))
pub fn last_visible(&self) -> Id;                      // from root: while open && has children -> last child; O(depth)
pub fn scroll_to_selection(&mut self, page_size: usize) -> (usize, usize); // (selected index, total)
```

`scroll_to_selection` keeps the current semantics exactly:
1. Normalize `selected_id` and `visible_start_id` with `nearest_visible`.
2. Compute `sel_idx` and `start_idx` with `visible_index`.
3. If `sel_idx < start_idx`, set start = selected.
4. Else if `sel_idx - start_idx >= page`, set start to the node `page - 1` rows before the selection. Get it by walking `prev_visible` from the selection `page - 1` times (bounded, O(page × depth)). This is identical to the old `visible[sel_idx + 1 - page]`.
5. Return `(sel_idx, visible_count())`.

The `n/N` indicator uses this return value.

### 5. Call sites

- `App::render`: drop the `visible_nodes()` call; `let (sel_idx, total) = self.tree_widget.scroll_to_selection(self.page_size);`.
- `move_to_last`: `self.tree_widget.selected_id = self.tree_widget.last_visible();`.
- Keep `visible_nodes()` as `#[cfg(test)] pub(crate)`. It is the reference implementation for tests and is used by existing tests (`render_scrolls_selection_into_view`) and the benchmark.

## Implementation steps

1. `tree_widget.rs`: add the `rows`, `rows_valid`, `initial_rows` and `open_changed` fields. Add `ensure_rows`, `set_open`, the private `propagate_rows(id, old, new)` and `subtree_post_order(id)` helpers. Make `open_nodes` private and add `open_ids`.
2. Re-implement `toggle`, `open`, `close`, `expand_recursive`, `collapse_recursive`, `mark_initial_state` and `reset_view` on top of step 1.
3. Add `visible_count`, `visible_index`, `last_visible`, and the new `scroll_to_selection(page_size) -> (usize, usize)`. Gate `visible_nodes` behind `#[cfg(test)]`.
4. `dicom.rs`: in the three builder places, `open_nodes.insert(id)` becomes `set_open(id, true)` (counts are invalid during the build, so this costs only the set insert).
5. `app.rs`:
   - `rebuild_tag_tree`: `open_ids()` for reading; `set_open` in a loop instead of `extend`.
   - `tree_state`: `open_ids()`.
   - `restore_tree_state`, `move_up_tree`, `move_into_tree`, `move_to_first_child`: `is_open` / `set_open`.
   - `render` and `move_to_last` as in Design 5.
   - Adapt the tests that touch `open_nodes`.
6. Remove the `!todo` comment in `render`. Update AGENTS.md: the `TreeWidget` core-type entry (private open set plus row counts) and the benchmark description. Mark the TODO.md item done.
7. Extend the benchmark (see Tests). Run it with `DCMTAGGER_BENCH_DIR` and record the before/after numbers in the commit message.
8. Run fmt, clippy (`-D warnings`) and tests (quality skills).

## Tests

Inline in `tree_widget.rs` `mod tests`, with no new dependency. Use a small xorshift PRNG with fixed seeds.

- `rows_match_reference_for_random_trees_and_operations`:
  - For each of ~20 seeds, build a random tree of 1–300 nodes with depth up to 8 and fan-out 0–10.
  - Apply ~200 random operations: `toggle`, `open`, `close`, `expand_recursive`, `collapse_recursive`, `reset_view`, `mark_initial_state`, random `selected_id`/`visible_start_id`, including closed or hidden ones.
  - After every operation, assert:
    - `visible_count() == visible_nodes().len()`
    - `visible_index(id) == position` for every id in `visible_nodes()`
    - `last_visible() == *visible_nodes().last()`
    - an `ensure_rows` from scratch on a copy gives identical `rows` (catches drift of incremental updates).
  - Rebuild the copy via a test helper that sets `rows_valid = false`.
- `scroll_matches_reference`:
  - Keep the old slice-based algorithm as a test-only function `scroll_reference(&mut TreeWidget, &[Id], page)`.
  - For random states and `page_size` in `0..=12`, run the old and new versions on two copies.
  - Assert equal `selected_id`, `visible_start_id` and `sel_idx`, and `total == visible.len()`.
  - Add a `#[derive(Clone)]` test helper, or rebuild both trees from the same seed.
- Counts stay invalid while building: after `add_child`, the first query recomputes correctly. Also cover opening nodes during a build (the `dicom.rs` builders).
- `reset_view` after `E` on the root restores both the count and the open set. A tree without changes keeps them untouched.
- The existing app tests (`render_scrolls_selection_into_view`, `G`/`g`, search open/close, sort switches with `FileAnchor`, tag-tree rebuild keeping open nodes) must stay green unchanged, apart from the open-set API.
- Benchmark `app::load_timing::tree_cache_timing`: replace the last block with:
  - time of `E` on the root (now including counts)
  - `scroll_to_selection` with the last node selected and with the first node selected
  - one full `render_app` of the `App` after `E`
  - `toggle` of the root and of a deep node after `E`
  - `reset_view` after `E` (snapshot restore)
  - the `ensure_rows` time for the active tree.
  Also print the old `visible_nodes` time for comparison.

## Edge cases

- The selected or start node is hidden or gone (stale id after a rebuild): `nearest_visible` runs before `visible_index`, as now. `visible_index` must not panic on a missing id; it returns 0, like the old `unwrap_or(0)`.
- `page_size == 0` (tiny terminal): `max(1)` as now.
- Opening a leaf: `rows` stays 1. Today `toggle` adds leaves to the set; keep that behaviour.
- The root is closed: total is 1 and the index is 0.
- Single-file input (the root is the file node): no special case.
- Search: `open(found_id)` plus later `close` of `newly_opened` goes through `set_open`, so counts stay correct.
- `rebuild_tag_tree` and `restore_tree_state` open nodes on a fresh tree after `mark_initial_state` (valid counts, incremental). That marks `open_changed`, so a later `reset_view` restores correctly.
- `App::new` opens nodes after `build_tree`. `initial_open` deliberately does not contain them, unchanged.
- Prebuild thread: `TreeWidget` gains only `Send` fields (`SecondaryMap`, `bool`), so it still crosses threads. Counts are computed in `build_tree` and therefore in the background.
- Counter overflow: `u32` covers about 4 billion rows, far above any realistic tree.
- Deep nesting (sequences within sequences): every new walk is iterative, with no recursion.

## Touched files and conflict risk

- `src/tree_widget.rs`: most of the work. Low risk; other tasks rarely touch it.
- `src/dicom.rs`: 3 one-line changes in the builders. Medium risk with **anonymization**, **move series** and **editing all tag types**, which may change tree builders. These are trivial rebase conflicts. Rule for other branches: never write to `open_nodes` directly; use `set_open`.
- `src/app.rs`: `render`, `move_to_last`, the `move_*_tree` helpers, `rebuild_tag_tree`, `tree_state`/`restore_tree_state`, a few tests, and the benchmark. Conflict risk:
  - medium with **multi-file edit** and **move series** (refresh/rebuild paths, `restore_tree_state`)
  - low with **DICOM send**, **compressed decode** and **cine zlib** (image and new modes, not the tree).
- `AGENTS.md`, `TODO.md`: textual merge conflicts only.
- **Performance B (lazy subtrees, later)**: compatible. Creating children lazily on first open means appending children to a closed node. Its `rows` stays 1 as long as it is closed, and `set_open` then sums the new children, which start at `rows = 1`. Performance B must keep counts valid for lazily added children instead of setting `rows_valid = false`. Otherwise each lazy open would trigger an O(N) recompute. Note this in its plan. Recommendation: land this task first; it is smaller and B builds on the encapsulated open set.

## Open questions

1. **Indicator accuracy vs. simplicity.** The alternative is a lazily built `visible list + position map` cache, invalidated on every open-set change. That is simpler, but costs ~20–50 ms on every toggle in a huge open tree. *Recommendation: incremental counts as described; toggles stay O(children + depth).*
2. **`reset_view` after changes: snapshot clone or O(N) recompute?** The snapshot costs memory, about 12 MB per 1.5M-node tree; the recompute costs ~10–20 ms per such switch. *Recommendation: snapshot. The user says memory is not a constraint, and it keeps sort switches fast.*
3. **Keep `visible_nodes()` in the non-test API?** *Recommendation: no, keep it `#[cfg(test)]` so nobody uses the O(N) path in the UI again.*
4. **Optionally make `TreeWidgetRenderer` faster** by not allocating a `VecDeque` per row in `level()`? *Recommendation: no. It is O(height × depth) and not measurable; out of scope.*

## Kurzfassung (Deutsch)

- Problem: `App::render` ruft bei jedem Frame `visible_nodes()` auf (O(sichtbare Knoten), ~20 ms bei 1,5 Mio. offenen Knoten). Danach sucht es linear in `scroll_to_selection`. `G` nutzt ebenfalls die volle Liste.
- Das eigentliche Zeichnen geht schon nur über den Viewport. Die volle Liste wird nur für Scroll-Position und die Anzeige `n/N` gebraucht.
- Lösung: pro Knoten eine Zeilenzahl `rows(n)` (1 + Summe der Kinder, wenn offen), inkrementell gepflegt beim Öffnen und Schließen (O(Kinder + Tiefe)). Beim Bauen wird nichts gepflegt; die Zahlen werden einmal in O(N) in `mark_initial_state` berechnet, bei Prebuild-Bäumen im Hintergrund.
- Index eines Knotens = Summe über den Pfad (Vorgänger-Geschwister). Gesamt = `rows(root)`. `G` = O(Tiefe). Scrollen geht über einen begrenzten `prev_visible`-Walk. Das Verhalten bleibt exakt gleich.
- `open_nodes` wird privat, alle Änderungen laufen über `set_open`. Das sind mechanische Einzeiler in `dicom.rs` (3 Stellen) und `app.rs` (ca. 6 Stellen).
- `reset_view` stellt per Snapshot die Zeilenzahlen wieder her, aber nur, wenn seitdem etwas auf- oder zugeklappt wurde. Das kostet etwas Speicher (laut Nutzer egal).
- Tests: Zufallsbäume mit zufälligen Operationen, verglichen mit der alten Implementierung (Liste, Index, Scroll, letzter Knoten). Dazu ein erweiterter Benchmark `tree_cache_timing`.
- Konflikte: gering bis mittel mit „Serie verschieben“, „Multi-File-Edit“ und „Anonymisierung“ (Builder bzw. Tree-State). Performance B ist kompatibel, muss aber die Zahlen beim Lazy-Anhängen inkrementell pflegen.
- Empfehlung: inkrementelle Zahlen statt Listen-Cache, Snapshot für `reset_view`, `visible_nodes()` nur noch in Tests.
