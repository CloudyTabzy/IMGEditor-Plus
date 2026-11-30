## IMG Editor Plus v4.19.1

### Fixes

- Saving now clears the unsaved-changes marker, so closing a saved archive no longer asks to save it again (#1).
- After a save, replaced entries are read from the archive, not from the files they were imported from, so moving or deleting those files no longer breaks previews or the next save.
- Edits, imports and drops made while a save, pack or folder import is running now wait for it instead of being silently lost, and background results always reach their own tab, even after other tabs are closed.
- Renaming keeps an entry's replaced data and refuses a name that is already taken.
- Dragging entries to another tab moves their real data.
- Save as refuses a file that is open in another tab.
- A new archive with a target game no longer fails the pre-save check.

## IMG Editor Plus v4.19.0

### Highlights

- **Replace or skip same-named files on import:** importing (menu, `Ctrl+I`, or drag-and-drop) a file whose name already exists in the archive no longer adds a second entry with the same name. A dialog lists every clash with a tick per file — ticked files replace their entry, unticked ones are skipped — plus a *Replace all* tick and each file's current vs. new size. Files sharing a name within one drop count too, so no import leaves two entries with one name (#1).
- **Import & replace (`Ctrl+Shift+I`):** the shortcut now really replaces same-named entries without asking (it used to open the plain import), and the command is in the Edit menu.

### Fixes

- Replacements take over the existing entry's row instead of moving to the end of the list, keeping its position, selection, and the compatibility badges of every other row. Folder import's *Replace duplicates* previously shifted those badges onto the wrong rows.
- `Esc` now dismisses the folder import dialog like every other dialog.

## IMG Editor Plus v4.18.1

### Fixes & Improvements

- **GitHub release update checker (`ureq` 3.5.2):** switched the updater from `/repos/{repo}/tags` (which surfaced unreleased tag-only pushes in Git ref order) to `/repos/{repo}/releases/latest` (published, non-draft, non-prerelease releases only), enforced HTTPS-only requests with a 10 s global timeout, handled HTTP 404 cleanly, and wired the update dialog's **Open Releases** button directly to the release URL instead of the repository homepage.
- **3D scene cache CPU weight fix:** added `Scene::estimated_cpu_bytes()` omitting GPU-only wire-index buffers so the 256 MiB CPU scene cache no longer over-counts by 1.86× (~138 MiB effective cap), and mapped size overflow conservatively to the full cache budget instead of 1 byte.
- **External 3D viewer routing & `IdeMap` reuse:** external viewer completion logs now route back to the originating archive tab even if you switch tabs during export, and external NIF renders reuse and populate the app's memoized `IdeMap` instead of re-walking the game folder on disk.
- **Dependency cleanup:** upgraded `ureq` (`2.12.1` → `3.5.2`, dropping duplicate `webpki-roots 0.26`), removed unused `dark-light 2.0.0` (pruning `ashpd` and Linux portal crates from `Cargo.lock`), upgraded runtime `winreg` (`0.52.0` → `0.56.0`, unifying onto `windows-sys 0.61`), and unified `thiserror` (`1.0` → `2.0`).

## IMG Editor Plus v4.18.0

*First public GitHub release since `v4.16.1` — includes all `v4.17.0` features (multi-file drag-and-drop import, `View → Always on top`, `hashbrown` collections, parallel TXD previews) plus a full core runtime, I/O, parallelism, and memory modernization pass.*

### Highlights

- **Global allocator (`rusty_alloc` 2.6.0):** upgraded to 2.6.0 with demand-committed arenas/segments, 10 ms OS purge, crash-report commit telemetry, and active teardown reclaim (`collect(true)`) when closing archive tabs ([`docs/allocator-rusty-alloc.md`](docs/allocator-rusty-alloc.md)).
- **Window-parented native dialogs & unified Tokio runtime (`rfd` 0.18.0 + `tokio` 1.54.1):** all native file/folder pickers now parent to the active Iced window (staying modal and above the editor even under **Always on top**), serialized against duplicate launches and safe against mid-dialog window closes; removed the duplicate Tokio runtime, moved external 3D viewer launches to `spawn_blocking`, and gated idle periodic timers so open archives consume zero idle wakeups ([`docs/rfd-tokio-runtime.md`](docs/rfd-tokio-runtime.md)).
- **Unified zero-copy memory-mapped reads (`memmap2` 0.9.12):** routed archive open, compatibility scan, normalize, export, 3D/animation loads, and texture resolution through shared archive memory maps (`no_probe_handle` on Windows), while cleanly releasing UI-held maps before in-place saves and cleaning up `.temp` files on rename errors ([`docs/memmap2-io.md`](docs/memmap2-io.md)).
- **Expanded Rayon parallelism (`rayon` 1.12.0):** parallelized compatibility scans, pre-save header normalization, TXD/NFT preview decoding, bounded-pool bulk texture conversion (capped at 4 workers to bound peak memory), palette pixel mapping, and batch import prep while preserving deterministic archive order ([`docs/rayon-parallelism.md`](docs/rayon-parallelism.md)).
- **Zero-allocation lookups & inline storage (`hashbrown` 0.17.2, `smallvec` 1.16.6, `compact_str` 0.10.0):**
  - Borrowed-key `LowerStr` / `Equivalent` / `entry_ref` lookups across archive comparison, folder import, and texture indexes ([`docs/hashmap-crate.md`](docs/hashmap-crate.md)).
  - Union-backed inline storage for `SortChain`, `VertexSkin`, NIF skinning/ref tables (−122,897 heap allocations across 418 retail Bully NIFs, `ArchiveInfo` −32 B), and mip-chain construction ([`docs/smallvec-inline-storage.md`](docs/smallvec-inline-storage.md)).
  - Inline 24-byte strings across `EntryInfo` (−32,632 temporary heap `String`s and −21–25% open time on `gta3.img`), TXD texture names (99.7% inline, −27,661 allocs/scan at 0 B struct growth), and `IdeMap` ([`docs/compact-str-inline-strings.md`](docs/compact-str-inline-strings.md)).
- **Reliability & hardening:** atomic UI-thread progress claiming so progress bars and Cancel buttons respond immediately, capped upfront TXD `textures.reserve` against crafted tiny files, and ASCII-first `compact_to_lowercase` with full Unicode parity against `std::str::to_lowercase`.
- **Verification:** passes `cargo fmt --check`, `cargo check --no-default-features`, `cargo clippy --all-targets -- -D warnings`, and the full 790-test Rust suite.

## IMG Editor Plus v4.17.0

### Highlights

- **Multi-file drag-and-drop import:** dragging and dropping multiple files
  from Explorer now imports the full selection in one batch (matching
  `Ctrl+I`), including drops of over 100 files, unified pre-flight format
  checks, deduplicated `.dir`/`.img` pairs, non-clobbering live-archive
  merges, and clear summaries when drops mix archives and non-IMG or skipped
  items (fixes #1).
- **Always on top:** new `View → Always on top` toggle keeps the editor
  floating above Explorer and other windows (persisted in `settings.ini`).
- **Faster internal hash collections:** `hashbrown` with foldhash now backs
  the internal maps and sets used by archive tables, search/sort, and caches.
  Raw A/B runs are recorded in `docs/hashmap-crate.md`.
- **Parallel TXD preview catalogs:** large texture dictionaries build their
  preview catalog with Rayon, keeping texture-heavy archives responsive. See
  `docs/rayon-parallelism.md`.

## IMG Editor Plus v4.16.2

### Highlights

- **Memory-return fix:** freed decode memory is now handed back to the OS instead of parked in the allocator after archives close or caches clear. A scripted decode session (468 textures + 2000 scenes) measured the post-teardown resident tail drop from 236 MiB to 16 MiB — parity with the plain Windows heap — at zero measurable speed cost (interleaved open/filter/sort and export A/B). The startup policy call also remains overridable via `RUSTY_ALLOC_PURGE_DELAY`. Profiling method, raw per-phase data, the codebase memory map for future structural work, and the guide for eventually removing the allocator: `docs/allocator-rusty-alloc.md`.

## IMG Editor Plus v4.16.1

### Highlights

- **New global allocator (`rusty_alloc` 2.2.1):** the whole process now allocates through the pure-Rust mimalloc remake — no C mimalloc anywhere in the dependency graph, +50 KB per executable. An interleaved A/B against the Windows CRT heap on a 940 MB / 16,316-entry archive measured archive open −15 %, entry-table rebuilds −10…−15 %, search filtering −9 % and sorting −14 % at equal peak working set; the disk-bound export path is unchanged. The wins land exactly on the interactive paths (open, table, search, sort).
- **Honest memory story:** freed pages stay parked in the allocator by the crate's shipped default (its OS-purge path carries a known Windows access-violation defect), bounded in this app by the byte-budgeted scene/texture caches; users who want OS trimming can opt in per run with `RUSTY_ALLOC_PURGE_DELAY=<ms>`. Full record — method, per-round spreads, retention characteristic, studied-and-rejected allocator surfaces: `docs/allocator-rusty-alloc.md`.

## IMG Editor Plus v4.5.0

### Highlights

- **Asset compatibility engine (validator):** retail-verified profiles for GTA III, Vice City, San Andreas and Bully. Set the game an archive is for - or accept an advisory content hint - and every texture is checked against that engine's dialect: entry rows are tinted by verdict with an icon legend, the target is remembered per archive path, and imported files get a pre-flight format check before touching the archive.
- **Texture converter:** import **PNG / DDS / BMP / TGA** and re-encode into the target's native language - DXT1/3/5, PAL8/PAL4, 888/8888/565/1555/4444 - with full mip chains. A plan dialog shows the chosen format, honest loss warnings (alpha, compression, quantization) and a **true preview decoded back from the encoded bytes** before anything is written.
- **Import image as TXD:** author a brand-new texture entry from any image, with a name and format picker.
- **Convert selection to target dialect:** bulk re-encode selected TXDs (for example, move content between games) with a before/after plan.
- **Save check + lossless repair:** saving runs a pre-save report (native / convertible / incompatible / unknown counts, container mismatches, broken headers). *Fix & Save* applies header-only repairs in the background.
- **Per-texture verdicts:** the Texture tab shows a compatibility chip per texture with the classifier's notes, plus a *PAL8-ready* badge when the pixels fit an 8-bit palette.
- **Byte-preserving edits:** replacing or converting a texture re-serializes only that texture's section; every other entry and all container metadata stay verbatim. Untouched retail archives are never rewritten.
- **Correctness fixes:** Vice City's texture dialect is now classified as DXT1/DXT3 (its "565/4444" headers were DXT data with stale labels), DXT5 alpha decoding follows the spec, and generated entries show their real byte size.
- **New crates:** `texpresso` (MIT) for BC1/BC2/BC3 compression and `quantette` (MIT or Apache-2.0) for Wu + k-means palette quantization in Oklab.
- **Credits:** the compatibility engine (profiles, validator, converter, save-side checks) and the UI work in this release were built by **OpenCode**; the window-close white-frame fix came from **Codex**.

## IMG Editor Plus v4.2.0

### Highlights

- **Bully Xbox 360 IMG v1:** structural auto-detection for big-endian `.dir`/`.img` pairs, 24-byte filename preservation, export/import/rename support, and big-endian round-trip saves. The optional XMemDecompress image variant is documented as a future task.
- **RenderWare texture correctness — fixed garbled "888" textures in modded archives:** D3D9-platform rasters claiming 24-bit "888" are stored as 32-bit X8R8G8B8 (D3D9 has no 24-bit texture format); 355 textures in the investigated archive decoded as checkerboard noise and now render correctly. The decoder cross-checks the D3D format word, the depth byte, and the mip data length so mixed-import rasters identify themselves, and format labels distinguish "X8R8G8B8 (888 RGB, 32bpp)" from true 24-bit. The full case study and provenance forensics live in `docs/renderware-format-mismatches.md`.
- **Middle-click autoscroll (reworked to native):** the entry table uses Iced's native `Scrollable::auto_scroll` controller, keeping the table's scroll state and its circular origin-anchored indicator together. It no longer replaces the table's widget tree on MMB, preventing the former snap-to-top failure. The one-time toast confirms activation; clicking, middle-clicking, right-clicking, scrolling, or pressing a key stops in place.
- **Bounded autoscroll momentum:** `View → Autoscroll momentum` enables a short, physically damped glide after fast scrolling returns to the native neutral zone. It samples speed once, caps both initial velocity and total travel, and cancels instantly on new input or renewed cursor movement — no speed multiplier can accumulate while held at an edge.
- **Selection & sorting polish:** right-click selection toggle (`context_selection_accumulates`, default on) with a "+N more selected" context-menu count; state-aware sort-header tooltips including the archive's primary type label; literal file-type mode (`literal_file_types`) with curated Bully labels (.nif Model, .idb Definition, .ipb Placement, .db Data); centered sort-manager dialog; refined themed sort controls and entry rows.
- **Search ergonomics:** inline clear button in the search box, and adopting a prediction moves the caret to the end of the committed name.
- **Archive tab closing:** middle-click closes an archive tab, alongside the existing close button and shortcut.
- **Robustness:** scroll position survives notifications; rapid repeated loads of the same entry (3D model, TXD/NFT textures) are single-flighted through quick_cache placeholder guards — duplicates skip, results publish atomically, failures release the slot for retry, and results decoded after an entry-list change are discarded instead of polluting the cache; inspector summaries moved into a byte-budgeted LRU (16 MiB desktop / 4 MiB mobile); clippy is fully clean.
- **Documentation:** `docs/renderware-format-mismatches.md` (format-vs-storage mismatch case study and cross-check discipline), `docs/asset-compatibility-engine.md` (profiles, validator, and loss-ladder design for asset compatibility), `docs/renderware-gta-preview.md` (corpus forensics cross-reference), and AGENTS.md framework-research guidance.

## IMG Editor Plus v4.1.0

### Highlights

- **Fuzzy search:** the entry filter now uses a scored subsequence matcher tuned for game file names — scattered initials (`pld`) and partial names match, results rank by relevance (prefix and word-boundary bonuses, consecutive runs, gap penalties, shorter/denser names first), and the sort chain breaks ties. When nothing matches, a Jaro-Winkler typo fallback (via the feature-gated, zero-dependency `fuzzt` crate) still surfaces near-misses like `policastr` → `police_car.dff`.
- **Search prediction dropdown:** a floating overlay anchored under the search box lists the top 8 matches while typing. Click a row (or `↑`/`↓` + `Enter`) to adopt the full name, select the entry like a row click, and scroll to it; `Esc` dismisses; a "Did you mean …" suggestion appears for queries with no subsequence match. The overlay is rendered through a window-level `Float` over an always-stable widget tree, so toggling it never drops the text input's focus.
- **Hideable search bar:** `View → Search bar` hides the strip to free vertical space for the table and info panels; hiding clears any active filter so entries are never silently hidden, and `Ctrl+F` reveals and focuses it again. The preference persists in `settings.ini`.

## IMG Editor Plus v4.0.0

### Highlights

- **GTA IMG content rendering:** entries inside IMG v1/v2 archives now open natively in the in-app viewers. PC RenderWare DFF models render with frame/atomic transforms, material splits, and TXD diffuse texture resolution (GTA III/VC/SA-style assets); Bully NIF models and NFT texture catalogs keep their dedicated pipelines; COL collision meshes remain available. The Export / 3D viewer / Texture viewer panes are switchable with the `1`/`2`/`3` keys (numpad supported).
- **UI overhaul:** a full design-token refresh brings Affinity-style shade hierarchy, hairline chrome dividers, an inset log well, and a pane layout with custom split styling across all six themes.
- **Motion effects:** floating toast snackbar (slide + fade lifecycle), progress-bar shimmer, breathing empty-state hero, click ripples, selection pulses, and icon micro-motion — all individually toggleable under `View → Motion effects`.
- **Keyboard shortcuts expanded and fixed:** `Ctrl+D` deselects (`Esc` still works), `Ctrl+X` deletes alongside `Del`, `Ctrl+F` focuses the search box. Under the hood, shortcut focus detection no longer deadlocks when the search or rename input is absent from the widget tree — shortcuts now work reliably from the empty welcome screen, and they are suppressed while typing, renaming, or when a dialog is open.

## IMG Editor Plus v3.16.0

### Highlights

- **Archive/export:** added the zero-copy export engine and two-pass sequential save/rebuild path. Large archives stream entry data directly from the memory map, with a buffered fallback when mapping is unavailable.
- **3D and textures:** added synchronized full-panel texture navigation, stable image/grid/UV compositing, NIF UV overlays, and a portable mesh wire overlay for inspecting triangle edges.
- **GTA RenderWare preview:** added in-app PC DFF parsing with frame/atomic transforms, material-aware mesh splitting, D3D8/D3D9 TXD decoding, and archive-backed diffuse texture resolution for GTA III/VC/SA-style assets.
- **Preview workflow:** selecting another model or texture now updates the active inspector view directly instead of requiring a manual scene reset.
- **GUI/UX:** added optional row wobble, pulse, and ripple feedback with theme-aware contrast; repaired sorting; made context menus adaptive; and improved tooltip and welcome-screen presentation.
- **Camera controls:** smoothed 3D viewer zoom with a symmetric exponential wheel curve, keeping mouse-wheel and high-resolution pixel scrolling consistent in both directions, and made Blender-style middle-mouse panning slightly more responsive.
- The release passes the full 305-test Rust suite (with one intentionally ignored doctest).

### Credits

- GUI, archive workflow, and selection/preview UX improvements: the other IMGEditor agent.
- NIF and RenderWare DFF/TXD parsing, texture/UV mapping, 3D viewer navigation/rendering, and the floor-depth fix: Codex.
