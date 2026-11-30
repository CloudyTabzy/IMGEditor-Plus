use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use anyhow::Context;
use compact_str::{CompactString, format_compact};
use memmap2::Mmap;

use crate::parser::{
    DecodedTexture, EntryInspection, ImgVersion, MAX_ENTRY_NAME_BYTES, SECTOR_SIZE,
    encode_entry_name, encode_entry_name_with_limit, entry_name_capacity, sector_rounded_size,
};

/// Soft memory budget for the decoded texture-preview cache, weighted by
/// raw RGBA bytes. Lazily filled ceiling, not an upfront allocation;
/// mobile targets get a smaller ceiling for tighter per-app memory
/// budgets.
#[cfg(any(target_os = "android", target_os = "ios"))]
const TEXTURE_PREVIEW_CACHE_WEIGHT_CAPACITY: u64 = 32 * 1024 * 1024;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const TEXTURE_PREVIEW_CACHE_WEIGHT_CAPACITY: u64 = 128 * 1024 * 1024;
const TEXTURE_PREVIEW_CACHE_ITEM_CAPACITY: usize = 256;
const NO_ACTIVE_TEXTURE_PREVIEW: usize = usize::MAX;

/// Soft memory budget for the entry-inspection cache, weighted by the
/// estimated string payload of each inspection. Inspections are small
/// (header hex, summaries, TXD texture lists), so the ceiling is far
/// lower than the texture cache.
#[cfg(any(target_os = "android", target_os = "ios"))]
const INSPECTION_CACHE_WEIGHT_CAPACITY: u64 = 4 * 1024 * 1024;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const INSPECTION_CACHE_WEIGHT_CAPACITY: u64 = 16 * 1024 * 1024;
const INSPECTION_CACHE_ITEM_CAPACITY: usize = 4096;

/// Weighs a cached entry inspection by its estimated string payload.
#[derive(Clone)]
pub struct InspectionWeight;

impl quick_cache::Weighter<usize, Arc<EntryInspection>> for InspectionWeight {
    fn weight(&self, _key: &usize, val: &Arc<EntryInspection>) -> u64 {
        let text_bytes = val
            .summary
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>();
        let total = val.file_name.len()
            + val.file_type.len()
            + val.source.len()
            + val.preview_hex.as_deref().map(str::len).unwrap_or(0)
            + val.txd_textures.iter().map(String::len).sum::<usize>()
            + text_bytes;
        (total as u64).max(1)
    }
}

/// Weighs a cached texture preview list by its decoded RGBA byte size.
#[derive(Clone)]
pub struct TexturePreviewWeight;

impl quick_cache::Weighter<usize, Arc<Vec<DecodedTexture>>> for TexturePreviewWeight {
    fn weight(&self, _key: &usize, val: &Arc<Vec<DecodedTexture>>) -> u64 {
        val.iter()
            .map(|tex| tex.rgba.len() as u64)
            .sum::<u64>()
            .max(1)
    }
}

/// Lifecycle policy for decoded texture previews.
///
/// `quick_cache` normally rejects a value larger than its hot allocation,
/// even when it would fit the overall cache. NFT catalogs can legitimately
/// contain dozens of 256/512px textures, so the currently selected entry is
/// pinned while it is active. This admits an oversized preview set without
/// making every cache entry permanently resident.
#[derive(Debug, Clone)]
pub struct TexturePreviewLifecycle {
    active_entry: Arc<AtomicUsize>,
}

impl TexturePreviewLifecycle {
    fn new(active_entry: Arc<AtomicUsize>) -> Self {
        Self { active_entry }
    }
}

impl Default for TexturePreviewLifecycle {
    fn default() -> Self {
        Self::new(Arc::new(AtomicUsize::new(NO_ACTIVE_TEXTURE_PREVIEW)))
    }
}

impl quick_cache::Lifecycle<usize, Arc<Vec<DecodedTexture>>> for TexturePreviewLifecycle {
    type RequestState = [Option<(usize, Arc<Vec<DecodedTexture>>)>; 2];

    fn is_pinned(&self, key: &usize, _value: &Arc<Vec<DecodedTexture>>) -> bool {
        self.active_entry.load(Ordering::Acquire) == *key
    }

    fn on_evict(
        &self,
        state: &mut Self::RequestState,
        key: usize,
        value: Arc<Vec<DecodedTexture>>,
    ) {
        if state[0].is_none() {
            state[0] = Some((key, value));
        } else if state[1].is_none() {
            state[1] = Some((key, value));
        }
    }
}

pub type TexturePreviewCache = quick_cache::sync::Cache<
    usize,
    Arc<Vec<DecodedTexture>>,
    TexturePreviewWeight,
    quick_cache::DefaultHashBuilder,
    TexturePreviewLifecycle,
>;

fn new_texture_preview_cache(active_entry: &Arc<AtomicUsize>) -> Arc<TexturePreviewCache> {
    Arc::new(quick_cache::sync::Cache::with(
        TEXTURE_PREVIEW_CACHE_ITEM_CAPACITY,
        TEXTURE_PREVIEW_CACHE_WEIGHT_CAPACITY,
        TexturePreviewWeight,
        Default::default(),
        TexturePreviewLifecycle::new(Arc::clone(active_entry)),
    ))
}
use crate::i18n::t;
use crate::sort::{SortChain, SortDirection, SortKey};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportStatus {
    Idle,
    Ready,
    Exporting,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackStats {
    pub entry_count: usize,
    pub original_bytes: u64,
    pub packed_bytes: u64,
}

impl PackStats {
    pub(crate) fn from_sizes(entry_count: usize, original_bytes: u64, packed_bytes: u64) -> Self {
        Self {
            entry_count,
            original_bytes,
            packed_bytes,
        }
    }

    pub fn reclaimed_bytes(self) -> u64 {
        self.original_bytes.saturating_sub(self.packed_bytes)
    }

    pub fn expanded_bytes(self) -> u64 {
        self.packed_bytes.saturating_sub(self.original_bytes)
    }
}

#[derive(Debug, Clone)]
pub struct ProgressInfo {
    inner: Arc<ProgressInner>,
}

#[derive(Debug)]
struct ProgressInner {
    percentage: AtomicU32,
    cancel: AtomicBool,
    in_use: AtomicBool,
}

impl Default for ProgressInfo {
    fn default() -> Self {
        Self {
            inner: Arc::new(ProgressInner {
                percentage: AtomicU32::new(0),
                cancel: AtomicBool::new(false),
                in_use: AtomicBool::new(false),
            }),
        }
    }
}

impl ProgressInfo {
    pub fn start(&self) {
        self.inner.cancel.store(false, Ordering::Release);
        self.inner.percentage.store(0, Ordering::Release);
        self.inner.in_use.store(true, Ordering::Release);
    }

    /// Atomically claim the progress slot if idle, resetting percentage and
    /// cancel state. Returns `false` if another operation already owns it.
    pub fn try_start(&self) -> bool {
        if self
            .inner
            .in_use
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.inner.cancel.store(false, Ordering::Release);
            self.inner.percentage.store(0, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Start the progress slot only if not already claimed by the caller.
    /// Preserves an early cancel flag requested between UI launch and worker
    /// execution.
    pub fn ensure_started(&self) {
        let _ = self.try_start();
    }

    pub fn finish(&self) {
        self.inner.in_use.store(false, Ordering::Release);
        self.inner.cancel.store(false, Ordering::Release);
        self.inner
            .percentage
            .store(f32::to_bits(1.0), Ordering::Release);
    }

    pub fn reset(&self) {
        self.inner.in_use.store(false, Ordering::Release);
        self.inner.cancel.store(false, Ordering::Release);
        self.inner.percentage.store(0, Ordering::Release);
    }

    pub fn set_percentage(&self, value: f32) {
        let clamped = value.clamp(0.0, 1.0);
        self.inner
            .percentage
            .store(clamped.to_bits(), Ordering::Release);
    }

    pub fn percentage(&self) -> f32 {
        f32::from_bits(self.inner.percentage.load(Ordering::Acquire))
    }

    pub fn request_cancel(&self) {
        self.inner.cancel.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancel.load(Ordering::Acquire)
    }

    pub fn in_use(&self) -> bool {
        self.inner.in_use.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    /// Display-only: the underlying sort lives on
    /// `ArchiveInfo::sort_chain` (a `SortChain` of up to 10 priority
    /// slots). These three variants are kept as a compatibility
    /// shim for the existing single-column header buttons in
    /// `view.rs`; they map to the primary slot of the chain at the
    /// call site.
    Name,
    Type,
    Size,
}

/// Header-button state. The actual sort algorithm lives on
/// `sort_chain`; this struct only tracks which column header is
/// visually active, which direction the arrow points, and the
/// cached "primary type" label for the Type column. `direction`
/// is `crate::sort::SortDirection` so the display shim and the
/// new chain share a single direction type.
#[derive(Debug, Clone)]
pub struct SortState {
    pub column: SortColumn,
    pub direction: crate::sort::SortDirection,
    pub type_index: usize,
    /// Cached header text for the Type column. Recomputed only when
    /// the underlying file-type set changes.
    pub type_header_label: String,
}

impl Default for SortState {
    fn default() -> Self {
        Self {
            column: SortColumn::Name,
            direction: crate::sort::SortDirection::Ascending,
            type_index: 0,
            type_header_label: t::table_type(),
        }
    }
}

/// The two size words stored in an IMG v2 directory record.
///
/// GTA uses `streaming_size` for reads unless it is zero, in which case
/// `archive_size` is the effective sector count. Keeping both words avoids
/// silently changing a valid archive's record layout during a rebuild.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImgV2Size {
    pub streaming_size: u16,
    pub archive_size: u16,
}

impl ImgV2Size {
    pub const fn effective_sector_count(self) -> u32 {
        (if self.streaming_size == 0 {
            self.archive_size
        } else {
            self.streaming_size
        }) as u32
    }

    pub const fn canonical(sector_count: u16) -> Self {
        Self {
            streaming_size: sector_count,
            archive_size: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryInfo {
    pub offset: u32,
    pub sector: u32,
    /// Raw IMG v2 size metadata when this entry came from an IMG v2 archive.
    /// `sector` always remains the effective count used by generic readers.
    pub v2_size: Option<ImgV2Size>,
    pub file_name: CompactString,
    /// Lowercase version of `file_name` for fast case-insensitive filtering.
    pub file_name_lower: CompactString,
    pub file_name_raw: [u8; MAX_ENTRY_NAME_BYTES],
    pub file_type: CompactString,
    /// Uppercase raw extension (`DFF`, `NIF`, `FILE` when the name has
    /// no extension). Mode-independent: the literal type display and
    /// sorts read this instead of re-parsing the name.
    pub file_ext: CompactString,
    pub source_path: Option<PathBuf>,
    pub imported: bool,
    /// Patched entry bytes (normalize pass). When set, every reader and
    /// the save writers use these instead of the source range/file.
    pub override_bytes: Option<std::sync::Arc<Vec<u8>>>,
    pub rename: bool,
    pub selected: bool,
}

impl EntryInfo {
    pub fn new(file_name: impl Into<CompactString>) -> Self {
        Self::new_with_name_capacity(file_name, crate::parser::MAX_ENTRY_NAME_LEN)
    }

    pub fn new_for_version(file_name: impl Into<CompactString>, version: ImgVersion) -> Self {
        Self::new_with_name_capacity(file_name, entry_name_capacity(version))
    }

    fn new_with_name_capacity(file_name: impl Into<CompactString>, name_capacity: usize) -> Self {
        let file_name: CompactString = file_name.into();
        let file_name_lower = crate::collections::compact_to_lowercase(&file_name);
        let file_name_raw = if name_capacity == crate::parser::MAX_ENTRY_NAME_LEN {
            encode_entry_name(&file_name)
        } else {
            encode_entry_name_with_limit(&file_name, name_capacity)
        };
        let file_type = infer_file_type_from_lower(&file_name_lower);
        let file_ext = std::path::Path::new(file_name.as_str())
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| {
                let mut out = CompactString::new(ext);
                out.make_ascii_uppercase();
                out
            })
            .unwrap_or_else(|| CompactString::const_new("FILE"));

        Self {
            offset: 0,
            sector: 0,
            v2_size: None,
            file_name,
            file_name_lower,
            file_name_raw,
            file_type,
            file_ext,
            source_path: None,
            imported: false,
            override_bytes: None,
            rename: false,
            selected: false,
        }
    }

    /// Update the entry's filename along with all derived fields (`file_name_lower`,
    /// `file_name_raw`, `file_type`, `file_ext`) for the target archive version.
    pub fn rename_for_version(&mut self, new_name: impl Into<CompactString>, version: ImgVersion) {
        let name_capacity = entry_name_capacity(version);
        let file_name: CompactString = new_name.into();
        let file_name_lower = crate::collections::compact_to_lowercase(&file_name);
        let file_name_raw = if name_capacity == crate::parser::MAX_ENTRY_NAME_LEN {
            encode_entry_name(&file_name)
        } else {
            encode_entry_name_with_limit(&file_name, name_capacity)
        };
        let file_type = infer_file_type_from_lower(&file_name_lower);
        let file_ext = std::path::Path::new(file_name.as_str())
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| {
                let mut out = CompactString::new(ext);
                out.make_ascii_uppercase();
                out
            })
            .unwrap_or_else(|| CompactString::const_new("FILE"));
        self.file_name = file_name;
        self.file_name_lower = file_name_lower;
        self.file_name_raw = file_name_raw;
        self.file_type = file_type;
        self.file_ext = file_ext;
    }

    /// The type string shown in the table and used for type grouping:
    /// the curated category label, or the raw extension in capitals
    /// when literal mode is on.
    pub fn display_file_type(&self, literal: bool) -> &CompactString {
        if literal {
            &self.file_ext
        } else {
            &self.file_type
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveInfo {
    pub path: Option<PathBuf>,
    pub file_name: String,
    pub entries: Vec<EntryInfo>,
    pub selected_indices: Vec<usize>,
    pub logs: Vec<String>,
    pub progress: ProgressInfo,
    pub export_status: ExportStatus,
    pub last_export_count: usize,
    pub recent_exports: Vec<String>,
    pub version: ImgVersion,
    pub open: bool,
    pub create_new: bool,
    pub update_search: bool,
    pub dirty: bool,
    pub source_mmap: Option<Arc<Mmap>>,
    pub last_export_folder: Option<PathBuf>,
    /// Display-only: which header column the user clicked, used
    /// to drive the legacy `archive.sort.column`/`direction` paths
    /// in `view.rs`. Multi-key sorting is driven by
    /// `sort_chain` directly.
    pub sort: SortState,
    /// Multi-key sort configuration for this archive. Copied from
    /// `Config::default_sort_chain` when the archive is opened, so
    /// archives don't bleed sort state into each other.
    pub sort_chain: SortChain,
    /// Parsed inspector summaries keyed by archive entry index.
    /// Byte-budgeted LRU (see [`INSPECTION_CACHE_WEIGHT_CAPACITY`]); values
    /// are `Arc`-shared so cache hits clone small strings, not the summary
    /// blob. Cleared by `invalidate_entry_caches`.
    pub inspection_cache:
        Arc<quick_cache::sync::Cache<usize, Arc<EntryInspection>, InspectionWeight>>,
    /// Decoded texture previews keyed by archive entry index. The cache is
    /// shared by RenderWare TXD dictionaries, Bully NFT catalogs, and NIF
    /// scenes whose companion textures were resolved by the 3D viewer.
    /// Byte-budgeted LRU (see [`TEXTURE_PREVIEW_CACHE_WEIGHT_CAPACITY`]);
    /// values are `Arc`-shared so per-frame view lookups clone a pointer,
    /// not the RGBA buffers. The selected entry may exceed the normal
    /// per-shard admission threshold and is pinned until selection changes.
    /// Cleared by `invalidate_entry_caches`.
    pub texture_cache: Arc<TexturePreviewCache>,
    texture_cache_active_entry: Arc<AtomicUsize>,
    /// Cache for `unique_file_types()` invalidated whenever entries are added,
    /// removed, or renamed, and rebuilt when the display mode changes.
    cached_file_types: Option<Vec<CompactString>>,
    /// Display mode used to populate `cached_file_types`. The archive is
    /// initially opened before the app's literal-type preference is applied,
    /// so the cache must be keyed by the mode as well as by entry mutations.
    cached_file_types_literal: Option<bool>,
    /// Latest texture-compatibility report (see `compat::scan`); cleared
    /// by `invalidate_entry_caches` so it never describes stale entries.
    pub compat_report: Option<crate::compat::scan::ScanReport>,
    /// Session-unique id of the open tab holding this archive, assigned
    /// by [`crate::editor::Editor::add_archive`]: stable across Save as,
    /// never reused, so asynchronous work can find exactly its archive.
    pub uid: u64,
    /// Validator target for this archive (`gta3`/`vc`/`sa`/`bully`).
    /// Set by the game picker and persisted per path in the config, so
    /// the choice survives closing the archive and restarting.
    pub target_game: Option<&'static str>,
    /// Advisory content probe shown in the validator popup (None until
    /// probed, cleared when entry content changes).
    pub target_hint: Option<crate::compat::hint::TargetHint>,
    /// Entry index -> display row for the current filter/sort, dense by
    /// entry index (`NOT_VISIBLE` marks filtered-out entries). Rebuilt by
    /// `update_selected_list` so shift+click and similar operations avoid
    /// linear scans of the filtered list; the dense table keeps the
    /// per-keystroke rebuild free of hashing and reallocation.
    pub(crate) selected_lookup: Vec<u32>,
    /// Index of the entry currently in rename mode. Tracking this directly
    /// avoids scanning every entry to clear the rename flag on each click.
    pub rename_index: Option<usize>,
    /// Monotonic mutation counter bumped by [`Self::invalidate_entry_caches`].
    /// Downstream caches keyed by entry index (e.g. the 3D viewer scene
    /// cache) fold this into their keys so a stale lookup after an
    /// add/remove/rename/import misses instead of serving old data.
    generation: u64,
}

/// Sentinel in [`ArchiveInfo::selected_lookup`] for entries that the
/// current filter hides.
pub(crate) const NOT_VISIBLE: u32 = u32::MAX;

impl ArchiveInfo {
    pub fn new(file_name: impl Into<String>, create_new: bool, version: ImgVersion) -> Self {
        let texture_cache_active_entry = Arc::new(AtomicUsize::new(NO_ACTIVE_TEXTURE_PREVIEW));
        let mut archive = Self {
            path: None,
            file_name: file_name.into(),
            entries: Vec::new(),
            selected_indices: Vec::new(),
            logs: Vec::new(),
            progress: ProgressInfo::default(),
            export_status: ExportStatus::Idle,
            last_export_count: 0,
            recent_exports: Vec::new(),
            version,
            open: true,
            create_new,
            update_search: false,
            dirty: false,
            uid: 0,
            source_mmap: None,
            last_export_folder: None,
            sort: SortState::default(),
            sort_chain: SortChain::default(),
            inspection_cache: Arc::new(quick_cache::sync::Cache::with(
                INSPECTION_CACHE_ITEM_CAPACITY,
                INSPECTION_CACHE_WEIGHT_CAPACITY,
                InspectionWeight,
                Default::default(),
                Default::default(),
            )),
            texture_cache: new_texture_preview_cache(&texture_cache_active_entry),
            texture_cache_active_entry,
            cached_file_types: None,
            cached_file_types_literal: None,
            compat_report: None,
            target_game: None,
            target_hint: None,
            selected_lookup: Vec::new(),
            rename_index: None,
            generation: 0,
        };

        archive.add_log(t::log_archive_created());
        archive
    }

    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let path = crate::parser::canonical_img_path(&path.into());
        let texture_cache_active_entry = Arc::new(AtomicUsize::new(NO_ACTIVE_TEXTURE_PREVIEW));

        let mut archive = Self {
            path: Some(path.clone()),
            file_name: path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("Untitled")
                .to_string(),
            entries: Vec::new(),
            selected_indices: Vec::new(),
            logs: Vec::new(),
            progress: ProgressInfo::default(),
            export_status: ExportStatus::Idle,
            last_export_count: 0,
            recent_exports: Vec::new(),
            version: ImgVersion::Unknown,
            open: true,
            create_new: false,
            update_search: false,
            dirty: false,
            uid: 0,
            source_mmap: None,
            last_export_folder: None,
            sort: SortState::default(),
            sort_chain: SortChain::default(),
            inspection_cache: Arc::new(quick_cache::sync::Cache::with(
                INSPECTION_CACHE_ITEM_CAPACITY,
                INSPECTION_CACHE_WEIGHT_CAPACITY,
                InspectionWeight,
                Default::default(),
                Default::default(),
            )),
            texture_cache: new_texture_preview_cache(&texture_cache_active_entry),
            texture_cache_active_entry,
            cached_file_types: None,
            cached_file_types_literal: None,
            compat_report: None,
            target_game: None,
            target_hint: None,
            selected_lookup: Vec::new(),
            rename_index: None,
            generation: 0,
        };

        // Single-parse dispatch: probes formats cheaply and parses the
        // winning directory exactly once (setting `version` on success).
        crate::parser::open_in_detect_order(&mut archive)?;

        archive.update_selected_list("", false);
        Ok(archive)
    }

    /// Keep the compact table-header state aligned with the first enabled
    /// priority in the authoritative multi-key sort chain.
    pub fn sync_sort_state_from_chain(&mut self) {
        let previous_column = self.sort.column;
        let Some(priority) = self.sort_chain.iter().find(|priority| priority.enabled) else {
            self.sort.column = SortColumn::Name;
            self.sort.direction = SortDirection::Ascending;
            self.sort.type_index = 0;
            return;
        };

        let column = match priority.key {
            SortKey::Name | SortKey::IdeFile | SortKey::ColFile => SortColumn::Name,
            SortKey::Extension | SortKey::Type => SortColumn::Type,
            SortKey::Size | SortKey::Offset => SortColumn::Size,
        };

        if column != SortColumn::Type || previous_column != SortColumn::Type {
            self.sort.type_index = 0;
        }
        self.sort.column = column;
        self.sort.direction = priority.direction;
    }

    pub fn add_log(&mut self, message: String) {
        let now = chrono::Local::now().format("%H:%M:%S");
        self.logs.push(format!("[{}] {}", now, message));
    }

    pub fn update_selected_list(&mut self, filter: &str, literal_types: bool) {
        self.sync_sort_state_from_chain();
        let filter = crate::collections::compact_to_lowercase(filter.trim());
        self.selected_indices.clear();
        // Dense entry-index table; `resize` reuses the allocation across
        // keystrokes instead of rehashing a map.
        self.selected_lookup.clear();
        self.selected_lookup.resize(self.entries.len(), NOT_VISIBLE);

        // Eagerly clone the cached file-type list. `unique_file_types` needs
        // `&mut self` to populate the cache, so it must happen before we hold
        // any borrowed `EntryInfo` references from `self.entries`.
        let unique_types = self.unique_file_types(literal_types).to_vec();

        let mut matches: Vec<(usize, &EntryInfo, Option<i64>)> = if filter.is_empty() {
            self.entries
                .iter()
                .enumerate()
                .map(|(i, e)| (i, e, None))
                .collect()
        } else {
            // Fuzzy filter: scored subsequence matches first. When the
            // query matches nothing, fall back to Jaro-Winkler typo
            // matches so misspelled names still surface results.
            let mut scored: Vec<(i64, usize, &EntryInfo)> = self
                .entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| {
                    crate::search::fuzzy_score(&e.file_name_lower, &filter)
                        .map(|score| (score, i, e))
                })
                .collect();
            if scored.is_empty() {
                for (i, e) in self.entries.iter().enumerate() {
                    if let Some(score) = crate::search::typo_score(&e.file_name_lower, &filter) {
                        scored.push((score, i, e));
                    }
                }
            }
            scored
                .into_iter()
                .map(|(score, i, e)| (i, e, Some(score)))
                .collect()
        };

        // Build the IDE/COL sort context once per sort so the
        // comparator can resolve labels for the entry names we're
        // about to order. Without a resolved mapping the chain
        // gracefully falls back to name sorting.
        let primary_type = if self.sort.column == SortColumn::Type && !unique_types.is_empty() {
            Some(
                unique_types
                    .get(self.sort.type_index % unique_types.len())
                    .map(|s| s.as_str())
                    .unwrap_or(""),
            )
        } else {
            None
        };
        // We don't currently maintain per-entry IDE/COL maps in
        // ArchiveInfo; the comparator falls through to name sort
        // when the maps are empty, which is the safe default.
        let sort_ctx = crate::sort::SortContext {
            primary_type,
            literal_types,
            ..crate::sort::SortContext::empty()
        };

        // Use the multi-key chain for the actual ordering. With an
        // active fuzzy filter, relevance (score) comes first and the
        // chain only breaks ties. The legacy single-column `sort` field
        // is only used to drive the "primary type" bubble via
        // `primary_type` above; the full chain takes over from there.
        matches.sort_by(
            |(_, a, a_score), (_, b, b_score)| match (a_score, b_score) {
                (Some(a_score), Some(b_score)) => b_score
                    .cmp(a_score)
                    .then_with(|| self.sort_chain.cmp(a, b, &sort_ctx)),
                _ => self.sort_chain.cmp(a, b, &sort_ctx),
            },
        );

        self.selected_indices.reserve(matches.len());
        for (display_row, (entry_index, _, _)) in matches.into_iter().enumerate() {
            self.selected_lookup[entry_index] = display_row as u32;
            self.selected_indices.push(entry_index);
        }

        self.sort.type_header_label = if self.sort.column == SortColumn::Type {
            let primary = unique_types
                .get(self.sort.type_index % unique_types.len().max(1))
                .map(|s| s.as_str())
                .unwrap_or("");
            let arrow = match self.sort.direction {
                SortDirection::Ascending => '↑',
                SortDirection::Descending => '↓',
            };
            t::table_type_sorted(arrow.to_string(), file_type_display(primary))
        } else {
            t::table_type()
        };

        self.refresh_export_status();
    }

    pub fn refresh_export_status(&mut self) {
        if self.progress.in_use() {
            self.export_status = ExportStatus::Exporting;
        } else {
            let selected = self.entries.iter().filter(|e| e.selected).count();
            match self.export_status {
                ExportStatus::Done if selected == 0 => {
                    self.export_status = ExportStatus::Idle;
                }
                ExportStatus::Done if selected != self.last_export_count => {
                    self.export_status = ExportStatus::Ready;
                    self.progress.reset();
                }
                ExportStatus::Exporting => {
                    self.export_status = if selected > 0 {
                        ExportStatus::Ready
                    } else {
                        ExportStatus::Idle
                    };
                    self.progress.reset();
                }
                _ => {
                    self.export_status = if selected > 0 {
                        ExportStatus::Ready
                    } else {
                        ExportStatus::Idle
                    };
                    if self.export_status == ExportStatus::Idle {
                        self.progress.reset();
                    }
                }
            }
        }
    }

    /// Returns the sorted, deduplicated list of file types in this archive.
    /// The result is cached and recomputed when the cache is invalidated by
    /// entry mutations or when the requested display mode changes.
    pub(crate) fn unique_file_types(&mut self, literal: bool) -> &[CompactString] {
        if self.cached_file_types.is_none() || self.cached_file_types_literal != Some(literal) {
            let mut types: Vec<CompactString> = self
                .entries
                .iter()
                .map(|e| e.display_file_type(literal).clone())
                .collect();
            types.sort();
            types.dedup();
            self.cached_file_types = Some(types);
            self.cached_file_types_literal = Some(literal);
        }
        self.cached_file_types.as_deref().unwrap_or_default()
    }

    /// Drop the distinct-type cache. Call after the literal-type display
    /// mode changes, since the cached strings differ per mode.
    pub(crate) fn invalidate_type_cache(&mut self) {
        self.cached_file_types = None;
        self.cached_file_types_literal = None;
    }

    /// The file type currently bubbled to the top by the Type sort.
    /// `None` when the Type sort is inactive or the type cache is cold
    /// (it warms on the first `update_selected_list` after opening).
    pub fn primary_type_label(&self) -> Option<&str> {
        if self.sort.column != SortColumn::Type {
            return None;
        }
        let types = self.cached_file_types.as_ref()?;
        let primary = types.get(self.sort.type_index % types.len().max(1))?;
        (!primary.is_empty()).then_some(primary.as_str())
    }

    /// Current mutation generation. See [`Self::generation`].
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Pin the selected texture container so a large preview catalog remains
    /// available while its tab is active. Passing `None` releases the pin;
    /// normal cache pressure can then evict the old preview.
    pub(crate) fn set_active_texture_preview_entry(&self, entry_index: Option<usize>) {
        self.texture_cache_active_entry.store(
            entry_index.unwrap_or(NO_ACTIVE_TEXTURE_PREVIEW),
            Ordering::Release,
        );
    }

    /// Invalidates caches that depend on the entry list or entry metadata.
    /// Call this after add/remove/rename/import operations. Also bumps the
    /// `generation` counter used to key downstream caches and drops the
    /// decoded preview caches, whose contents may reflect replaced entry
    /// data. Clears the compatibility report because entry *indices* may
    /// have shifted (removals).
    pub fn invalidate_entry_caches(&mut self) {
        self.compat_report = None;
        self.invalidate_entry_caches_keeping_report();
    }

    /// Like [`Self::invalidate_entry_caches`] but keeps the compatibility
    /// report. Use for operations that only append or rename entries, so
    /// existing row verdicts stay valid and only imported entries need
    /// their verdicts added (see `App::refresh_imported_verdicts`).
    pub fn invalidate_entry_caches_keeping_report(&mut self) {
        self.cached_file_types = None;
        self.cached_file_types_literal = None;
        self.inspection_cache.clear();
        self.set_active_texture_preview_entry(None);
        self.texture_cache.clear();
        self.target_hint = None;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Estimate the size produced by the format-specific sequential writer.
    /// Imported files are measured at call time so the result reflects files
    /// that may have changed since they were added to the archive.
    pub fn pack_stats(&self) -> anyhow::Result<PackStats> {
        let original_bytes = self
            .path
            .as_ref()
            .map(|path| {
                std::fs::metadata(path)
                    .with_context(|| format!("failed to inspect archive: {}", path.display()))
                    .map(|metadata| metadata.len())
            })
            .transpose()?
            .unwrap_or_default();

        let data_bytes = self.entries.iter().try_fold(0_u64, |total, entry| {
            let entry_bytes = if entry.imported {
                let source = entry
                    .source_path
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("imported entry has no source path"))?;
                let size = std::fs::metadata(source)
                    .with_context(|| {
                        format!("failed to inspect imported file: {}", source.display())
                    })?
                    .len();
                sector_rounded_size(size)
            } else {
                u64::from(entry.sector)
                    .checked_mul(SECTOR_SIZE)
                    .ok_or_else(|| anyhow::anyhow!("entry sector count is too large"))?
            };

            total
                .checked_add(entry_bytes)
                .ok_or_else(|| anyhow::anyhow!("packed archive size is too large"))
        })?;

        let header_bytes: u64 = match self.version {
            ImgVersion::One | ImgVersion::Xbox360 => 0,
            ImgVersion::Two if self.entries.is_empty() => 8,
            ImgVersion::Two if data_bytes == 0 => {
                crate::parser::pc_v2::directory_end_for_entry_count(self.entries.len())?
            }
            ImgVersion::Two => {
                crate::parser::pc_v2::data_start_for_entry_count(self.entries.len())?
            }
            ImgVersion::Unknown => anyhow::bail!("cannot pack unknown archive format"),
        };
        let packed_bytes = header_bytes
            .checked_add(data_bytes)
            .ok_or_else(|| anyhow::anyhow!("packed archive size is too large"))?;

        Ok(PackStats::from_sizes(
            self.entries.len(),
            original_bytes,
            packed_bytes,
        ))
    }

    /// O(1) lookup from entry index to its display row in the current filter/sort.
    /// Returns `None` if the entry is not currently visible.
    pub fn display_row_of(&self, entry_index: usize) -> Option<usize> {
        self.selected_lookup
            .get(entry_index)
            .filter(|&&row| row != NOT_VISIBLE)
            .map(|&row| row as usize)
    }

    /// Clears the rename state for the single entry that was in rename mode,
    /// if any. This avoids scanning the entire entry list on every click.
    pub fn clear_rename(&mut self) {
        if let Some(index) = self.rename_index.take()
            && let Some(entry) = self.entries.get_mut(index)
        {
            entry.rename = false;
        }
    }

    /// Sets the given entry as the active rename target, clearing any previous
    /// rename target first.
    pub fn set_rename(&mut self, index: usize) {
        self.clear_rename();
        if let Some(entry) = self.entries.get_mut(index) {
            entry.rename = true;
            self.rename_index = Some(index);
        }
    }
}

/// Display text for a file type. The curated names returned by
/// [`infer_file_type`] stay English because they are sort and grouping
/// keys; literal extensions (`DFF`, `TXD`) are shown as-is.
pub fn file_type_display(file_type: &str) -> std::borrow::Cow<'_, str> {
    let translated = match file_type {
        "Model" => t::file_type_model(),
        "Texture" => t::file_type_texture(),
        "Collision" => t::file_type_collision(),
        "Animation" => t::file_type_animation(),
        "Placement" => t::file_type_placement(),
        "Definition" => t::file_type_definition(),
        "Data" => t::file_type_data(),
        other => return std::borrow::Cow::Borrowed(other),
    };
    std::borrow::Cow::Owned(translated)
}

pub fn infer_file_type(file_name: &str) -> CompactString {
    let lower = crate::collections::compact_to_lowercase(file_name);
    infer_file_type_from_lower(&lower)
}

fn infer_file_type_from_lower(lower: &str) -> CompactString {
    if lower.contains(".dff") {
        CompactString::const_new("Model")
    } else if lower.contains(".txd") || lower.contains(".nft") {
        CompactString::const_new("Texture")
    } else if lower.contains(".col") {
        CompactString::const_new("Collision")
    } else if lower.contains(".ifp") {
        CompactString::const_new("Animation")
    } else if lower.contains(".ipl") {
        CompactString::const_new("Placement")
    } else if lower.contains(".ide") {
        CompactString::const_new("Definition")
    } else if lower.contains(".dat") {
        CompactString::const_new("Data")
    } else if lower.contains(".nif") {
        // Bully Gamebryo model.
        CompactString::const_new("Model")
    } else if lower.contains(".idb") {
        // Bully item/instance definition bank (SJBO objects).
        CompactString::const_new("Definition")
    } else if lower.contains(".ipb") {
        // Bully instance placement bank.
        CompactString::const_new("Placement")
    } else if lower.contains(".db") {
        // Bully stream database tracked by the modding toolchain.
        CompactString::const_new("Data")
    } else {
        std::path::Path::new(lower)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| format_compact!(".{ext} file"))
            .unwrap_or_else(|| CompactString::const_new("file"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sort::{SortKey, SortPriority};

    fn synthetic_texture(rgba_len: usize) -> DecodedTexture {
        DecodedTexture {
            name: "synthetic.tga".to_string(),
            width: 1,
            height: 1,
            rgba: vec![0; rgba_len],
            has_alpha: false,
            format_name: "test".to_string(),
            mipmap_count: 1,
            handle: std::sync::OnceLock::new(),
            palette_colors: None,
            raster: None,
            nif_format: None,
        }
    }

    #[test]
    fn infer_known_types() {
        assert_eq!(infer_file_type("player.dff"), "Model");
        assert_eq!(infer_file_type("PLAYER.TXD"), "Texture");
        assert_eq!(infer_file_type("PLAYER.NFT"), "Texture");
        assert_eq!(infer_file_type("coll.col"), "Collision");
        assert_eq!(infer_file_type("anim.ifp"), "Animation");
        assert_eq!(infer_file_type("item.ipl"), "Placement");
        assert_eq!(infer_file_type("object.ide"), "Definition");
        assert_eq!(infer_file_type("data.dat"), "Data");
    }

    #[test]
    fn infer_bully_types() {
        assert_eq!(infer_file_type("1950fridge.nif"), "Model");
        assert_eq!(infer_file_type("world.idb"), "Definition");
        assert_eq!(infer_file_type("props.ipb"), "Placement");
        assert_eq!(infer_file_type("stream.db"), "Data");
    }

    #[test]
    fn entry_stores_literal_extension() {
        let entry = EntryInfo::new("MiXeD.NiF");
        assert_eq!(entry.file_ext, "NIF");
        let bare = EntryInfo::new("readme");
        assert_eq!(bare.file_ext, "FILE");
        let multi = EntryInfo::new("player.dff.backup");
        assert_eq!(multi.file_ext, "BACKUP");
    }

    #[test]
    fn display_file_type_switches_by_mode() {
        let entry = EntryInfo::new("1950fridge.nif");
        assert_eq!(entry.display_file_type(false).as_str(), "Model");
        assert_eq!(entry.display_file_type(true).as_str(), "NIF");
    }

    #[test]
    fn unique_types_follow_display_mode() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("a.nif"));
        archive.entries.push(EntryInfo::new("b.nft"));
        archive.entries.push(EntryInfo::new("c.nif"));

        assert_eq!(
            archive.unique_file_types(false),
            ["Model", "Texture"].as_slice()
        );
        archive.invalidate_type_cache();
        // Alphabetical: "NFT" < "NIF".
        assert_eq!(archive.unique_file_types(true), ["NFT", "NIF"].as_slice());
    }

    #[test]
    fn literal_mode_changes_type_sort_grouping() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        // Curated labels tie both to "Model" (name order breaks the
        // tie); literal extensions put DFF before NIF.
        archive.entries.push(EntryInfo::new("a.nif"));
        archive.entries.push(EntryInfo::new("b.dff"));
        archive.sort_chain = SortChain::new(vec![SortPriority::new(
            SortKey::Type,
            SortDirection::Ascending,
        )]);

        archive.update_selected_list("", false);
        assert_eq!(archive.selected_indices.as_slice(), &[0, 1]);

        archive.update_selected_list("", true);
        assert_eq!(archive.selected_indices.as_slice(), &[1, 0]);
    }

    #[test]
    fn infer_substring_match() {
        assert_eq!(infer_file_type("player.dff.backup"), "Model");
    }

    #[test]
    fn infer_unknown_extension() {
        assert_eq!(infer_file_type("readme.txt"), ".txt file");
    }

    #[test]
    fn infer_no_extension() {
        assert_eq!(infer_file_type("readme"), "file");
    }

    #[test]
    fn entry_info_new_sets_raw_name() {
        let entry = EntryInfo::new("test.dff");
        assert_eq!(entry.file_name, "test.dff");
        assert_eq!(entry.file_type, "Model");
        assert_eq!(&entry.file_name_raw[..8], b"test.dff");
    }

    #[test]
    fn entry_info_caches_lowercase_name() {
        let entry = EntryInfo::new("MiXeD.DfF");
        assert_eq!(entry.file_name_lower, "mixed.dff");
    }

    #[test]
    fn archive_update_selected_list_filters_by_name() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("aaa.dff"));
        archive.entries.push(EntryInfo::new("bbb.txd"));
        archive.entries.push(EntryInfo::new("aab.dff"));

        archive.update_selected_list("aa", false);
        assert_eq!(archive.selected_indices.as_slice(), &[0, 2]);

        archive.update_selected_list("txd", false);
        assert_eq!(archive.selected_indices.as_slice(), &[1]);
    }

    #[test]
    fn update_selected_list_orders_fuzzy_matches_by_relevance() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("police_car.dff"));
        archive.entries.push(EntryInfo::new("taxi.dff"));
        archive.entries.push(EntryInfo::new("polmav.dff"));

        // "pol" prefixes "police_car" and "polmav", but the shorter
        // name is denser; the scattered match on "taxi" must lose.
        archive.update_selected_list("pol", false);
        assert_eq!(archive.selected_indices.first(), Some(&2));
        assert!(archive.selected_indices.contains(&0));
        assert!(!archive.selected_indices.contains(&1));

        // Scattered initials still match the subsequence scan.
        archive.update_selected_list("pff", false);
        assert!(archive.selected_indices.contains(&0), "p.c.dff subsequence");
    }

    #[test]
    fn update_selected_list_falls_back_to_typo_matches() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("police_car.dff"));
        archive.entries.push(EntryInfo::new("taxi.dff"));

        // Not a subsequence ("r" never appears after "s"), but close
        // enough for Jaro-Winkler to rescue.
        archive.update_selected_list("policastr", false);
        assert_eq!(archive.selected_indices.as_slice(), &[0]);
    }

    #[test]
    fn archive_update_selected_list_uses_chain_for_size_order() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("small.dff"));
        archive.entries.push(EntryInfo::new("large.dff"));
        archive.entries.push(EntryInfo::new("middle.dff"));
        archive.entries[0].sector = 1;
        archive.entries[1].sector = 9;
        archive.entries[2].sector = 4;
        archive.sort_chain = SortChain::new(vec![SortPriority::new(
            SortKey::Size,
            SortDirection::Descending,
        )]);

        archive.update_selected_list("", false);

        assert_eq!(archive.selected_indices.as_slice(), &[1, 2, 0]);
        assert_eq!(archive.sort.column, SortColumn::Size);
        assert_eq!(archive.sort.direction, SortDirection::Descending);
    }

    #[test]
    fn archive_type_chain_bubbles_selected_type() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("texture.nft"));
        archive.entries.push(EntryInfo::new("model.dff"));
        archive.entries.push(EntryInfo::new("another.txd"));
        archive.sort_chain = SortChain::new(vec![
            SortPriority::new(SortKey::Type, SortDirection::Ascending),
            SortPriority::new(SortKey::Name, SortDirection::Ascending),
        ]);

        archive.update_selected_list("", false);

        assert_eq!(archive.selected_indices.as_slice(), &[1, 2, 0]);
        assert_eq!(archive.sort.column, SortColumn::Type);
        assert_eq!(archive.sort.type_header_label, "Type ↑ Model");
    }

    #[test]
    fn archive_selected_lookup_maps_entry_to_display_row() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("zzz.dff"));
        archive.entries.push(EntryInfo::new("aaa.txd"));
        archive.entries.push(EntryInfo::new("bbb.dff"));

        archive.update_selected_list("", false);
        assert_eq!(archive.display_row_of(0), Some(2));
        assert_eq!(archive.display_row_of(1), Some(0));
        assert_eq!(archive.display_row_of(2), Some(1));
        assert_eq!(archive.display_row_of(99), None);
    }

    #[test]
    fn archive_rename_tracking_targets_single_entry() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("a.dff"));
        archive.entries.push(EntryInfo::new("b.txd"));

        archive.set_rename(1);
        assert!(archive.entries[1].rename);
        assert!(!archive.entries[0].rename);
        assert_eq!(archive.rename_index, Some(1));

        archive.clear_rename();
        assert!(!archive.entries[1].rename);
        assert_eq!(archive.rename_index, None);
    }

    #[test]
    fn archive_file_type_cache_invalidated_on_entry_change() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("a.dff"));
        archive.entries.push(EntryInfo::new("b.txd"));

        let first = archive.unique_file_types(false).to_vec();
        assert_eq!(first, vec!["Model", "Texture"]);

        archive.invalidate_entry_caches();
        archive.entries.push(EntryInfo::new("c.col"));
        let second = archive.unique_file_types(false).to_vec();
        assert_eq!(second, vec!["Collision", "Model", "Texture"]);
    }

    #[test]
    fn invalidate_entry_caches_keeping_report_preserves_verdicts() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.compat_report = Some(crate::compat::scan::ScanReport::default());
        archive.texture_cache.insert(0, Arc::new(Vec::new()));

        archive.invalidate_entry_caches_keeping_report();
        assert!(
            archive.compat_report.is_some(),
            "append/rename must keep the row verdicts"
        );
        assert_eq!(archive.generation(), 1, "content caches still refresh");
        assert!(archive.texture_cache.is_empty());

        archive.invalidate_entry_caches();
        assert!(
            archive.compat_report.is_none(),
            "removals shift indices and must drop the report"
        );
    }

    #[test]
    fn invalidate_entry_caches_bumps_generation_and_clears_previews() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        assert_eq!(archive.generation(), 0);

        archive.texture_cache.insert(0, Arc::new(Vec::new()));
        assert_eq!(archive.texture_cache.len(), 1);

        archive.invalidate_entry_caches();
        assert_eq!(archive.generation(), 1);
        assert!(archive.texture_cache.is_empty());

        archive.invalidate_entry_caches();
        assert_eq!(archive.generation(), 2);
    }

    #[test]
    fn active_texture_preview_admits_value_over_hot_limit() {
        // Use a small one-shard cache so this regression stays cheap while
        // exercising quick-cache's oversized-item admission path.
        let active_entry = Arc::new(AtomicUsize::new(0));
        let cache = quick_cache::sync::Cache::with(
            32,
            1024,
            TexturePreviewWeight,
            quick_cache::DefaultHashBuilder::default(),
            TexturePreviewLifecycle::new(Arc::clone(&active_entry)),
        );
        assert_eq!(cache.num_shards(), 1);

        // 1000 bytes exceed quick-cache's default 97% hot allocation (992
        // bytes), but fit the shard's total 1024-byte budget.
        cache.insert(0, Arc::new(vec![synthetic_texture(1000)]));
        assert!(cache.contains_key(&0), "active preview must be retained");

        // Once the entry is no longer active, the same oversized value must
        // return to normal admission rules instead of staying pinned forever.
        active_entry.store(NO_ACTIVE_TEXTURE_PREVIEW, Ordering::Release);
        cache.insert(1, Arc::new(vec![synthetic_texture(1000)]));
        assert!(
            !cache.contains_key(&1),
            "inactive oversized preview must not bypass the cache budget"
        );
    }

    #[test]
    fn progress_clamps_to_unit_range() {
        let progress = ProgressInfo::default();
        progress.start();
        progress.set_percentage(2.0);
        assert!((progress.percentage() - 1.0).abs() < 0.001);
        progress.set_percentage(-0.5);
        assert!(progress.percentage().abs() < 0.001);
        progress.set_percentage(0.42);
        assert!((progress.percentage() - 0.42).abs() < 0.001);
        progress.finish();
    }

    #[test]
    fn pack_stats_accounts_for_v2_header_and_imported_files() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("fragmented.img");
        std::fs::write(
            &archive_path,
            vec![0_u8; 0x300000 + (3 * SECTOR_SIZE) as usize],
        )
        .unwrap();
        let imported_path = dir.path().join("new.txd");
        std::fs::write(&imported_path, vec![0_u8; SECTOR_SIZE as usize + 1]).unwrap();

        let mut archive = ArchiveInfo::new("fragmented", false, ImgVersion::Two);
        archive.path = Some(archive_path);

        let mut existing = EntryInfo::new("existing.dff");
        existing.sector = 1;
        archive.entries.push(existing);

        let mut imported = EntryInfo::new("new.txd");
        imported.imported = true;
        imported.source_path = Some(imported_path);
        archive.entries.push(imported);

        let stats = archive.pack_stats().unwrap();
        assert_eq!(stats.entry_count, 2);
        assert_eq!(stats.original_bytes, 0x300000 + 3 * SECTOR_SIZE);
        assert_eq!(stats.packed_bytes, 4 * SECTOR_SIZE);
        assert_eq!(stats.reclaimed_bytes(), 0x300000 - SECTOR_SIZE);
    }

    #[test]
    fn pack_stats_keeps_only_the_directory_for_zero_length_v2_entries() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("empty-entry.img");
        std::fs::write(&archive_path, vec![0_u8; 8 + crate::parser::ENTRY_SIZE]).unwrap();

        let mut archive = ArchiveInfo::new("empty-entry", false, ImgVersion::Two);
        archive.path = Some(archive_path);
        archive.entries.push(EntryInfo::new("empty.dff"));

        let stats = archive.pack_stats().unwrap();
        assert_eq!(stats.entry_count, 1);
        assert_eq!(stats.original_bytes, 8 + crate::parser::ENTRY_SIZE as u64);
        assert_eq!(stats.packed_bytes, 8 + crate::parser::ENTRY_SIZE as u64);
    }

    #[test]
    fn entry_info_strings_stay_inline_without_heap_allocations() {
        let entry = EntryInfo::new("Police_Car_01.DFF");
        assert!(!entry.file_name.is_heap_allocated());
        assert!(!entry.file_name_lower.is_heap_allocated());
        assert!(!entry.file_type.is_heap_allocated());
        assert!(!entry.file_ext.is_heap_allocated());
        assert_eq!(entry.file_name_lower, "police_car_01.dff");
        assert_eq!(entry.file_type, "Model");
        assert_eq!(entry.file_ext, "DFF");

        let custom = EntryInfo::new("README.CUSTOM");
        assert!(!custom.file_type.is_heap_allocated());
        assert_eq!(custom.file_type, ".custom file");
        assert_eq!(custom.file_ext, "CUSTOM");

        let bare = EntryInfo::new("NOEXT");
        assert!(!bare.file_type.is_heap_allocated());
        assert!(!bare.file_ext.is_heap_allocated());
        assert_eq!(bare.file_type, "file");
        assert_eq!(bare.file_ext, "FILE");
    }
}
