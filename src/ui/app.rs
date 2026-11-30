use quick_cache::sync::GuardResult;
use rayon::prelude::*;
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use iced::advanced::widget::operation::scrollable::{AbsoluteOffset, scroll_to};
use iced::keyboard::{Event as KeyboardEvent, Modifiers};
use iced::widget::{Space, container, pane_grid};
use iced::{Element, Point, Subscription, Task, Theme};
use iced_aw::menu::{Item, Menu, MenuBar};
use iced_fonts::LUCIDE_FONT_BYTES;

use crate::archive::{ArchiveInfo, EntryInfo, ExportStatus, SortColumn};
use crate::collections::HashMap;
use crate::dev_logger;
use crate::sort::{SortChain, SortDirection, SortKey, SortPriority};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{Config, ThemeMode};
use crate::editor::Editor;
use crate::file_association::AssociationState;
use crate::i18n::{Language, LanguageSetting, t};
use crate::inspector::animation::transport::PlaybackState;
use crate::inspector::scene3d::mesh::SceneTexture;
use crate::inspector::viewer3d::{self, ViewerEvent};
use crate::parser::{
    DecodedTexture, DuplicatePolicy, EntryInspection, ImgVersion, inspect_entry_cached,
};
use crate::tasks::{
    ExportMode, ExportTask, FolderImportOutcome, FolderImportPlan, FolderImportSummary,
    FolderImportTask, PackOutcome, PackTask, SaveTask, scan_import_folder,
};
use crate::ui::animator::Animator;
use crate::ui::design::Design;
use crate::ui::dialogs::{self, SaveArchiveChoice};
use crate::ui::fonts;
use crate::ui::icons;
use crate::ui::keymap::{Shortcut, detect_pressed, shortcut_display};
use crate::ui::theme::resolve_theme;
use crate::ui::title_bar::{self, ChromeMessage, TitleDrag};
use crate::ui::tokens::motion::DurationPreset;
use crate::ui::widgets as w;
use crate::updater::{UpdateResult, UpdateState, check_updates_future};

const REPO_URL: &str = "https://github.com/CloudyTabzy/IMGEditor-Plus";
const UPDATER_REPO: &str = "CloudyTabzy/IMGEditor-Plus";
const SEARCH_INPUT_ID: &str = "search_input";
/// Rows shown in the search prediction dropdown.
const MAX_SEARCH_PREDICTIONS: usize = 8;
const RENAME_INPUT_ID: &str = "rename_input";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenderableModelKind {
    Nif,
    Dff,
    Col,
}

pub(crate) fn renderable_model_kind(name: &str) -> Option<RenderableModelKind> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".nif") {
        Some(RenderableModelKind::Nif)
    } else if lower.ends_with(".dff") {
        Some(RenderableModelKind::Dff)
    } else if lower.ends_with(".col") {
        Some(RenderableModelKind::Col)
    } else {
        None
    }
}

pub(crate) fn is_renderable_model_name(name: &str) -> bool {
    renderable_model_kind(name).is_some()
}

/// Bully animation group entries. Loading one auto-resolves the matching
/// model in the same archive and installs an animated viewer session.
pub(crate) fn is_animation_group_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".agr")
}

/// GTA IFP animation entries. Loading one pairs with the currently
/// selected skinned DFF and installs an animated viewer session.
pub(crate) fn is_ifp_animation_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".ifp")
}

/// Name heuristic pairing an AGR with its model inside one archive: exact
/// stem first (`PLAYER.agr` -> `PLAYER.nif`), then the stem suffix after the
/// last underscore (`C_Player.agr` -> `Player.nif`).
pub(crate) fn find_agr_model_entry(
    entries: &[crate::archive::EntryInfo],
    agr_name: &str,
) -> Option<usize> {
    let stem = agr_name
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(agr_name)
        .to_ascii_lowercase();
    let is_nif =
        |entry: &crate::archive::EntryInfo| entry.file_name.to_ascii_lowercase().ends_with(".nif");
    let nif_stem = |entry: &crate::archive::EntryInfo| {
        entry
            .file_name
            .rsplit_once('.')
            .map(|(stem, _)| stem.to_ascii_lowercase())
            .unwrap_or_default()
    };
    entries
        .iter()
        .position(|entry| is_nif(entry) && nif_stem(entry) == stem)
        .or_else(|| {
            let suffix = stem.rsplit('_').next().unwrap_or(stem.as_str());
            if suffix.is_empty() || suffix == stem {
                return None;
            }
            entries
                .iter()
                .position(|entry| is_nif(entry) && nif_stem(entry) == suffix)
        })
        .or_else(|| {
            // Last resort: substring overlap (`LE_Orderly.agr` ->
            // `Orderly.nif`, `NPC_Mascot.agr` -> `Player_Mascot.nif`).
            let needle = stem.rsplit('_').next().unwrap_or(stem.as_str());
            if needle.len() < 4 {
                return None;
            }
            entries.iter().position(|entry| {
                is_nif(entry) && {
                    let candidate = nif_stem(entry);
                    !candidate.is_empty()
                        && (candidate.contains(needle) || needle.contains(&candidate))
                }
            })
        })
}

/// Shared three-tier diffuse texture resolver for NIF-backed scenes: the
/// archive's NFT catalog for the model, then direct archive texture entries,
/// then loose files under the game root. Used by both the static 3D preview
/// and AGR animation playback so textured rendering behaves identically.
pub(crate) fn nif_texture_resolver(
    archive_texture_index: crate::inspector::texture::ArchiveTextureIndex,
    ide_map: Option<Arc<crate::inspector::texture::IdeMap>>,
    nif_basename: &str,
) -> impl Fn(&str) -> Option<SceneTexture> {
    let nft_catalog = ide_map
        .as_deref()
        .and_then(|map| crate::inspector::texture::resolve_textures_for_nif(nif_basename, map))
        .or_else(|| {
            archive_texture_index.resolve_textures_for_nif(nif_basename, ide_map.as_deref())
        });
    move |name: &str| {
        nft_catalog
            .as_ref()
            .and_then(|catalog| catalog.get_pixels(name))
            .and_then(SceneTexture::from_tga)
            .or_else(|| {
                archive_texture_index
                    .read(name)
                    .and_then(|bytes| SceneTexture::from_tga(&bytes))
            })
            .or_else(|| {
                ide_map
                    .as_deref()
                    .and_then(|map| map.locate_external_texture(name))
                    .and_then(|path| std::fs::read(path).ok())
                    .and_then(|bytes| SceneTexture::from_tga(&bytes))
            })
    }
}

/// Retained AGR playback request so the animation dock can re-play the same
/// clip set on a different model without the user re-selecting the entry.
#[derive(Debug, Clone)]
pub(crate) struct AgrPlayback {
    pub archive_index: usize,
    /// Archive file name; stable identity even when tabs reindex.
    pub archive_name: String,
    /// Archive generation at dispatch time; a mismatch voids the request.
    pub archive_generation: u64,
    pub agr_entry: Option<usize>,
    pub agr_path: Option<PathBuf>,
    pub hxd_record: Option<crate::inspector::animation::hxd::HxdRecord>,
    pub hxd_source: String,
    pub model_entry: usize,
    /// Catalog-associated NIF candidates `(entry index, file name)`.
    pub models: Vec<(usize, String)>,
    /// The selected clip's name, restored after a model switch when present.
    pub last_clip_name: Option<String>,
    /// True from request dispatch until the load completes; drives the
    /// viewer's spinner and notice.
    pub pending: bool,
    /// `"<agr> on <model>"` label shown while [`Self::pending`].
    pub pending_label: String,
    /// All `.ifp` entries in the archive, scanned after the first
    /// successful GTA IFP load. Lets the dock offer an IFP picker so the
    /// user can swap animation packs without re-selecting a DFF.
    pub available_ifps: Vec<(usize, String)>,
}

/// Success payload of an AGR load (initial or model-switch re-load).
#[derive(Debug, Clone)]
pub struct AgrLoadOutcome {
    pub model: Arc<crate::inspector::animation::ModelAsset>,
    pub library: Arc<crate::inspector::animation::AnimationLibrary>,
    pub summary: String,
    /// Catalog-associated NIF candidates `(entry index, file name)`.
    pub models: Vec<(usize, String)>,
    /// Freshly built `IdeMap` for memoization, when this load built one.
    pub ide_map: Option<BuiltIdeMap>,
}

pub const ANIM_PROGRESS: crate::ui::animator::AnimationId = 1;
pub const ANIM_TOAST_OPACITY: crate::ui::animator::AnimationId = 2;
pub const ANIM_ENTRY_FEEDBACK: crate::ui::animator::AnimationId = 3;
pub const ANIM_ARCHIVE_TAB_FEEDBACK: crate::ui::animator::AnimationId = 4;
pub const ANIM_INSPECTOR_TAB_FEEDBACK: crate::ui::animator::AnimationId = 5;
pub const ANIM_CLICK_RIPPLE: crate::ui::animator::AnimationId = 6;
pub const ANIM_TOAST_REVEAL: crate::ui::animator::AnimationId = 7;
/// Quit fade: covers the window as it closes so no teardown frame
/// (swapchain/DWM artifacts) can flash at the user.
pub const ANIM_QUIT_FADE: crate::ui::animator::AnimationId = 8;
/// Give the native window a short event-loop turn to become hidden before
/// Iced releases the wgpu surface. Windows can otherwise expose a default
/// compositor frame while the HWND is being destroyed.
const QUIT_HIDE_SETTLE: Duration = Duration::from_millis(120);
/// Keep the exit transition quick while leaving enough time for a final
/// opaque frame to be presented before the native hide.
const QUIT_FADE_DURATION: Duration = Duration::from_millis(120);
const QUIT_FADE_DEADLINE: Duration = Duration::from_millis(180);

#[derive(Debug, Clone)]
pub enum OpenArchiveOutcome {
    Opened(Box<ArchiveInfo>),
    Unsupported,
    Failed(String),
}

/// Short, session-stable tips shown in the empty workspace. These point to
/// useful features that are easy to miss without opening an archive first.
pub(crate) const EMPTY_STATE_PRO_TIPS: [fn() -> String; 15] = [
    t::pro_tip_search,
    t::pro_tip_search_context,
    t::pro_tip_context_menu,
    t::pro_tip_autoscroll,
    t::pro_tip_tab_keys,
    t::pro_tip_close_tab,
    t::pro_tip_uv_overlay,
    t::pro_tip_wire_grid,
    t::pro_tip_save_keys,
    t::pro_tip_unique_exports,
    t::pro_tip_agr,
    t::pro_tip_model_picker,
    t::pro_tip_fullscreen_preview,
    t::pro_tip_bulk_convert,
    t::pro_tip_entry_lists,
];

fn empty_state_tip_index() -> usize {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| {
            let mut hasher = DefaultHasher::new();
            duration.as_secs().hash(&mut hasher);
            // Windows system time is commonly quantized to 100 ns. Hashing
            // the full duration avoids relying on the always-zero low digit.
            duration.as_nanos().hash(&mut hasher);
            std::process::id().hash(&mut hasher);
            hasher.finish()
        })
        .unwrap_or_default();

    (seed % EMPTY_STATE_PRO_TIPS.len() as u64) as usize
}

/// Optional inertia layered after Iced's native autoscroll settles in its
/// neutral zone. It deliberately stores one sampled velocity rather than an
/// accumulating multiplier, so a long hold at the screen edge cannot run away.
#[derive(Debug, Clone, Copy, Default)]
struct AutoScrollMomentum {
    origin: Option<Point>,
    last_live_velocity: Option<f32>,
    tail: Option<AutoScrollMomentumTail>,
}

#[derive(Debug, Clone, Copy)]
struct AutoScrollMomentumTail {
    velocity: f32,
    remaining_distance: f32,
}

impl AutoScrollMomentum {
    // These match Iced 0.14's native autoscroll curve so the tail begins only
    // after the native controller has reached its own neutral zone.
    const DEAD_ZONE: f32 = 20.0;
    const SMOOTHNESS: f32 = 1.5;
    const MIN_SOURCE_SPEED: f32 = 750.0;
    const MAX_SOURCE_SPEED: f32 = 2_400.0;
    const INITIAL_SPEED_FRACTION: f32 = 0.28;
    const MAX_INITIAL_SPEED: f32 = 672.0;
    const DAMPING_PER_SECOND: f32 = 8.5;
    const MIN_TAIL_SPEED: f32 = 18.0;
    const MAX_TAIL_DISTANCE: f32 = 96.0;

    fn begin(&mut self, origin: Option<Point>) {
        self.origin = origin;
        self.last_live_velocity = None;
        self.tail = None;
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    fn clear_tail(&mut self) {
        self.last_live_velocity = None;
        self.tail = None;
    }

    fn is_active(&self) -> bool {
        self.tail.is_some()
    }

    fn native_velocity_at(&self, position: Point) -> Option<f32> {
        let origin = self.origin?;
        let delta = position.y - origin.y;
        if delta.abs() < Self::DEAD_ZONE {
            return Some(0.0);
        }

        Some(
            delta.signum()
                * delta
                    .abs()
                    .powf(Self::SMOOTHNESS)
                    .min(Self::MAX_SOURCE_SPEED),
        )
    }

    /// Returns true when a tail was armed by re-entering the neutral zone.
    fn update_pointer(&mut self, position: Point, enabled: bool) -> bool {
        let Some(velocity) = self.native_velocity_at(position) else {
            return false;
        };

        if velocity != 0.0 {
            self.last_live_velocity = Some(velocity);
            self.tail = None;
            return false;
        }

        let Some(live_velocity) = self.last_live_velocity.take() else {
            return false;
        };
        if !enabled || !live_velocity.is_finite() || live_velocity.abs() < Self::MIN_SOURCE_SPEED {
            self.tail = None;
            return false;
        }

        let initial_speed =
            (live_velocity.abs() * Self::INITIAL_SPEED_FRACTION).min(Self::MAX_INITIAL_SPEED);
        let remaining_distance =
            (initial_speed / Self::DAMPING_PER_SECOND).min(Self::MAX_TAIL_DISTANCE);
        self.tail = Some(AutoScrollMomentumTail {
            velocity: live_velocity.signum() * initial_speed,
            remaining_distance,
        });
        true
    }

    /// Advance the exponential decay analytically, keeping it frame-rate
    /// independent even if the UI misses a frame.
    fn advance(&mut self, dt: Duration) -> Option<f32> {
        let tail = self.tail.as_mut()?;
        let seconds = dt.as_secs_f32();
        if seconds <= 0.0 {
            return None;
        }

        let decay = (-Self::DAMPING_PER_SECOND * seconds).exp();
        let unconstrained = tail.velocity * (1.0 - decay) / Self::DAMPING_PER_SECOND;
        if !unconstrained.is_finite() {
            self.clear_tail();
            return None;
        }
        let delta = unconstrained.signum() * unconstrained.abs().min(tail.remaining_distance);
        tail.remaining_distance = (tail.remaining_distance - delta.abs()).max(0.0);
        tail.velocity *= decay;

        if tail.remaining_distance <= f32::EPSILON || tail.velocity.abs() < Self::MIN_TAIL_SPEED {
            self.tail = None;
        }

        Some(delta)
    }
}

/// The specific scene currently being decoded off the UI thread.
///
/// Keeping the identity with the loading state prevents a late completion for
/// an older selection from replacing the current loading transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewerLoadState {
    target: (usize, usize),
    entry_name: String,
}

/// Stable archive snapshot used by the background manifest comparison. The
/// generation guard prevents a late result from being shown after an import,
/// rename, delete, or other archive mutation changed the entry table.
#[derive(Debug, Clone)]
pub(crate) struct CompareTarget {
    pub(crate) request_id: u64,
    pub(crate) archive_name: String,
    pub(crate) archive_path: Option<PathBuf>,
    pub(crate) archive_generation: u64,
    pub(crate) manifest_path: PathBuf,
    pub(crate) archive_entries: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct CompareState {
    pub(crate) target: CompareTarget,
    pub(crate) manifest: Option<crate::compare::ParsedManifest>,
    pub(crate) report: Option<crate::compare::CompareReport>,
    pub(crate) case_sensitive: bool,
    pub(crate) show_archive_only: bool,
}

/// Application event type. Large payloads travel behind pointers (the
/// decoded 3D scene is an `Arc<Scene>`), so the enum stays small enough to
/// move through the event loop by value.
#[derive(Debug, Clone)]
pub enum Message {
    Noop,
    ShortcutPressed(Shortcut),

    NewArchive,
    OpenArchive,
    OpenArchiveResult(Option<PathBuf>),
    ArchiveOpenCompleted {
        path: PathBuf,
        outcome: OpenArchiveOutcome,
    },
    /// Open a path from the recent-files list. Carries the raw
    /// path as it appeared in the menu; missing entries are
    /// filtered out before this fires.
    OpenRecent(PathBuf),
    SaveArchive,
    SaveArchiveAs,
    SaveArchiveAsResult(Option<SaveArchiveChoice>),
    SaveCompleted {
        target: ArchiveTarget,
        result: Result<ArchiveInfo, String>,
    },
    PackArchive,
    PackCompleted {
        target: ArchiveTarget,
        result: Result<PackOutcome, String>,
    },
    CloseSelectedArchive,
    CloseArchiveTab(usize),
    SelectArchiveTab(usize),

    ImportFiles,
    ImportFilesResult(Vec<PathBuf>),
    /// Edit ▸ Import & replace: same-named entries are replaced without
    /// asking, as the original editor's Import & replace did.
    ImportReplaceFiles,
    ImportReplaceFilesResult(Vec<PathBuf>),
    /// Pre-flight check finished for a candidate import.
    ImportPreflightCompleted {
        target: ArchiveTarget,
        paths: Vec<PathBuf>,
        folder: Option<Box<(FolderImportPlan, DuplicatePolicy)>>,
        on_duplicate: Option<DuplicatePolicy>,
        checks: Vec<crate::compat::scan::ImportFileCheck>,
    },
    /// User chose to import despite flagged formats.
    ImportCheckConfirmed,
    /// User cancelled the import at the pre-flight dialog.
    ImportCheckCancelled,
    ImportCompleted {
        target: ArchiveTarget,
        /// Whether the pre-flight format check ran (a target was set).
        checked: bool,
        /// `None` asks the user when a file is named like an existing entry.
        on_duplicate: Option<DuplicatePolicy>,
        result: Result<crate::parser::PreparedImportBatch, String>,
    },
    /// Tick (replace) or untick (skip) one file in the front
    /// duplicate-names dialog.
    ToggleImportDuplicate {
        index: usize,
        replace: bool,
    },
    /// Tick or untick every file in the front duplicate-names dialog.
    ToggleAllImportDuplicates(bool),
    /// Continue the front duplicate-names dialog with its ticks.
    ResolveImportDuplicates,
    /// The user cancelled the import at the duplicate-names dialog.
    CancelImportDuplicates,
    ImportFolder,
    ImportFolderResult(Option<PathBuf>),
    /// File ▸ Set game folder…: pick the folder used to resolve the
    /// selected archive's companion files (IDE, textures, animations).
    PickGameFolder,
    GameFolderPicked(Option<PathBuf>),
    /// File ▸ Reset game folder: back to the automatic guess.
    ResetGameFolder,
    FolderScanCompleted {
        target: ArchiveTarget,
        result: Result<FolderImportPlan, String>,
    },
    ConfirmFolderImport(DuplicatePolicy),
    CancelFolderImport,
    FolderImportCompleted {
        target: ArchiveTarget,
        result: Result<FolderImportOutcome, String>,
    },
    ExportAll,
    ExportSelected,
    ExportFolderResult(Option<PathBuf>),
    ExportCompleted {
        target: ArchiveTarget,
        result: Result<(usize, Vec<String>), String>,
    },
    /// Export the selected archive's storage-order names in the compact
    /// manifest format used by the original IMG Editor.
    ExportEntryList,
    ExportEntryListResult(Option<PathBuf>),
    ExportEntryListCompleted {
        archive_index: usize,
        archive_name: String,
        archive_path: Option<PathBuf>,
        archive_generation: u64,
        path: PathBuf,
        count: usize,
        result: Result<(), String>,
    },
    /// Compare the selected archive against a previously exported entry list.
    CompareWithList,
    CompareManifestResult(Option<PathBuf>),
    CompareCompleted {
        request_id: u64,
        archive_index: usize,
        archive_name: String,
        archive_path: Option<PathBuf>,
        archive_generation: u64,
        manifest_path: PathBuf,
        result: Result<
            (
                crate::compare::ParsedManifest,
                crate::compare::CompareReport,
            ),
            String,
        >,
    },
    CompareCaseSensitivityToggled(bool),
    CompareShowArchiveOnlyToggled(bool),
    CopyCompareMissing,
    CloseCompare,

    SelectAll,
    InvertSelection,
    ClearSelection,
    DeleteSelected,
    StartRename,
    RenameInputChanged(String),
    CommitRename,
    CancelRename,
    CancelActive,

    SearchChanged(String),
    /// Clear the search box, reset the filter, and refocus the input.
    ClearSearch,
    SearchPredictMove(i32),
    SearchPredictCommit,
    SearchPredictDismiss,
    SearchPredictPick(usize),
    SearchPickDidYouMean,
    /// A left click that no widget captured: dismiss the search
    /// prediction dropdown if it is open.
    UncapturedPress,
    /// Click on the search strip's label area: focus the input and keep
    /// the prediction dropdown alive.
    FocusSearchInput,
    SearchFocusChanged(bool),
    RenameFocusChanged(bool),
    DebounceTick,
    RefreshFilter,

    CopySelectedEntryDetails,
    CopyLogs,

    EntryClicked(usize),
    EntryDoubleClicked(usize),
    EntryRightClicked(usize),
    EntryContextAction(EntryAction),
    HideContextMenu,
    ModifiersChanged(Modifiers),
    PointerMoved(Point),
    EntryTableHoverChanged(bool),
    AnimationTick(std::time::Instant),
    /// One host frame while an animation session can advance. The
    /// transport clock advances only here, never during drawing.
    AnimationFrame(std::time::Instant),
    /// Load the built-in synthetic animation demo (no game data).
    AnimationDemoStart,
    /// Leave the synthetic demo and clear the viewer.
    AnimationDemoExit,
    /// Open the file picker for a loose `Anim/*.agr` animation group.
    PickAgrFile,
    /// Result of the loose AGR file picker.
    AgrFileChosen(Option<std::path::PathBuf>),
    AnimationSelectClip(crate::inspector::animation::ClipId),
    /// Pick a different IFP pack from the dock (GTA IFP playback).
    AnimationSelectIfp(usize),
    /// Re-play the retained AGR clip set on another archive model.
    AnimationSelectModel(usize),
    AnimationTogglePlay,
    AnimationStop,
    AnimationSeek(f64),
    AnimationStep(i32),
    AnimationJumpToStart,
    AnimationJumpToEnd,
    AnimationScrubStart(f64),
    AnimationScrubTo(f64),
    AnimationScrubEnd,
    /// Focus loss during a timeline drag: cancel scrubbing (keep time, pause)
    /// instead of resuming playback.
    AnimationScrubCancel,
    AnimationSetSpeed(f64),
    AnimationSetLoop(crate::inspector::animation::transport::LoopMode),
    AnimationSetRootPolicy(crate::inspector::animation::pose::RootMotionPolicy),
    AnimationToggleFollowRoot(bool),
    AnimationToggleSkeleton(bool),
    AnimationToggleGroundClip(bool),
    AnimationRangeDragStart(f64),
    AnimationRangeDragEnd(f64),
    AnimationFrameRest,
    AnimationFramePose,
    AnimationFrameMotion,
    AnimationToggleMotionPath(bool),
    AnimationToggleCrossfade(bool),
    AutoScrollStarted,
    AutoScrollEnded,
    /// Escape ends autoscroll and dismisses the search prediction dropdown.
    AutoScrollEscape,

    /// Internal wrapper delivering a native OS file/folder dialog outcome so
    /// `App::native_dialog_open` is always cleared before routing the payload.
    NativeDialogFinished(Box<Message>),

    ShowAbout,
    HideAbout,
    ShowWelcome,
    HideWelcome,
    ToggleWelcomePersist(bool),
    ToggleUpdateDisabled(bool),
    ToggleUpdateNotifyDisabled(bool),
    ShowUnsupported(PathBuf),
    HideUnsupported,
    VisitRepository,
    OpenReleases,
    HideUpdateStatus,

    CheckUpdatesManual,
    UpdateResultReceived(UpdateResult),

    SetTheme(ThemeMode),
    /// Language menu: follow Windows or pick a language.
    SetLanguage(crate::i18n::LanguageSetting),
    ToastTimeout,
    TickProgress,
    PaneResized(pane_grid::ResizeEvent),
    OpenLastExportFolder,
    SortBy(SortColumn),
    ScrollOffsetChanged {
        y: f32,
        max_y: f32,
        viewport_height: f32,
    },

    FilesDropped(PathBuf),
    FlushDroppedFiles,

    /// Toolbar "Validate textures": profile every TXD in the selected
    /// archive against the per-game compatibility tables.
    /// Opens the game-picker popup for texture validation.
    OpenValidatorPopup,
    /// Closes the validator popup without running anything.
    CloseValidatorPopup,
    /// Runs the texture validator against one game profile.
    ValidateArchiveFor(&'static str),
    /// Toggles the validator's entry-row tinting.
    SetCompatHighlight(bool),
    /// Grab the tab-width divider.
    TabResizeStarted,
    /// Cursor x while dragging the divider.
    TabResizeMoved(f32),
    /// Release the tab-width drag; persists the width.
    TabResizeEnded,
    /// User acknowledged the pre-save report and wants to write.
    SaveCheckConfirmed,
    /// Toggle the dialog's lossless header-repair checkbox.
    SaveCheckFixToggled(bool),
    /// User cancelled at the pre-save report.
    SaveCheckCancelled,
    /// Replace the selected texture (opens the image picker).
    TextureReplaceRequested,
    /// Image picker came back for a replacement. `attempt` invalidates
    /// results from a superseded picker or re-plan.
    ReplaceImagePicked {
        attempt: u64,
        path: Option<PathBuf>,
    },
    /// Background planning finished for a replacement.
    ReplacePlanned {
        attempt: u64,
        result: Box<Result<ReplacePlanReady, String>>,
    },
    /// The dialog's format pick changed; re-plan.
    ReplaceFormatChanged(crate::compat::encode::EncodeFormat),
    /// Toggle high-quality DXT for the replacement; re-plan.
    ReplaceHighQualityToggled(bool),
    /// Background re-plan finished.
    ReplacePlanRefreshed {
        attempt: u64,
        result: Box<Result<ReplacePlanReady, String>>,
    },
    /// Apply the replacement.
    ReplaceConfirmed,
    /// Background replacement finished.
    ReplaceApplied {
        target: ArchiveTarget,
        /// The archive's entry generation when the replace was confirmed.
        generation: u64,
        entry_index: usize,
        result: Result<AppliedBytes, String>,
    },
    /// Dismiss the replace dialog.
    ReplaceCancelled,
    /// Author a new TXD from an image (opens the image picker).
    ImportImageAsTxdRequested,
    /// Image picker came back for TXD authoring. `attempt` invalidates
    /// results from a superseded picker or re-plan.
    NewTxdImagePicked {
        attempt: u64,
        path: Option<PathBuf>,
    },
    /// Background planning finished for a new TXD.
    NewTxdPlanned {
        attempt: u64,
        result: Box<Result<NewTxdPlanReady, String>>,
    },
    /// The dialog's name field changed.
    NewTxdNameChanged(String),
    /// The dialog's format pick changed; re-plan.
    NewTxdFormatChanged(crate::compat::encode::EncodeFormat),
    /// Toggle high-quality DXT for the new TXD; re-plan.
    NewTxdHighQualityToggled(bool),
    /// Author the new TXD entry.
    NewTxdConfirmed,
    /// Dismiss the new-TXD dialog.
    NewTxdCancelled,
    /// Convert every selected TXD texture to the target dialect.
    BulkConvertRequested,
    /// Background bulk planning finished.
    BulkConvertPlanned(Box<Result<BulkPlanReady, String>>),
    /// Apply the bulk conversion.
    BulkConvertConfirmed,
    /// Background bulk conversion finished.
    BulkConvertApplied {
        target: ArchiveTarget,
        archive_index: usize,
        archive_generation: u64,
        source_label: String,
        source_path: Option<PathBuf>,
        result: Result<SavePatches, String>,
    },
    /// Dismiss the bulk-convert dialog.
    BulkConvertCancelled,
    /// Open a fullscreen full-quality texture preview from a converter
    /// dialog. The snapshot shares the dialog state's pixels (Arc-cheap).
    OpenTextureFullscreen(TextureSnapshot),
    /// Close the fullscreen texture preview.
    CloseTextureFullscreen,
    /// Background header repair finished; apply the patches and save.
    SaveFixesReady {
        target: ArchiveTarget,
        /// The archive's entry generation the patches were planned for.
        generation: u64,
        patches: SavePatches,
        path: PathBuf,
        version: crate::parser::ImgVersion,
        remove_existing: bool,
    },
    /// Show a toast produced by a background task.
    ShowToast(String),
    /// Background external 3D viewer export/launch finished.
    ExternalViewerFinished {
        archive_index: usize,
        archive_name: String,
        event: ViewerEvent,
        built_ide_map: Option<BuiltIdeMap>,
    },
    /// Window close button pressed; may open the unsaved-changes guard.
    WindowCloseRequested(iced::window::Id),
    /// Custom title bar: move, resize, and caption buttons.
    WindowChrome(ChromeMessage),
    /// Save from the unsaved-changes guard (then close).
    CloseGuardSave,
    /// Discard from the unsaved-changes guard.
    CloseGuardDiscard,
    /// Cancel from the unsaved-changes guard.
    CloseGuardCancel,
    /// The quit fade finished (or its deadline passed); close the window.
    QuitFadeDone,
    /// The native window has been hidden; it is now safe to release Iced's
    /// surface and destroy the window.
    QuitWindowHidden,
    /// Content probe finished; the hint is advisory only.
    TargetProbed {
        archive_index: usize,
        hint: Option<crate::compat::hint::TargetHint>,
    },
    CompatibilityValidated {
        target: ArchiveTarget,
        /// The archive's entry generation the scan read.
        generation: u64,
        result: Result<crate::compat::scan::ScanReport, String>,
    },

    TextureDecodeRequested,
    TextureDecoded {
        archive_index: usize,
        index: usize,
        result: Result<Arc<Vec<DecodedTexture>>, String>,
    },
    TextureSelect(usize),
    TextureExport,
    TextureExportFolderResult(Option<PathBuf>),
    TextureUvToggled(bool),
    ViewTextureGridToggled(bool),
    ViewTextureGridSize(u32),
    SetNavigationGizmoVisible(bool),
    ToggleAutoscrollMomentum(bool),
    ToggleMotionEffects(bool),
    /// View ▸ Open .img/.dir from Explorer: register or remove the per-user
    /// file association (see `file_association`).
    SetFileAssociation(bool),
    /// An archive path passed on the command line (Explorer's "Open").
    OpenFromCommandLine(PathBuf),
    ToggleSelectionPulse(bool),
    ToggleClickRipple(bool),
    ToggleIconMicroMotion(bool),
    ToggleSearchBar(bool),
    ToggleSearchSelectionContext(bool),
    ToggleLiteralFileTypes(bool),
    ToggleContextAccumulate(bool),
    ToggleAlwaysOnTop(bool),

    ExportEmbeddedTexturesRequest {
        entry_index: usize,
        nif_basename: String,
    },
    ExportEmbeddedTexturesFolderResult {
        entry_index: usize,
        nif_basename: String,
        folder: Option<PathBuf>,
    },
    ExportEmbeddedTexturesCompleted {
        entry_index: usize,
        nif_basename: String,
        result: Result<crate::inspector::texture_export::ExportReport, String>,
    },

    Viewer3dRequestLoad {
        archive_index: usize,
        entry_index: usize,
    },
    Viewer3dLoadSelected,
    /// Load an animation group (AGR) together with its associated model
    /// and install it as an animated viewer session. The animation bytes
    /// come from `agr_entry` (archive) or `agr_path` (loose `Anim/*.agr`);
    /// the model always comes from the archive.
    ViewerAgrLoadRequest {
        archive_index: usize,
        agr_entry: Option<usize>,
        agr_path: Option<std::path::PathBuf>,
        model_entry: usize,
        /// HXD naming catalog and the AGR stem used to select compound-catalog
        /// rows. Names are resolved after AGR parsing so chunk sizes can reject
        /// stale catalog entries safely.
        hxd_record: Option<crate::inspector::animation::hxd::HxdRecord>,
        hxd_source: String,
        /// Monotonic dispatch id; stale completions are dropped.
        serial: u64,
    },
    ViewerAgrLoadCompleted {
        serial: u64,
        result: Result<AgrLoadOutcome, String>,
    },
    Viewer3dLoadCompleted {
        archive_index: usize,
        entry_index: usize,
        /// The archive generation at request time. A completion from an
        /// older generation (entries mutated while the load ran) must not
        /// resolve onto the new data at the same entry index.
        generation: u64,
        result: Result<Arc<crate::inspector::scene3d::Scene>, String>,
        /// An `IdeMap` freshly built by the load task, so the app can
        /// memoize it per game root. `None` when a cached map was reused or
        /// the archive has no game root.
        ide_map: Option<BuiltIdeMap>,
    },
    Viewer3dSelectTab(InspectorTab),
    Viewer3dClear,
    Viewer3dReset,
    Viewer3dToggleCenterOrigin,
    Viewer3dToggleWireframe,
    Viewer3dToggleGrid,
    Viewer3dToggleCullBackfaces,
    Viewer3dToggleTextured,
    Viewer3dToggleAlphaBlend,

    // Sort Manager dialog. The dialog edits a draft copy of the
    // active archive's SortChain; "Apply" commits the draft to the
    // archive + the global default. SlotIndex is a NewType so the
    // compiler refuses accidental cross-pollination with other
    // numeric state in the handler.
    OpenSortManager,
    CloseSortManager,
    SortApplyDraft,
    SortResetDraft,
    SortAddSlot,
    SortRemoveSlot(SortSlotIndex),
    SortMoveSlotUp(SortSlotIndex),
    SortMoveSlotDown(SortSlotIndex),
    SortToggleSlotEnabled(SortSlotIndex),
    SortSetSlotKey(SortSlotIndex, crate::sort::SortKey),
    SortSetSlotDirection(SortSlotIndex, crate::sort::SortDirection),
    SortSelectPreset(SortPreset),

    // ---- Drag-and-drop between archives ----
    /// User started dragging selected entries from a source archive
    /// tab. The App's `drag_state` is updated to remember the source
    /// archive + the entry indices being moved.
    ArchiveDragStarted {
        source: usize,
    },
    /// Mouse moved while dragging. The optional `over` argument is
    /// the archive index the cursor is currently over (from
    /// `on_enter` / `on_exit` events on the tab strip). `None` means
    /// the cursor is over empty space.
    ArchiveDragMoved {
        over: Option<usize>,
    },
    /// User released the mouse. If `over` is set, the entries are
    /// moved from the source to that archive; otherwise the drag is
    /// cancelled. The source is in the App's drag_state, not in the
    /// message, to avoid passing it through every event.
    ArchiveDragReleased,
    /// Cancel the drag in progress (Escape pressed, focus lost,
    /// window close, etc.). Distinct from "released" because the
    /// latter implies an explicit drop target.
    ArchiveDragCancelled,
}

/// NewType around `usize` that names a slot inside the Sort Manager's
/// draft chain. Using a distinct type prevents the compiler from
/// accepting a row index where a slot index is expected (or vice
/// versa) — both are `usize` underneath, but the wrappers make the
/// call sites self-documenting and catch bugs at the type level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SortSlotIndex(pub usize);

/// Built-in sort presets the user can apply with one click. The
/// index matches the dropdown order in `view.rs`; the payload is
/// the chain shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SortPreset {
    NameAZ,
    NameZA,
    TypeThenName,
    SizeDesc,
    OffsetAsc,
}

impl SortPreset {
    /// Convert this preset to a `SortChain`. Each preset is a
    /// single fixed chain the user can further edit (toggle
    /// directions, add tiebreakers, etc.) before applying.
    pub fn to_chain(self) -> crate::sort::SortChain {
        use crate::sort::{SortChain, SortDirection, SortKey, SortPriority};
        let p = |key, dir| SortPriority {
            enabled: true,
            key,
            direction: dir,
        };
        match self {
            SortPreset::NameAZ => SortChain::new([p(SortKey::Name, SortDirection::Ascending)]),
            SortPreset::NameZA => SortChain::new([p(SortKey::Name, SortDirection::Descending)]),
            SortPreset::TypeThenName => SortChain::new([
                p(SortKey::Type, SortDirection::Ascending),
                p(SortKey::Name, SortDirection::Ascending),
            ]),
            SortPreset::SizeDesc => SortChain::new([p(SortKey::Size, SortDirection::Descending)]),
            SortPreset::OffsetAsc => SortChain::new([p(SortKey::Offset, SortDirection::Ascending)]),
        }
    }

    /// Display name for the dropdown. Kept here (not in `view.rs`)
    /// so the preset list reads top-to-bottom in one place.
    pub fn label(self) -> String {
        match self {
            SortPreset::NameAZ => t::sort_preset_name_az(),
            SortPreset::NameZA => t::sort_preset_name_za(),
            SortPreset::TypeThenName => t::sort_preset_type_then_name(),
            SortPreset::SizeDesc => t::sort_preset_size_desc(),
            SortPreset::OffsetAsc => t::sort_preset_offset_asc(),
        }
    }

    /// All presets in picker order. Used by the dropdown to
    /// populate its list without hard-coding it in `view.rs`.
    pub const ALL: &'static [SortPreset] = &[
        SortPreset::NameAZ,
        SortPreset::NameZA,
        SortPreset::TypeThenName,
        SortPreset::SizeDesc,
        SortPreset::OffsetAsc,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorTab {
    Export,
    Model3D,
    Texture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RippleTarget {
    Entry {
        archive_index: usize,
        entry_index: usize,
    },
    ArchiveTab(usize),
    InspectorTab(InspectorTab),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct RippleState {
    target: RippleTarget,
    origin: Option<Point>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryAction {
    CopyName,
    Rename,
    Delete,
    Export,
    Render,
    RenderExternal,
    ViewTextures,
    ExportEmbeddedTextures,
    ViewIfpAnimation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Table,
    Info,
}

/// Whether two paths name the same archive (`.dir`/`.img` pairs count as one;
/// Windows paths compare without case).
fn same_archive_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    let a = crate::parser::canonical_img_path(a);
    let b = crate::parser::canonical_img_path(b);
    #[cfg(windows)]
    {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// A free name for an entry moved into an archive that already uses its
/// name: `name.bak`, then `name~2.bak`, `name~3.bak`…, with `name` shortened
/// so the result always fits the archive's name field.
fn backup_entry_name(
    name: &str,
    taken: &crate::collections::HashSet<compact_str::CompactString>,
    version: ImgVersion,
) -> compact_str::CompactString {
    for attempt in 1_u32.. {
        let suffix = if attempt == 1 {
            ".bak".to_string()
        } else {
            format!("~{attempt}.bak")
        };
        let mut keep = name.len();
        let candidate = loop {
            let candidate = format!("{}{suffix}", &name[..keep]);
            if keep == 0 || crate::parser::entry_name_problem(&candidate, version).is_none() {
                break candidate;
            }
            keep -= 1;
        };
        let lower = crate::collections::compact_to_lowercase(&candidate);
        if !taken.contains(&lower) {
            return compact_str::CompactString::from(candidate);
        }
    }
    unreachable!("a finite name set always leaves a free numbered name")
}

/// Stable identity for an archive targeted by an asynchronous task (import,
/// save, pack, export, validation, texture replace).
///
/// Carrying the archive's id alongside the slot index lets completions and
/// pre-flight confirmations survive another tab closing (which shifts
/// indices) or a Save as (which renames the archive), and discard safely if
/// the target archive itself was closed: a reopened file is a new tab with
/// a new id. Two targets are equal when they name the same archive; `index`
/// is only the slot where it was last seen and `task` the task it was
/// issued to.
#[derive(Debug, Clone)]
pub struct ArchiveTarget {
    pub index: usize,
    /// The archive's session-unique id ([`ArchiveInfo::uid`]).
    pub uid: u64,
    /// The background task this target was issued to, if any; its result
    /// releases that task's claim on the archive.
    pub task: Option<u64>,
}

/// What a background task does to its archive, which decides what may run
/// alongside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    /// Saves or swaps back a copy of the archive (save, pack, folder
    /// import, and the pre-save check and repair plan leading into a
    /// save), so an edit made meanwhile would be lost: edits wait.
    Rewrites,
    /// Reads a snapshot (export, validation) or prepares patches that are
    /// checked against the archive's generation (Fix & Save, conversions).
    Reads,
}

/// A background task holding a claim on an archive until its result is
/// handled on the UI thread. The worker releases `progress` before that
/// result arrives, so `progress` alone would let an edit slip in between.
#[derive(Debug, Clone)]
pub struct ArchiveTask {
    pub id: u64,
    pub target: ArchiveTarget,
    pub kind: TaskKind,
}

impl Message {
    /// The archive target a background task's result was issued for.
    fn finished_task(&self) -> Option<&ArchiveTarget> {
        match self {
            Message::SaveCompleted { target, .. }
            | Message::PackCompleted { target, .. }
            | Message::FolderImportCompleted { target, .. }
            | Message::ExportCompleted { target, .. }
            | Message::CompatibilityValidated { target, .. }
            | Message::SaveFixesReady { target, .. }
            | Message::ReplaceApplied { target, .. }
            | Message::BulkConvertApplied { target, .. } => Some(target),
            _ => None,
        }
    }
}

impl ArchiveTarget {
    fn from_archive(index: usize, archive: &ArchiveInfo) -> Self {
        Self {
            index,
            uid: archive.uid,
            task: None,
        }
    }

    fn matches(&self, archive: &ArchiveInfo) -> bool {
        archive.uid == self.uid
    }
}

impl PartialEq for ArchiveTarget {
    fn eq(&self, other: &Self) -> bool {
        self.uid == other.uid
    }
}

impl Eq for ArchiveTarget {}

/// An import paused at the pre-flight format-check dialog because at
/// least one file carries a format the target engine cannot consume.
#[derive(Debug, Clone)]
pub struct PendingImport {
    pub target: ArchiveTarget,
    pub paths: Vec<PathBuf>,
    /// Folder imports resume through their plan + chosen duplicate policy.
    pub folder: Option<(FolderImportPlan, DuplicatePolicy)>,
    /// Duplicate handling for file imports; `None` asks.
    pub on_duplicate: Option<DuplicatePolicy>,
    pub checks: Vec<crate::compat::scan::ImportFileCheck>,
}

/// An import that finished preparing while its archive was busy (saving,
/// packing, folder import, export or validation). Those tasks work on a
/// copy and save or swap it back, so the import waits until they end.
#[derive(Debug, Clone)]
pub struct DeferredImport {
    pub target: ArchiveTarget,
    pub checked: bool,
    pub on_duplicate: Option<DuplicatePolicy>,
    pub batch: crate::parser::PreparedImportBatch,
}

/// A prepared import paused because some files are named like entries
/// already in the archive, or like each other.
#[derive(Debug, Clone)]
pub struct PendingDuplicates {
    pub target: ArchiveTarget,
    pub checked: bool,
    pub batch: crate::parser::PreparedImportBatch,
    /// The colliding names, once each, in batch order, with the ticks.
    pub conflicts: Vec<crate::editor::DuplicateImport>,
}

impl PendingImport {
    /// Files that fail the target's dialect, worst verdict first.
    pub fn flagged(&self) -> Vec<&crate::compat::scan::ImportFileCheck> {
        let mut flagged: Vec<_> = self
            .checks
            .iter()
            .filter(|check| check.has_issues())
            .collect();
        flagged.sort_by_key(|check| std::cmp::Reverse(check.worst));
        flagged
    }
}

/// A save waiting on the pre-save report. `issue` is `None` while a
/// validation scan is still running; it is filled once the report lands,
/// and the save proceeds silently when nothing needs review.
#[derive(Debug, Clone)]
pub struct PendingSave {
    pub target: ArchiveTarget,
    pub path: PathBuf,
    pub version: crate::parser::ImgVersion,
    pub remove_existing: bool,
    pub issue: Option<crate::compat::save::SaveIssue>,
    /// The dialog's repair checkbox: patch fixable DXT headers before
    /// writing. Only meaningful when the issue has fixable reports.
    pub fix: bool,
}

/// Close or quit waiting on the unsaved-changes guard.
#[derive(Debug, Clone, Copy)]
pub enum PendingClose {
    /// Closing one archive tab (dirty).
    Archive(usize),
    /// The window close button, with at least one dirty archive open.
    Window(iced::window::Id),
}

/// Patched entry bytes from the background normalize pass, with a
/// compact `Debug` so message dumps never print megabytes of pixels.
#[derive(Clone)]
pub struct SavePatches(pub Vec<(usize, Arc<Vec<u8>>)>);

impl SavePatches {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SavePatches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SavePatches({} entries)", self.0.len())
    }
}

/// A conversion plan with a compact `Debug`: plans carry preview
/// pixels, and message dumps must stay readable.
#[derive(Clone)]
pub struct CompactPlan(pub Arc<crate::compat::convert::ConversionPlan>);

impl std::fmt::Debug for CompactPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ConversionPlan({} -> {})",
            self.0.source_label, self.0.format_label
        )
    }
}

/// Applied entry bytes with a compact `Debug`.
#[derive(Clone)]
pub struct AppliedBytes(pub Arc<Vec<u8>>);

impl std::fmt::Debug for AppliedBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AppliedBytes({} bytes)", self.0.len())
    }
}

/// Planning result for a texture replacement.
#[derive(Clone)]
pub struct ReplacePlanReady {
    pub archive_index: usize,
    pub entry_index: usize,
    pub texture_index: usize,
    pub source_path: PathBuf,
    pub source_name: String,
    pub texture_name: String,
    pub before: Option<(u32, u32, Arc<Vec<u8>>)>,
    pub plan: CompactPlan,
    pub entry: crate::archive::EntryInfo,
    pub archive_path: Option<PathBuf>,
    pub target: &'static crate::compat::games::GameProfile,
    pub archive_name: String,
}

impl std::fmt::Debug for ReplacePlanReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplacePlanReady")
            .field("archive_index", &self.archive_index)
            .field("entry_index", &self.entry_index)
            .field("texture_index", &self.texture_index)
            .field("source_name", &self.source_name)
            .field("texture_name", &self.texture_name)
            .field("plan", &self.plan)
            .finish()
    }
}

/// Open replace-dialog state.
pub struct ReplaceState {
    pub archive_index: usize,
    pub entry_index: usize,
    pub texture_index: usize,
    pub source_path: PathBuf,
    pub source_name: String,
    pub texture_name: String,
    /// The entry's source (archive or loose file) for re-reading bytes.
    pub entry: crate::archive::EntryInfo,
    pub archive_path: Option<PathBuf>,
    pub target: &'static crate::compat::games::GameProfile,
    pub archive_name: String,
    pub chooser: crate::compat::encode::EncodeFormat,
    /// High-quality DXT (iterative cluster fit) for this plan.
    pub high_quality: bool,
    pub plan: CompactPlan,
    pub before_handle: iced::widget::image::Handle,
    /// The source texture's dimensions, for the fullscreen preview.
    pub before_dims: (u32, u32),
    pub after_handle: iced::widget::image::Handle,
    pub planning: bool,
}

/// Planning result for a new TXD entry.
#[derive(Clone)]
pub struct NewTxdPlanReady {
    pub archive_index: usize,
    pub source_path: PathBuf,
    pub source_name: String,
    pub texture_name: String,
    pub target: &'static crate::compat::games::GameProfile,
    pub plan: CompactPlan,
}

impl std::fmt::Debug for NewTxdPlanReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewTxdPlanReady")
            .field("archive_index", &self.archive_index)
            .field("source_name", &self.source_name)
            .field("texture_name", &self.texture_name)
            .field("plan", &self.plan)
            .finish()
    }
}

/// Open new-TXD dialog state.
pub struct NewTxdState {
    pub archive_index: usize,
    pub source_path: PathBuf,
    pub source_name: String,
    pub texture_name: String,
    pub target: &'static crate::compat::games::GameProfile,
    pub chooser: crate::compat::encode::EncodeFormat,
    /// High-quality DXT (iterative cluster fit) for this plan.
    pub high_quality: bool,
    pub plan: CompactPlan,
    /// Downscaled inline preview for the dialog.
    pub preview_handle: iced::widget::image::Handle,
    /// Full-resolution encoded-result pixels for the fullscreen view.
    pub after_handle: iced::widget::image::Handle,
    pub planning: bool,
}

/// Largest dimension of the inline (non-fullscreen) dialog preview. The
/// fullscreen view always shows the untouched full-resolution pixels.
const INLINE_PREVIEW_MAX_DIM: u32 = 512;

/// A fullscreen texture preview: the dialog state owns the full-resolution
/// pixels, this snapshot only borrows them for the overlay (an `Arc`-cheap
/// handle clone), so closing the dialog releases everything at once.
#[derive(Clone)]
pub struct TextureSnapshot {
    pub handle: iced::widget::image::Handle,
    pub width: u32,
    pub height: u32,
    pub label: String,
}

impl std::fmt::Debug for TextureSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "TextureSnapshot({:?}, {}x{})",
            self.label, self.width, self.height
        )
    }
}

/// One entry's bulk-conversion plan.
#[derive(Clone)]
pub struct BulkEntryPlan {
    pub entry_index: usize,
    pub file_name: String,
    /// Snapshot of the planned entry so the conversion task reads entry
    /// data without cloning the whole archive into the task.
    pub entry: EntryInfo,
    /// (texture index, texture name, plan) for textures needing work.
    pub textures: Vec<(usize, String, CompactPlan)>,
    pub skipped_native: usize,
    pub failed: usize,
}

impl std::fmt::Debug for BulkEntryPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "BulkEntryPlan({} textures, {} skipped, {} failed)",
            self.textures.len(),
            self.skipped_native,
            self.failed
        )
    }
}

/// Bulk-conversion planning result.
#[derive(Clone)]
pub struct BulkPlanReady {
    pub archive_index: usize,
    pub archive_generation: u64,
    pub source_label: String,
    pub source_path: Option<PathBuf>,
    pub entries: Vec<BulkEntryPlan>,
    /// How many entries went into the plan (even when empty), so an empty
    /// result can explain itself.
    pub selected_count: usize,
    /// Selected entries skipped because they aren't TXD containers.
    pub ignored_non_txd: usize,
}

impl std::fmt::Debug for BulkPlanReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "BulkPlanReady({} entries from {})",
            self.entries.len(),
            self.source_label
        )
    }
}

/// Open bulk-convert dialog state.
pub struct BulkConvertState {
    pub archive_index: usize,
    pub archive_generation: u64,
    pub source_label: String,
    pub source_path: Option<PathBuf>,
    pub entries: Vec<BulkEntryPlan>,
    /// Selected entries skipped because they aren't TXD containers; shown
    /// in the dialog so the scope of the conversion is never a surprise.
    pub ignored_non_txd: usize,
}

pub struct App {
    pub editor: Editor,
    pub config: Config,
    pub search: String,
    pub rename_buffer: String,
    search_focused: bool,
    rename_focused: bool,
    /// Fuzzy-search prediction rows: `(entry index, display name)`,
    /// best match first. Only the top few are kept.
    pub(crate) search_predictions: Vec<(usize, String)>,
    /// Index into the virtual prediction list (`search_predictions`
    /// plus the optional did-you-mean row) highlighted by keyboard
    /// navigation.
    pub(crate) prediction_index: Option<usize>,
    /// "Did you mean …" suggestion: `(entry index, display name)`,
    /// populated when the query matches nothing but a Jaro-Winkler
    /// near-miss exists.
    pub(crate) did_you_mean: Option<(usize, String)>,
    /// Set when the user dismisses the prediction dropdown with
    /// Escape; reset on the next query change.
    predictions_dismissed: bool,
    pending_shortcut: Option<Shortcut>,
    pending_search_focus: Option<bool>,
    pending_rename_focus: Option<bool>,
    pub show_about: bool,
    pub show_welcome: bool,
    pub welcome_persist: bool,
    pub show_unsupported: Option<PathBuf>,
    pub show_update_status: Option<String>,
    pub update_state: UpdateState,
    pub update_check_manual: bool,
    pub toast: Option<String>,
    pub pending_folder_import: Option<(ArchiveTarget, FolderImportPlan)>,
    /// Import waiting on the pre-flight format check dialog.
    pub pending_import: Option<PendingImport>,
    /// Imports waiting on the duplicate-names dialog, which shows the
    /// front one. Batches for the same archive merge into one entry.
    pub pending_duplicates: VecDeque<PendingDuplicates>,
    /// Imports waiting for their archive's running task to end.
    pub deferred_imports: Vec<DeferredImport>,
    /// Background tasks holding a claim on an archive.
    pub tasks_in_flight: Vec<ArchiveTask>,
    /// Tasks whose archive was closed while they ran; their results are
    /// dropped so they can never land on a reopened copy.
    orphaned_tasks: Vec<u64>,
    next_task_id: u64,

    /// Paths accumulated from one OS drag-and-drop burst before flushing
    /// them as a single batch.
    pending_drop_paths: Vec<PathBuf>,
    drop_flush_scheduled: bool,
    /// Save waiting on the pre-save report dialog (or on a validation
    /// scan that has to finish first).
    pub pending_save: Option<PendingSave>,
    /// (archive, entry) waiting on the image picker for a replacement.
    pub replace_request: Option<(usize, usize)>,
    /// Attempt counter for the replace flow: background results from a
    /// superseded picker or re-plan are dropped instead of re-opening
    /// the dialog.
    pub replace_attempt: u64,
    /// Attempt counter for the new-TXD flow (same purpose).
    pub new_txd_attempt: u64,
    /// True while the new-TXD image picker is open (guards double
    /// opens from repeated toolbar clicks).
    pub new_txd_picker_open: bool,
    /// True while a new-TXD plan is being prepared in the background
    /// (no dialog exists yet; a second request would invalidate it).
    pub new_txd_plan_in_flight: bool,
    /// True while a replace plan is being prepared in the background.
    pub replace_plan_in_flight: bool,
    /// Open replace-texture dialog state (Phase B).
    pub pending_replace: Option<ReplaceState>,
    /// Open new-TXD dialog state (Phase B).
    pub pending_new_txd: Option<NewTxdState>,
    /// Open bulk-convert dialog state (Phase B).
    pub pending_bulk: Option<BulkConvertState>,
    /// Fullscreen texture preview opened from a converter dialog. The
    /// snapshot shares the dialog's full-resolution pixels; it is cleared
    /// together with the dialog so nothing outlives it.
    pub texture_fullscreen: Option<TextureSnapshot>,
    /// Close/quit waiting on the unsaved-changes guard.
    pub pending_close: Option<PendingClose>,
    /// After a successful save of this archive, close it (the
    /// unsaved-changes guard's "Save" path).
    pub close_after_save: Option<ArchiveTarget>,
    /// Window being faded out before closing.
    pub quitting: Option<iced::window::Id>,
    /// True while a native OS file/folder dialog is opening or displayed.
    /// Serializes native pickers across the async `window::latest` / `window::run`
    /// hops and keeps the owner window alive until the modal dialog closes.
    pub native_dialog_open: bool,
    /// Working copy of the sort chain while the Sort Manager
    /// dialog is open. Edits land here first; "Apply" commits the
    /// draft to the live archive + config. `None` when the dialog
    /// is closed.
    pub sort_draft: Option<crate::sort::SortChain>,
    /// `true` while the Sort Manager modal is visible.
    pub show_sort_manager: bool,
    /// Entry-list comparison report. The state remains present while the
    /// manifest is being read so the modal can show a bounded loading view.
    pub(crate) compare_state: Option<CompareState>,
    /// Guards the native compare-manifest picker against duplicate launches.
    pub(crate) compare_picker_open: bool,
    /// Guards the native entry-list export picker against duplicate launches.
    pub(crate) manifest_export_picker_open: bool,
    /// Normalized phase for the compare dialog's indeterminate spinner.
    pub(crate) compare_phase: f32,
    /// Monotonic identity for the current compare request. Archive identity
    /// alone is not enough when a canceled request is immediately replaced
    /// with another request for the same archive and manifest path.
    pub(crate) compare_request_id: u64,
    /// True while the texture-validator game picker is visible.
    pub validator_popup_open: bool,
    /// Whether entry rows are tinted by their validator verdict.
    pub compat_highlight_enabled: bool,
    /// Archive-tab width in logical pixels (draggable divider).
    pub archive_tab_width: f32,
    /// Active tab-width drag; holds the last cursor x (NaN before the
    /// first move) so width changes track deltas without needing the
    /// strip's absolute origin.
    pub tab_resize_drag: Option<f32>,
    /// Whether `save_config()` may write to disk. Tests disable this so
    /// they never touch the user's real settings.ini.
    pub config_persist_enabled: bool,
    /// In-flight drag-and-drop between archive tabs. `None` when no
    /// drag is in progress. Holds the source archive + the entry
    /// indices being moved + the currently-hovered target. The
    /// `Drop` impl on this struct also implements "the drag was
    /// cancelled" — see the `clear` method — so dropping the
    /// value without committing cleanly resets the UI.
    pub drag_state: Option<crate::ui::drag::DragState>,
    pub last_export_selected_only: bool,
    pub panes: pane_grid::State<Pane>,
    pub context_menu: Option<(usize, usize)>,
    pub inspected_entry: Option<(usize, EntryInspection)>,
    /// Index into the decoded textures currently being viewed.
    pub selected_texture: usize,
    /// Whether the texture tab should draw the matching NIF UV layout.
    pub show_texture_uv: bool,
    /// Texture tab: Photoshop-style grid overlay.
    pub show_texture_grid: bool,
    /// Grid cells per axis for the texture grid overlay.
    pub texture_grid_divisions: u32,
    /// Archive/entry identity of the scene currently shown in the 3D viewer.
    /// Selection can change without destroying the current scene, so the UI
    /// uses this identity to avoid presenting a stale model as the new one.
    pub active_viewer_entry: Option<(usize, usize)>,
    /// Loading state for a cold 3D scene. Cache hits deliberately skip it.
    pub(crate) viewer_load: Option<ViewerLoadState>,
    /// Normalized position for the indeterminate model-loading spinner.
    pub(crate) viewer_load_phase: f32,
    pub scroll_y: f32,
    pub selected_inspector_tab: InspectorTab,
    pub viewer3d_handle: std::sync::Arc<crate::ui::viewer3d_widget::SceneHandle>,
    /// True when the search text has changed but the filtered list has not
    /// been updated yet. The filter is applied on a debounce tick so typing
    /// stays responsive even with large archives.
    pub filter_pending: bool,
    /// Mirrors the native Iced scrollable's active autoscroll mode so rows
    /// can stay inert until the next click stops it.
    pub autoscroll: bool,
    autoscroll_momentum: AutoScrollMomentum,
    /// Exact vertical range reported by the native Scrollable. The optional
    /// tail uses it to clamp its virtual offset to the real viewport range.
    entry_table_max_scroll_y: f32,
    /// Height of the entry-table viewport reported by Iced. Keeping this
    /// alongside the maximum offset lets row-reveal operations clamp against
    /// the newly restored list instead of a stale filtered-list range.
    entry_table_viewport_height: f32,
    entry_table_viewport_known: bool,
    entry_table_hovered: bool,
    /// Native-autoscroll control notice shown once per session.
    autoscroll_notice_shown: bool,
    pub modifiers: Modifiers,
    /// Retained AGR playback request for the dock's model picker.
    pub(crate) agr_playback: Option<AgrPlayback>,
    /// Monotonic AGR load id; completions carrying an older id are dropped.
    agr_serial: u64,
    pub animator: Animator,
    prev_tick: Option<std::time::Instant>,
    last_pointer_position: Option<Point>,
    /// Whether the frameless window is maximized: swaps the caption
    /// button icon and hides the resize edges.
    window_maximized: bool,
    title_drag: TitleDrag,
    /// Read once at startup and after each toggle, never per frame.
    file_association: AssociationState,
    entry_feedback_target: Option<(usize, usize)>,
    archive_tab_feedback_target: Option<usize>,
    inspector_tab_feedback_target: Option<InspectorTab>,
    ripple: Option<RippleState>,
    toast_pulses_remaining: u32,
    toast_pulse_target: f32,
    toast_start: Option<std::time::Instant>,
    /// How long the current toast stays up before auto-dismissal. Most
    /// toasts use the snappy default; the autoscroll notice uses
    /// a long duration so users can actually read the controls.
    toast_dismiss_after: Duration,
    /// Set by the autoscroll notice so the next toast-reveal
    /// tick adopts the long duration instead of the default.
    toast_extended_duration: bool,
    /// Text of the floating toast snackbar while it is visible or fading
    /// out. Mirrors `toast` but survives dismissal for the fade-out.
    pub(crate) toast_reveal_text: Option<String>,
    /// True while the toast snackbar is animating towards hidden.
    toast_reveal_fading: bool,
    /// Repeating 0..1 clock for the progress-bar shimmer sweep.
    pub(crate) shimmer_phase: f32,
    /// Repeating 0..1 clock for the empty-state idle animation.
    pub(crate) empty_state_phase: f32,
    /// Session-stable random tip shown while the workspace has no archives.
    pub(crate) empty_state_tip_index: usize,
    /// Decoded 3D scenes keyed by (archive file name, archive generation,
    /// entry index). Lets the viewer restore a previously loaded model
    /// instantly instead of re-reading + re-parsing the NIF. Memory bound
    /// via a byte-budgeted `quick_cache` LRU; invalidation is driven by the
    /// archive's `generation` counter (see `ArchiveInfo::invalidate_entry_caches`).
    scene_cache: SceneCache,
    /// Decoded AGR playback pairs (model + named library) keyed by (archive
    /// file name, generation, AGR source, model entry). A repeat load of the
    /// same pair — re-selecting an AGR, switching models back and forth —
    /// installs instantly instead of re-parsing. Same LRU/invalidation model
    /// as [`App::scene_cache`].
    agr_cache: AgrCache,
    /// Memoized `IdeMap` per game root directory. Building walks the game
    /// folder on disk, so it's built at most once per archive path per
    /// session and shared across loads by `Arc`.
    ide_maps: HashMap<PathBuf, std::sync::Arc<crate::inspector::texture::IdeMap>>,
}

/// Cache key for [`App::scene_cache`]. Uses the archive's unique file name
/// (see `Editor::archive_exists_by_name`) rather than the archive index, so
/// closing an archive cannot re-key stale scenes onto a different archive.
/// The generation counter folds in entry-list mutations.
type SceneCacheKey = (String, u64, usize);
/// The scene cache doubles as the single-flight registry for scene loads:
/// `get_value_or_guard` hands out a placeholder guard to exactly one loader,
/// concurrent requesters see a zero-timeout `Timeout`, and the loader
/// publishes the scene atomically with `guard.insert`. `Arc`-wrapped so a
/// guard can be claimed inside an async load task.
type SceneCache = std::sync::Arc<
    quick_cache::sync::Cache<SceneCacheKey, Arc<crate::inspector::scene3d::Scene>, SceneCpuWeight>,
>;

/// Weighs a cached scene by its estimated CPU-resident memory (mesh vertices,
/// triangle indices, and decoded RGBA textures), omitting the GPU-only
/// wire-edge index buffer. Overflow maps to the full cache budget so an
/// unmeasurable scene is conservatively evicted rather than pinned at 1 byte.
#[derive(Clone)]
struct SceneCpuWeight;

impl quick_cache::Weighter<SceneCacheKey, Arc<crate::inspector::scene3d::Scene>>
    for SceneCpuWeight
{
    fn weight(&self, _key: &SceneCacheKey, val: &Arc<crate::inspector::scene3d::Scene>) -> u64 {
        val.estimated_cpu_bytes()
            .unwrap_or(SCENE_CACHE_WEIGHT_CAPACITY)
            .max(1)
    }
}

/// Soft memory budget for the scene cache. Keeps roughly the last few dozen
/// typical game models (vertices + textures) resident. The cache is lazily
/// filled, so this is a ceiling, not an upfront allocation. Mobile targets
/// get a smaller ceiling: per-app memory budgets there are tight and the
/// OS kills processes that grow too large (jetsam/LMK), so evicting and
/// re-decoding a scene in milliseconds is the better trade.
#[cfg(any(target_os = "android", target_os = "ios"))]
const SCENE_CACHE_WEIGHT_CAPACITY: u64 = 64 * 1024 * 1024;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const SCENE_CACHE_WEIGHT_CAPACITY: u64 = 256 * 1024 * 1024;
const SCENE_CACHE_ITEM_CAPACITY: usize = 256;

/// A memoized `IdeMap` paired with the game root it was built from, shipped
/// back to the app by a 3D load task for memoization.
type BuiltIdeMap = (PathBuf, Arc<crate::inspector::texture::IdeMap>);

/// Identifies the AGR source of a cached animation load: an archive entry
/// index or a loose file path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum AgrCacheSource {
    Entry(usize),
    Path(PathBuf),
}

/// Cache key for [`App::agr_cache`]: archive identity + generation, the AGR
/// source, and the model entry the library plays on. Mirrors `SceneCacheKey`:
/// closing an archive cannot re-key stale libraries onto a new archive, and
/// the generation counter folds in entry-list mutations.
type AgrCacheKey = (String, u64, AgrCacheSource, usize);

/// Everything an AGR completion needs to install a session, cached so a
/// repeat load of the same AGR+model pair skips the parse and texture decode.
struct AgrCached {
    model: Arc<crate::inspector::animation::ModelAsset>,
    library: Arc<crate::inspector::animation::AnimationLibrary>,
    summary: String,
    models: Vec<(usize, String)>,
}

type AgrCache =
    std::sync::Arc<quick_cache::sync::Cache<AgrCacheKey, std::sync::Arc<AgrCached>, AgrWeight>>;

/// Weighs a cached AGR pair by its estimated CPU memory: mesh buffers,
/// decoded RGBA textures, skin influences, and clip key data.
#[derive(Clone)]
struct AgrWeight;

impl quick_cache::Weighter<AgrCacheKey, std::sync::Arc<AgrCached>> for AgrWeight {
    fn weight(&self, _key: &AgrCacheKey, val: &std::sync::Arc<AgrCached>) -> u64 {
        let mut bytes = 0u64;
        for mesh in &val.model.meshes {
            bytes += (mesh.vertices.len()
                * std::mem::size_of::<crate::inspector::scene3d::mesh::Vertex>())
                as u64;
            bytes += (mesh.indices.len() * 4) as u64;
            if let Some(skin) = &mesh.skin {
                bytes += (skin.joints.len() * 16 + skin.inverse_bind.len() * 64) as u64;
                bytes += (skin.weights.len()
                    * std::mem::size_of::<crate::inspector::animation::model::VertexSkin>())
                    as u64;
            }
            if let Some(texture) = &mesh.diffuse {
                bytes += texture.rgba.len() as u64;
            }
        }
        bytes += (val.model.nodes.len() * 96) as u64;
        for clip in &val.library.clips {
            for track in &clip.tracks {
                // Times and values are validated parallel arrays; value
                // entries are at most a quaternion (16 bytes).
                bytes += (track.channel.times().len() * 20) as u64;
                bytes += track.target.capacity() as u64;
            }
        }
        bytes.max(1)
    }
}

/// Soft memory budget for the AGR cache. A skinned ped with decoded textures
/// lands around 5-15 MiB, so this keeps roughly the last two dozen played
/// pairs resident.
#[cfg(any(target_os = "android", target_os = "ios"))]
const AGR_CACHE_WEIGHT_CAPACITY: u64 = 32 * 1024 * 1024;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const AGR_CACHE_WEIGHT_CAPACITY: u64 = 128 * 1024 * 1024;
const AGR_CACHE_ITEM_CAPACITY: usize = 256;

impl Default for App {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl App {
    pub fn new(config: Config) -> Self {
        crate::i18n::set_language(config.language.resolve());
        let show_welcome = !config.first_run_complete;
        let empty_state_tip_index = empty_state_tip_index();
        let mut editor = Editor::new();
        editor.set_default_sort_chain(config.default_sort_chain.clone());
        editor.file_type_literal = config.literal_file_types;
        editor.context_selection_accumulates = config.context_selection_accumulates;
        // View preferences are mirrored onto App fields so the view
        // builder doesn't reach through `self.config` for hot UI state.
        let show_texture_grid = config.show_texture_grid;
        let texture_grid_divisions = config.texture_grid_divisions;
        let viewer3d_handle = std::sync::Arc::new(crate::ui::viewer3d_widget::SceneHandle::new());
        viewer3d_handle.set_navigation_visible(config.show_navigation_gizmo);
        let (panes, pane) = pane_grid::State::new(Pane::Table);
        let mut panes = panes;
        panes.split(pane_grid::Axis::Vertical, pane, Pane::Info);

        Self {
            editor,
            archive_tab_width: crate::config::clamp_archive_tab_width(config.archive_tab_width),
            config,
            sort_draft: None,
            show_sort_manager: false,
            compare_state: None,
            compare_picker_open: false,
            manifest_export_picker_open: false,
            compare_phase: 0.0,
            compare_request_id: 0,
            validator_popup_open: false,
            compat_highlight_enabled: true,
            tab_resize_drag: None,
            config_persist_enabled: true,
            drag_state: None,
            last_export_selected_only: false,
            search: String::new(),
            rename_buffer: String::new(),
            search_focused: false,
            rename_focused: false,
            search_predictions: Vec::new(),
            prediction_index: None,
            did_you_mean: None,
            predictions_dismissed: false,
            pending_shortcut: None,
            pending_search_focus: None,
            pending_rename_focus: None,
            show_about: false,
            show_welcome,
            welcome_persist: true,
            show_unsupported: None,
            show_update_status: None,
            update_state: UpdateState::Idle,
            update_check_manual: false,
            toast: None,
            pending_folder_import: None,
            pending_import: None,
            pending_duplicates: VecDeque::new(),
            deferred_imports: Vec::new(),
            tasks_in_flight: Vec::new(),
            orphaned_tasks: Vec::new(),
            next_task_id: 0,

            pending_drop_paths: Vec::new(),
            drop_flush_scheduled: false,
            pending_save: None,
            replace_request: None,
            replace_attempt: 0,
            new_txd_attempt: 0,
            new_txd_picker_open: false,
            new_txd_plan_in_flight: false,
            replace_plan_in_flight: false,
            pending_replace: None,
            pending_new_txd: None,
            texture_fullscreen: None,
            pending_bulk: None,
            pending_close: None,
            close_after_save: None,
            quitting: None,
            native_dialog_open: false,
            panes,
            context_menu: None,
            inspected_entry: None,
            selected_texture: 0,
            show_texture_uv: false,
            show_texture_grid,
            texture_grid_divisions,
            active_viewer_entry: None,
            viewer_load: None,
            viewer_load_phase: 0.0,
            scroll_y: 0.0,
            filter_pending: false,
            autoscroll: false,
            autoscroll_momentum: AutoScrollMomentum::default(),
            entry_table_max_scroll_y: 0.0,
            entry_table_viewport_height: 0.0,
            entry_table_viewport_known: false,
            entry_table_hovered: false,
            autoscroll_notice_shown: false,
            modifiers: Modifiers::default(),
            agr_playback: None,
            agr_serial: 0,
            animator: Animator::new(),
            prev_tick: None,
            last_pointer_position: None,
            window_maximized: false,
            title_drag: TitleDrag::default(),
            file_association: crate::file_association::state(),
            entry_feedback_target: None,
            archive_tab_feedback_target: None,
            inspector_tab_feedback_target: None,
            ripple: None,
            toast_pulses_remaining: 0,
            toast_pulse_target: 0.0,
            toast_start: None,
            toast_dismiss_after: Duration::from_millis(2500),
            toast_extended_duration: false,
            toast_reveal_text: None,
            toast_reveal_fading: false,
            shimmer_phase: 0.0,
            empty_state_phase: 0.0,
            empty_state_tip_index,
            selected_inspector_tab: InspectorTab::Export,
            viewer3d_handle,
            scene_cache: std::sync::Arc::new(quick_cache::sync::Cache::with(
                SCENE_CACHE_ITEM_CAPACITY,
                SCENE_CACHE_WEIGHT_CAPACITY,
                SceneCpuWeight,
                Default::default(),
                Default::default(),
            )),
            agr_cache: std::sync::Arc::new(quick_cache::sync::Cache::with(
                AGR_CACHE_ITEM_CAPACITY,
                AGR_CACHE_WEIGHT_CAPACITY,
                AgrWeight,
                Default::default(),
                Default::default(),
            )),
            ide_maps: HashMap::new(),
        }
    }

    pub fn theme(&self) -> Theme {
        resolve_theme(self.config.theme)
    }

    /// The design-token system for the current theme.
    pub fn design(&self) -> Design {
        let tokens = if matches!(self.config.theme, ThemeMode::DarkEverforest) {
            crate::ui::tokens::ThemeTokens::everforest()
        } else if matches!(self.config.theme, ThemeMode::DarkGithub) {
            crate::ui::tokens::ThemeTokens::github_dark()
        } else if matches!(self.config.theme, ThemeMode::DarkAyu) {
            crate::ui::tokens::ThemeTokens::ayu_dark()
        } else if self.theme().extended_palette().is_dark {
            crate::ui::tokens::ThemeTokens::dark()
        } else {
            crate::ui::tokens::ThemeTokens::light()
        };
        Design::from_tokens(tokens, self.theme().extended_palette().is_dark)
    }

    pub fn startup_task(config: &Config, startup_file: Option<PathBuf>) -> Task<Message> {
        let mut tasks = vec![iced::font::load(LUCIDE_FONT_BYTES).map(|_| Message::Noop)];
        if let Some(path) = startup_file {
            tasks.push(Task::done(Message::OpenFromCommandLine(path)));
        }
        if config.update_check_enabled {
            tasks.push(Task::perform(
                check_updates_future(
                    UPDATER_REPO.to_string(),
                    env!("CARGO_PKG_VERSION").to_string(),
                ),
                Message::UpdateResultReceived,
            ));
        }
        Task::batch(tasks)
    }

    pub fn save_config(&self) {
        if !self.config_persist_enabled {
            return;
        }
        if let Err(err) = self.config.save() {
            eprintln!("failed to save config: {err}");
        }
    }

    /// Re-apply the persisted target to an archive (idempotent; safe to call
    /// after tasks that rebuild the archive). Takes `&Config` so callers
    /// can hold a mutable borrow of the archive's field.
    fn adopt_target(config: &crate::config::Config, archive: &mut ArchiveInfo) {
        let Some(path) = archive.path.clone() else {
            return;
        };
        archive.target_game = config
            .archive_target(&path)
            .and_then(crate::compat::games::profile_by_id)
            .map(|game| game.id);
    }

    /// Give freshly imported entries their row verdicts. Imports keep the
    /// existing compatibility report (indices are stable), so only the
    /// imported entries are checked and merged in - the rest of the
    /// archive keeps its previous tinting.
    fn refresh_imported_verdicts(&mut self, archive_index: usize) {
        let target = self
            .editor
            .archives()
            .get(archive_index)
            .and_then(|archive| archive.target_game)
            .and_then(crate::compat::games::profile_by_id);
        let Some(target) = target else {
            return;
        };
        let Some(archive) = self.editor.archives_mut().get_mut(archive_index) else {
            return;
        };
        if archive.compat_report.is_none() {
            return;
        }
        let imported: Vec<(usize, String, PathBuf)> = archive
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.imported)
            .filter_map(|(index, entry)| {
                Some((
                    index,
                    entry.file_name.to_string(),
                    entry.source_path.clone()?,
                ))
            })
            .collect();
        let check_one = |(entry_index, file_name, path): (usize, String, PathBuf)| {
            let check = crate::compat::scan::check_import_file(&path, target);
            if check.textures == 0 {
                return None;
            }
            Some(crate::compat::scan::EntryVerdict {
                entry_index,
                file_name,
                textures: check.textures,
                worst: check.worst,
                counts: check.counts,
            })
        };
        let verdicts: Vec<crate::compat::scan::EntryVerdict> = if imported.len() >= 8 {
            imported.into_par_iter().filter_map(check_one).collect()
        } else {
            imported.into_iter().filter_map(check_one).collect()
        };
        if verdicts.is_empty() {
            return;
        }
        if let Some(report) = archive.compat_report.as_mut() {
            report.entry_verdicts.retain(|existing| {
                !verdicts
                    .iter()
                    .any(|new| new.entry_index == existing.entry_index)
            });
            report.entry_verdicts.extend(verdicts);
        }
    }

    fn open_archive_path(&mut self, path: PathBuf) -> Task<Message> {
        let path = crate::parser::canonical_img_path(&path);
        let result_path = path.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || match ArchiveInfo::open(path) {
                    Ok(archive) if archive.version == ImgVersion::Unknown => {
                        OpenArchiveOutcome::Unsupported
                    }
                    Ok(archive) => OpenArchiveOutcome::Opened(Box::new(archive)),
                    Err(error) => OpenArchiveOutcome::Failed(error.to_string()),
                })
                .await
                .unwrap_or_else(|error| {
                    OpenArchiveOutcome::Failed(format!("open task panicked: {error}"))
                })
            },
            move |outcome| Message::ArchiveOpenCompleted {
                path: result_path,
                outcome,
            },
        )
    }

    pub(crate) fn resolve_archive_target(&self, target: &ArchiveTarget) -> Option<usize> {
        let archives = self.editor.archives();
        let find = |target: &ArchiveTarget| {
            if archives
                .get(target.index)
                .is_some_and(|archive| target.matches(archive))
            {
                return Some(target.index);
            }
            archives.iter().position(|archive| target.matches(archive))
        };
        find(target)
    }

    /// Start an import. When the archive has a validator target, run the
    /// pre-flight format check first; only flagged files open the dialog.
    fn begin_import(
        &mut self,
        index: usize,
        paths: Vec<PathBuf>,
        folder: Option<(FolderImportPlan, DuplicatePolicy)>,
        on_duplicate: Option<DuplicatePolicy>,
    ) -> Task<Message> {
        let Some(archive) = self.editor.archives().get(index) else {
            return Task::none();
        };
        let target_info = ArchiveTarget::from_archive(index, archive);
        let version = archive.version;
        let Some(target) = archive
            .target_game
            .and_then(crate::compat::games::profile_by_id)
        else {
            return match folder {
                Some((plan, policy)) => {
                    let archive = archive.clone();
                    self.run_folder_import(index, archive, plan, policy)
                }
                None => Self::import_archive_task(target_info, version, paths, false, on_duplicate),
            };
        };
        let check_paths = paths.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    crate::compat::scan::check_import_files(&check_paths, target)
                })
                .await
                .map_err(|error| error.to_string())
            },
            move |result| Message::ImportPreflightCompleted {
                target: target_info,
                paths,
                folder: folder.map(Box::new),
                on_duplicate,
                checks: result.unwrap_or_default(),
            },
        )
    }

    fn import_archive_task(
        target: ArchiveTarget,
        version: ImgVersion,
        paths: Vec<PathBuf>,
        checked: bool,
        on_duplicate: Option<DuplicatePolicy>,
    ) -> Task<Message> {
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    crate::parser::prepare_import_batch(&paths, version)
                })
                .await
                .map_err(|error| format!("import task panicked: {error}"))
            },
            move |result| Message::ImportCompleted {
                target,
                checked,
                on_duplicate,
                result,
            },
        )
    }

    /// Saving, packing and folder imports rewrite or swap the archive from a
    /// copy taken when they started, so an edit made meanwhile would be
    /// lost. Refuses (with a toast) while the archive at `index` is busy.
    fn refuse_if_busy(&mut self, index: usize) -> bool {
        let busy = self.archive_rewriting(index);
        if busy {
            self.toast = Some(t::toast_operation_running());
        }
        busy
    }

    fn refuse_if_selected_busy(&mut self) -> bool {
        self.editor
            .selected_archive()
            .is_some_and(|index| self.refuse_if_busy(index))
    }

    /// Claim the archive at `index` for a background task, or `None` while
    /// another task holds it. The returned target goes into the task's
    /// result message, whose handling releases the claim.
    fn claim_archive_task(&mut self, index: usize, kind: TaskKind) -> Option<ArchiveTarget> {
        let archive = self.editor.archives().get(index)?;
        let mut target = ArchiveTarget::from_archive(index, archive);
        if self
            .tasks_in_flight
            .iter()
            .any(|task| task.target == target)
            || !archive.progress.try_start()
        {
            return None;
        }
        let id = self.next_task_id;
        self.next_task_id += 1;
        target.task = Some(id);
        self.tasks_in_flight.push(ArchiveTask {
            id,
            target: target.clone(),
            kind,
        });
        Some(target)
    }

    /// Whether any background task holds the archive at `index`.
    pub(crate) fn archive_task_running(&self, index: usize) -> bool {
        self.editor.archives().get(index).is_some_and(|archive| {
            archive.progress.in_use()
                || self
                    .tasks_in_flight
                    .iter()
                    .any(|task| task.target.matches(archive))
        })
    }

    /// Whether a task that saves or swaps back a copy of the archive at
    /// `index` is running, so edits to it must wait.
    fn archive_rewriting(&self, index: usize) -> bool {
        self.editor.archives().get(index).is_some_and(|archive| {
            self.tasks_in_flight
                .iter()
                .any(|task| task.kind == TaskKind::Rewrites && task.target.matches(archive))
        })
    }

    /// Apply imports that waited for their archive's task to end.
    fn resume_deferred_imports(&mut self) -> Task<Message> {
        let waiting = std::mem::take(&mut self.deferred_imports);
        let mut tasks = Vec::new();
        for deferred in waiting {
            let Some(index) = self.resolve_archive_target(&deferred.target) else {
                self.toast = Some(t::toast_target_archive_closed());
                continue;
            };
            if self.archive_rewriting(index) {
                self.deferred_imports.push(deferred);
                continue;
            }
            tasks.push(match deferred.on_duplicate {
                Some(policy) => {
                    self.apply_import(index, deferred.batch, deferred.checked, move |_| {
                        policy == DuplicatePolicy::Replace
                    })
                }
                None => self.apply_import_or_ask(
                    index,
                    deferred.target,
                    deferred.checked,
                    deferred.batch,
                ),
            });
        }
        Task::batch(tasks)
    }

    /// Apply a batch unless some files are named like entries already in
    /// the archive; then park it for the duplicate-names dialog. A batch
    /// for an archive that already has one waiting joins it, so the user
    /// decides once and sees every clash.
    fn apply_import_or_ask(
        &mut self,
        index: usize,
        target: ArchiveTarget,
        checked: bool,
        batch: crate::parser::PreparedImportBatch,
    ) -> Task<Message> {
        let archive = &self.editor.archives()[index];
        if let Some(pending) = self
            .pending_duplicates
            .iter_mut()
            .find(|pending| pending.target == target)
        {
            pending.checked &= checked;
            pending.batch.entries.extend(batch.entries);
            pending.batch.logs.extend(batch.logs);
            pending.batch.skipped += batch.skipped;
            let mut conflicts = Editor::duplicate_imports(archive, &pending.batch.entries);
            for conflict in &mut conflicts {
                if let Some(earlier) = pending.conflicts.iter().find(|c| c.key == conflict.key) {
                    conflict.replace = earlier.replace;
                }
            }
            pending.conflicts = conflicts;
            return Task::none();
        }
        let conflicts = Editor::duplicate_imports(archive, &batch.entries);
        if conflicts.is_empty() {
            return self.apply_import(index, batch, checked, |_| false);
        }
        self.pending_duplicates.push_back(PendingDuplicates {
            target,
            checked,
            batch,
            conflicts,
        });
        Task::none()
    }

    fn apply_import(
        &mut self,
        index: usize,
        batch: crate::parser::PreparedImportBatch,
        checked: bool,
        replace: impl Fn(&str) -> bool,
    ) -> Task<Message> {
        let prepared_skips = batch.skipped;
        let applied = {
            let archive = &mut self.editor.archives_mut()[index];
            let applied = Editor::apply_prepared_import(archive, batch, replace);
            if applied.imported() > 0 {
                archive.update_selected_list(&self.search, self.config.literal_file_types);
                Self::adopt_target(&self.config, archive);
            }
            applied
        };
        let count = applied.imported();
        let skipped = prepared_skips + applied.skipped;
        if count > 0 {
            self.refresh_imported_verdicts(index);
        }
        if skipped > 0 {
            self.toast_extended_duration = true;
        }
        let mut toast = match (count, skipped, checked) {
            (0, s, _) if s > 0 => t::toast_import_none_skipped(s),
            (c, s, true) if s > 0 => t::toast_imported_with_skipped(c, s),
            (c, s, false) if s > 0 => t::toast_imported_unchecked_with_skipped(c, s),
            (c, _, true) => t::toast_imported(c),
            (c, _, false) => t::toast_imported_unchecked(c),
        };
        if applied.replaced > 0 {
            toast = format!("{toast} {}", t::toast_import_replaced(applied.replaced));
        }
        self.toast = Some(toast);
        if applied.replaced > 0 {
            self.after_entries_replaced(index, applied.shifted)
        } else {
            Task::none()
        }
    }

    fn flush_dropped_files(&mut self) -> Task<Message> {
        self.drop_flush_scheduled = false;
        let paths = std::mem::take(&mut self.pending_drop_paths);
        if paths.is_empty() {
            return Task::none();
        }
        crate::dev_logger::breadcrumb(&format!("user: dropped {} path(s)", paths.len()));

        let mut archive_paths: Vec<PathBuf> = Vec::new();
        let mut import_paths: Vec<PathBuf> = Vec::new();

        for path in paths {
            if crate::parser::is_img_archive_path(&path) && !path.is_dir() {
                let canonical = crate::parser::canonical_img_path(&path);
                let duplicate = archive_paths.iter().any(|existing| {
                    existing == &canonical
                        || (cfg!(windows)
                            && existing
                                .as_os_str()
                                .eq_ignore_ascii_case(canonical.as_os_str()))
                });
                if !duplicate {
                    archive_paths.push(canonical);
                }
            } else {
                import_paths.push(path);
            }
        }

        let archive_count = archive_paths.len();
        let mut tasks = Vec::with_capacity(archive_count + usize::from(!import_paths.is_empty()));
        for archive_path in archive_paths {
            tasks.push(self.open_archive_path(archive_path));
        }

        if !import_paths.is_empty() {
            if let Some(index) = self.editor.selected_archive() {
                tasks.push(self.begin_import(index, import_paths, None, None));
            } else if archive_count > 0 {
                self.toast_extended_duration = true;
                self.toast = Some(t::toast_drop_mixed_no_archive(
                    archive_count,
                    import_paths.len(),
                ));
            } else {
                self.toast = Some(t::toast_drop_needs_archive());
            }
        }

        Task::batch(tasks)
    }

    pub fn visit_repository() {
        let _ = webbrowser::open(REPO_URL);
    }

    pub fn has_active_progress(&self) -> bool {
        self.editor.has_active_progress()
    }

    fn refresh_inspection(&mut self) -> Task<Message> {
        let selected_archive = self.editor.selected_archive();
        let selected_entry = self.editor.selected_entry();

        let (Some(archive_index), Some(entry_index)) = (selected_archive, selected_entry) else {
            self.inspected_entry = None;
            return Task::none();
        };

        // Inspections are served synchronously: the parse reads only an
        // 8 KiB header slice from the mmap, and the per-archive cache
        // keeps repeat selections instant. A previous async fallback here
        // was unreachable (the cached lookup always resolves for a valid
        // entry index) and has been removed.
        self.inspected_entry = {
            let archive = self.editor.archives_mut().get_mut(archive_index);
            archive
                .and_then(|archive| inspect_entry_cached(archive, entry_index))
                .map(|inspection| (entry_index, inspection))
        };
        Task::none()
    }

    /// An import may have overwritten rows in place, leaving the inspector
    /// on stale bytes, or removed duplicate rows, so the selected index may
    /// now name a different entry.
    fn after_entries_replaced(&mut self, archive_index: usize, shifted: bool) -> Task<Message> {
        if self.editor.selected_archive() != Some(archive_index) {
            return Task::none();
        }
        if shifted {
            self.editor.set_selected_entry(None);
        }
        self.refresh_inspection()
    }

    fn display_row_to_entry(&self, display_row: usize) -> Option<usize> {
        self.editor
            .selected_archive()
            .and_then(|_| {
                self.editor
                    .archives()
                    .get(self.editor.selected_archive().unwrap_or(0))
            })
            .and_then(|a| a.selected_indices.get(display_row).copied())
    }

    fn run_refresh_filter(&mut self) -> Task<Message> {
        self.editor.update_filtered_list(&self.search);
        self.refresh_search_predictions();
        Task::none()
    }

    /// True when the prediction dropdown should be rendered: the search
    /// input has focus, the query produced suggestions, and the user
    /// has not dismissed them with Escape.
    pub(crate) fn predictions_open(&self) -> bool {
        self.search_focused
            && !self.predictions_dismissed
            && (!self.search_predictions.is_empty() || self.did_you_mean.is_some())
    }

    /// Recompute the prediction dropdown from the current query. Cheap
    /// enough to run on every debounced filter refresh (one scored pass
    /// over the selected archive's entry names).
    fn refresh_search_predictions(&mut self) {
        self.prediction_index = None;
        self.did_you_mean = None;
        self.search_predictions.clear();
        let query = self.search.trim().to_lowercase();
        if query.is_empty() || !self.config.show_search_bar {
            return;
        }
        let Some(archive_index) = self.editor.selected_archive() else {
            return;
        };
        let Some(archive) = self.editor.archives().get(archive_index) else {
            return;
        };

        let mut scored: Vec<(i64, usize)> = archive
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                crate::search::fuzzy_score(&entry.file_name_lower, &query)
                    .map(|score| (score, index))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| {
                archive.entries[a.1]
                    .file_name
                    .cmp(&archive.entries[b.1].file_name)
            })
        });
        scored.truncate(MAX_SEARCH_PREDICTIONS);
        self.search_predictions = scored
            .iter()
            .map(|&(_, index)| (index, archive.entries[index].file_name.to_string()))
            .collect();

        if self.search_predictions.is_empty() {
            let mut best: Option<(f64, usize)> = None;
            for (index, entry) in archive.entries.iter().enumerate() {
                let similarity = fuzzt::algorithms::jaro_winkler(&entry.file_name_lower, &query);
                if best.is_none_or(|(current, _)| similarity > current) {
                    best = Some((similarity, index));
                }
            }
            if let Some((similarity, index)) = best
                && similarity >= crate::search::DID_YOU_MEAN_MIN_SIMILARITY
            {
                self.did_you_mean = Some((index, archive.entries[index].file_name.to_string()));
            }
        }
    }

    /// Commit a prediction. The default context mode treats the prediction as
    /// a navigation request: restore the complete sorted list, select the
    /// chosen entry, and reveal its row. The opt-out mode preserves the
    /// original behavior by keeping the full filename as an active filter.
    fn commit_search_prediction(&mut self, entry_index: usize) -> Task<Message> {
        self.close_predictions();
        let Some(archive_index) = self.editor.selected_archive() else {
            return Task::none();
        };
        let name = self.editor.archives()[archive_index]
            .entries
            .get(entry_index)
            .map(|entry| entry.file_name.to_string());
        let Some(name) = name else {
            return Task::none();
        };

        let display_row = if self.config.search_selection_context {
            // A prediction is a navigation target, not a new persistent
            // filter. Clearing the query makes the surrounding archive rows
            // visible immediately and prevents the pending debounce tick
            // from re-applying the old fuzzy query.
            self.search.clear();
            self.filter_pending = false;
            self.editor.update_filtered_list("");
            self.editor.archives()[archive_index]
                .display_row_of(entry_index)
                .unwrap_or(0)
        } else {
            self.search = name;
            self.filter_pending = false;
            self.editor.update_filtered_list(&self.search);
            self.editor.archives()[archive_index]
                .display_row_of(entry_index)
                .unwrap_or(0)
        };

        let click_task = self.update(Message::EntryClicked(display_row));
        let target_y = if self.config.search_selection_context {
            let requested_y = display_row as f32 * crate::ui::view::ROW_HEIGHT;
            if self.entry_table_viewport_known && self.entry_table_viewport_height > 0.0 {
                let content_height = self.editor.archives()[archive_index].selected_indices.len()
                    as f32
                    * crate::ui::view::ROW_HEIGHT;
                let max_y = (content_height - self.entry_table_viewport_height).max(0.0);
                // Reveal the picked row mid-viewport so the surrounding
                // archive context stays visible on both sides. Clamping to
                // [0, max_y] keeps rows near the list edges flush with the
                // top/bottom instead of showing empty space.
                let centered = requested_y
                    - (self.entry_table_viewport_height - crate::ui::view::ROW_HEIGHT) / 2.0;
                centered.clamp(0.0, max_y)
            } else {
                requested_y
            }
        } else {
            0.0
        };
        // `Scrollable` clamps this absolute operation against the real
        // viewport. `scroll_y` is the app's virtual offset, so update it here
        // as well; operation-driven scrolls do not emit `on_scroll`.
        self.scroll_y = target_y;
        Task::batch(vec![
            click_task,
            // Refocusing the text input resets the caret to the end of the
            // current query (empty in context mode, the committed name in
            // isolated mode), rather than leaving it at the old offset.
            iced::widget::operation::focus(iced::widget::Id::new(SEARCH_INPUT_ID)),
            iced::advanced::widget::operate(scroll_to(
                iced::widget::Id::new("entry_table"),
                AbsoluteOffset {
                    x: None,
                    y: Some(target_y),
                },
            )),
        ])
    }
    fn close_predictions(&mut self) {
        self.search_predictions.clear();
        self.did_you_mean = None;
        self.prediction_index = None;
        self.predictions_dismissed = true;
    }

    /// Like `iced::widget::operation::is_focused`, but always completes:
    /// the stock operation finishes with `Outcome::None` when the target
    /// widget is absent from the tree (the search box on the welcome
    /// screen, the rename box outside rename mode), which silently drops
    /// the mapped message and deadlocks the shortcut focus handshake.
    /// A missing widget here simply counts as "not focused".
    fn is_focused_or_absent(id: iced::widget::Id) -> Task<bool> {
        use iced::Rectangle;
        use iced::advanced::widget::operation::{Focusable, Operation, Outcome};

        struct Probe {
            target: iced::widget::Id,
            result: Option<bool>,
        }

        impl Operation<bool> for Probe {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<bool>)) {
                operate(self);
            }

            fn focusable(
                &mut self,
                id: Option<&iced::widget::Id>,
                _bounds: Rectangle,
                state: &mut dyn Focusable,
            ) {
                if id.is_some_and(|id| *id == self.target) {
                    self.result = Some(state.is_focused());
                }
            }

            fn finish(&self) -> Outcome<bool> {
                Outcome::Some(self.result.unwrap_or(false))
            }
        }

        iced::advanced::widget::operate(Probe {
            target: id,
            result: None,
        })
    }

    fn input_focus_task() -> Task<Message> {
        Task::batch(vec![
            Self::is_focused_or_absent(iced::widget::Id::new(SEARCH_INPUT_ID))
                .map(Message::SearchFocusChanged),
            Self::is_focused_or_absent(iced::widget::Id::new(RENAME_INPUT_ID))
                .map(Message::RenameFocusChanged),
        ])
    }

    fn begin_shortcut_focus_check(&mut self, shortcut: Shortcut) -> Task<Message> {
        self.pending_shortcut = Some(shortcut);
        self.pending_search_focus = None;
        self.pending_rename_focus = None;
        Self::input_focus_task()
    }

    /// True while a modal dialog covers the workspace. Keyboard shortcuts
    /// must not fire behind a dialog (a stray `1`/`2`/`3` or Ctrl+D while
    /// reading the About box would otherwise act on the hidden UI).
    pub(crate) fn modal_open(&self) -> bool {
        self.show_about
            || self.show_welcome
            || self.show_unsupported.is_some()
            || self.pending_folder_import.is_some()
            || self.pending_import.is_some()
            || !self.pending_duplicates.is_empty()
            || self.pending_save.is_some()
            || self.pending_replace.is_some()
            || self.pending_new_txd.is_some()
            || self.pending_bulk.is_some()
            || self.pending_close.is_some()
            || self.show_update_status.is_some()
            || self.show_sort_manager
            || self.compare_state.is_some()
            || self.validator_popup_open
            || self.texture_fullscreen.is_some()
    }

    pub(crate) fn animation_demo_active(&self) -> bool {
        self.viewer3d_handle
            .animation_session(|session| session.demo)
            .unwrap_or(false)
    }

    /// The redraw-frame subscription only runs while the transport can
    /// advance; the message→redraw loop keeps it alive during playback.
    fn animation_frames_active(&self) -> bool {
        self.viewer3d_handle
            .animation_session(|session| {
                session.is_playing()
                    || matches!(
                        session.state(),
                        PlaybackState::Suspended { was_playing: true }
                    )
            })
            .unwrap_or(false)
    }

    /// Playback keyboard shortcuts act while the 3D viewer is the active
    /// inspector tab with an animation loaded, and never behind a modal or
    /// text field. The active panel — not the pointer position — is the
    /// focus contract, so Space/arrow/Home/End work wherever the cursor is.
    pub(crate) fn animation_keyboard_active(&self) -> bool {
        !self.modal_open()
            && !self.search_focused
            && !self.rename_focused
            && self.selected_inspector_tab == InspectorTab::Model3D
            && self.viewer3d_handle.has_animation_session()
    }

    /// One redraw frame while a session exists. Advancing the transport
    /// here (never in `draw`/`prepare`) keeps the clock deterministic.
    fn on_animation_frame(&mut self, now: Instant) -> Task<Message> {
        if !self.viewer3d_handle.has_animation_session() {
            return Task::none();
        }
        if self.modal_open() || self.selected_inspector_tab != InspectorTab::Model3D {
            self.viewer3d_handle
                .with_animation_session_mut(|session| session.suspend(now));
            return Task::none();
        }
        self.viewer3d_handle.with_animation_session_mut(|session| {
            if matches!(session.state(), PlaybackState::Suspended { .. }) {
                session.resume(now);
            }
        });
        if let Some(advance) = self.viewer3d_handle.advance_animation(now) {
            if advance.paused_by_gap {
                self.toast = Some(t::toast_playback_stalled());
            }
            if let Some(marker) = advance.markers.last().cloned() {
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.note_marker(&marker, now));
            }
        }
        Task::none()
    }

    fn start_animation_demo(&mut self) -> Task<Message> {
        let (model, library) = crate::inspector::animation::fixtures::demo();
        let now = Instant::now();
        self.viewer3d_handle.install_animation_session(
            Arc::new(model),
            Arc::new(library),
            true,
            now,
        );
        self.viewer_load = None;
        self.selected_inspector_tab = InspectorTab::Model3D;
        self.toast = Some(t::toast_demo_loaded());
        dev_logger::breadcrumb("user: start synthetic animation demo");
        Task::none()
    }

    /// Open the validator popup for the selected archive, probing its
    /// content for a target suggestion the first time. Shared by the
    /// toolbar button and by converter actions that need the user to
    /// pick (or fix) the archive's game target.
    fn open_validator_popup(&mut self) -> Task<Message> {
        let Some(archive_index) = self.editor.selected_archive() else {
            self.toast = Some(t::toast_open_archive_to_validate());
            return Task::none();
        };
        if self.archive_task_running(archive_index) {
            self.toast = Some(t::toast_task_running());
            return Task::none();
        }
        self.validator_popup_open = true;
        // Probe the content once so the picker can suggest a game. Only the
        // (bounded) name scan runs here; the sampled entries move into the
        // blocking probe so the whole archive is never cloned.
        if self.editor.archives()[archive_index].target_hint.is_none() {
            let scan = crate::compat::hint::scan_probe_sample(
                &self.editor.archives()[archive_index],
                crate::compat::hint::PROBE_SAMPLE_LIMIT,
            );
            let version = self.editor.archives()[archive_index].version;
            let archive_path = self.editor.archives()[archive_index].path.clone();
            let source_mmap = self.editor.archives()[archive_index].source_mmap.clone();
            return Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        crate::compat::hint::probe_from_scan(
                            scan,
                            version,
                            archive_path.as_deref(),
                            source_mmap.as_deref(),
                            crate::compat::hint::PROBE_SAMPLE_LIMIT,
                        )
                    })
                    .await
                    .unwrap_or(None)
                },
                move |hint| Message::TargetProbed {
                    archive_index,
                    hint,
                },
            );
        }
        Task::none()
    }

    fn resolve_shortcut_focus_check(&mut self) -> Task<Message> {
        let (Some(search_focused), Some(rename_focused)) =
            (self.pending_search_focus, self.pending_rename_focus)
        else {
            return Task::none();
        };
        let Some(shortcut) = self.pending_shortcut.take() else {
            return Task::none();
        };

        self.pending_search_focus = None;
        self.pending_rename_focus = None;
        self.search_focused = search_focused;
        self.rename_focused = rename_focused;

        if search_focused || rename_focused || self.modal_open() {
            Task::none()
        } else {
            self.handle_shortcut(shortcut)
        }
    }

    pub(crate) fn selected_entry_key(&self) -> Option<(usize, usize)> {
        Some((
            self.editor.selected_archive()?,
            self.editor.selected_entry()?,
        ))
    }

    fn interaction_duration(&self, preset: DurationPreset) -> Duration {
        let motion = self.design().tokens.motion.get(preset);
        Duration::from_millis(u64::from(motion.duration_ms))
    }

    fn prepare_interaction_animation(&mut self) {
        // The animation subscription is intentionally stopped while idle. Do
        // not let the first tick of a new effect inherit the elapsed wall time
        // from the previous subscription. Continuous idle effects (toast
        // reveal, progress shimmer, empty-state breathing) keep the
        // subscription alive, so the tick chain must not be reset while any
        // of them could be driving frames — otherwise their phase clocks
        // never advance.
        let subscription_alive = self.animator.running_count() > 0
            || self.toast.is_some()
            || self.toast_reveal_text.is_some()
            || self.viewer_load.is_some()
            || self
                .agr_playback
                .as_ref()
                .is_some_and(|playback| playback.pending)
            || self
                .compare_state
                .as_ref()
                .is_some_and(|state| state.report.is_none())
            || self.has_active_progress()
            || self.autoscroll_momentum.is_active()
            || (self.editor.archives().is_empty() && self.config.motion_enabled);
        if !subscription_alive {
            self.prev_tick = None;
        }
    }

    fn end_autoscroll(&mut self) {
        self.autoscroll = false;
        self.autoscroll_momentum.clear();
    }

    fn update_autoscroll_momentum(&mut self, position: Point) {
        if !self.autoscroll {
            return;
        }

        if self
            .autoscroll_momentum
            .update_pointer(position, self.config.autoscroll_momentum_enabled)
        {
            self.prepare_interaction_animation();
        }
    }

    fn advance_autoscroll_momentum(&mut self, dt: Duration) -> Task<Message> {
        if !self.autoscroll || !self.config.autoscroll_momentum_enabled {
            self.autoscroll_momentum.clear_tail();
            return Task::none();
        }
        if !self.entry_table_viewport_known {
            return Task::none();
        }

        let max_y = self.entry_table_max_scroll_y;
        if !max_y.is_finite()
            || max_y <= 0.0
            || !self.scroll_y.is_finite()
            || self.scroll_y < 0.0
            || self.scroll_y > max_y
        {
            self.autoscroll_momentum.clear_tail();
            return Task::none();
        }

        let Some(delta) = self.autoscroll_momentum.advance(dt) else {
            return Task::none();
        };

        let target_y = (self.scroll_y + delta).clamp(0.0, max_y);
        if (target_y - self.scroll_y).abs() <= f32::EPSILON {
            self.autoscroll_momentum.clear_tail();
            return Task::none();
        }

        self.scroll_y = target_y;
        iced::advanced::widget::operate(scroll_to(
            iced::widget::Id::new("entry_table"),
            AbsoluteOffset {
                x: None,
                y: Some(target_y),
            },
        ))
    }

    fn start_entry_feedback(&mut self, target: (usize, usize)) {
        if self.config.motion_enabled && self.config.selection_pulse_enabled {
            self.prepare_interaction_animation();
            self.entry_feedback_target = Some(target);
            self.animator.animate(
                ANIM_ENTRY_FEEDBACK,
                0.0,
                1.0,
                self.interaction_duration(DurationPreset::Normal),
                crate::ui::easing::Easing::CubicOut,
            );
        } else {
            self.entry_feedback_target = None;
            self.animator.cancel(ANIM_ENTRY_FEEDBACK);
        }
    }

    fn start_archive_tab_feedback(&mut self, target: usize) {
        if self.config.motion_enabled && self.config.selection_pulse_enabled {
            self.prepare_interaction_animation();
            self.archive_tab_feedback_target = Some(target);
            self.animator.animate(
                ANIM_ARCHIVE_TAB_FEEDBACK,
                0.0,
                1.0,
                self.interaction_duration(DurationPreset::Normal),
                crate::ui::easing::Easing::CubicOut,
            );
        } else {
            self.archive_tab_feedback_target = None;
            self.animator.cancel(ANIM_ARCHIVE_TAB_FEEDBACK);
        }
    }

    fn start_inspector_tab_feedback(&mut self, target: InspectorTab) {
        if self.config.motion_enabled && self.config.selection_pulse_enabled {
            self.prepare_interaction_animation();
            self.inspector_tab_feedback_target = Some(target);
            self.animator.animate(
                ANIM_INSPECTOR_TAB_FEEDBACK,
                0.0,
                1.0,
                self.interaction_duration(DurationPreset::Normal),
                crate::ui::easing::Easing::CubicOut,
            );
        } else {
            self.inspector_tab_feedback_target = None;
            self.animator.cancel(ANIM_INSPECTOR_TAB_FEEDBACK);
        }
    }

    fn start_click_ripple(&mut self, target: RippleTarget) {
        if self.config.motion_enabled && self.config.click_ripple_enabled {
            self.prepare_interaction_animation();
            self.ripple = Some(RippleState {
                target,
                origin: self.last_pointer_position,
            });
            self.animator.animate(
                ANIM_CLICK_RIPPLE,
                0.0,
                1.0,
                self.interaction_duration(DurationPreset::Slow),
                crate::ui::easing::Easing::CubicOut,
            );
        } else {
            self.ripple = None;
            self.animator.cancel(ANIM_CLICK_RIPPLE);
        }
    }

    fn stop_interaction_animations(&mut self) {
        self.animator.cancel(ANIM_ENTRY_FEEDBACK);
        self.animator.cancel(ANIM_ARCHIVE_TAB_FEEDBACK);
        self.animator.cancel(ANIM_INSPECTOR_TAB_FEEDBACK);
        self.animator.cancel(ANIM_CLICK_RIPPLE);
        self.entry_feedback_target = None;
        self.archive_tab_feedback_target = None;
        self.inspector_tab_feedback_target = None;
        self.ripple = None;
    }

    fn pulse_value(&self, id: crate::ui::animator::AnimationId) -> f32 {
        if !self.animator.is_running(id) {
            return 0.0;
        }
        (self.animator.get(id) * std::f32::consts::PI)
            .sin()
            .max(0.0)
    }

    pub(crate) fn entry_selection_pulse(&self, target: (usize, usize)) -> f32 {
        if !self.config.motion_enabled
            || !self.config.selection_pulse_enabled
            || self.entry_feedback_target != Some(target)
        {
            return 0.0;
        }
        self.pulse_value(ANIM_ENTRY_FEEDBACK)
    }

    pub(crate) fn entry_icon_nudge(&self, target: (usize, usize)) -> f32 {
        if !self.config.motion_enabled
            || !self.config.icon_micro_motion_enabled
            || self.entry_feedback_target != Some(target)
            || !self.animator.is_running(ANIM_ENTRY_FEEDBACK)
        {
            return 0.0;
        }
        let progress = self.animator.get(ANIM_ENTRY_FEEDBACK);
        (progress * std::f32::consts::PI * 3.0).sin() * 2.0
    }

    pub(crate) fn entry_text_nudge(&self, target: (usize, usize)) -> f32 {
        if !self.config.motion_enabled
            || !self.config.selection_pulse_enabled
            || self.entry_feedback_target != Some(target)
            || !self.animator.is_running(ANIM_ENTRY_FEEDBACK)
        {
            return 0.0;
        }
        let progress = self.animator.get(ANIM_ENTRY_FEEDBACK);
        (progress * std::f32::consts::PI * 4.0).sin() * 1.25
    }

    pub(crate) fn archive_tab_selection_pulse(&self, target: usize) -> f32 {
        if !self.config.motion_enabled
            || !self.config.selection_pulse_enabled
            || self.archive_tab_feedback_target != Some(target)
        {
            return 0.0;
        }
        self.pulse_value(ANIM_ARCHIVE_TAB_FEEDBACK)
    }

    pub(crate) fn inspector_tab_selection_pulse(&self, target: InspectorTab) -> f32 {
        if !self.config.motion_enabled
            || !self.config.selection_pulse_enabled
            || self.inspector_tab_feedback_target != Some(target)
        {
            return 0.0;
        }
        self.pulse_value(ANIM_INSPECTOR_TAB_FEEDBACK)
    }

    pub(crate) fn ripple_visual(
        &self,
        target: RippleTarget,
    ) -> Option<crate::ui::interaction::RippleVisual> {
        if !self.config.motion_enabled
            || !self.config.click_ripple_enabled
            || !self.animator.is_running(ANIM_CLICK_RIPPLE)
            || self.ripple.is_none_or(|ripple| ripple.target != target)
        {
            return None;
        }
        let ripple = self.ripple?;
        Some(crate::ui::interaction::RippleVisual {
            origin: ripple.origin,
            progress: self.animator.get(ANIM_CLICK_RIPPLE),
        })
    }

    pub(crate) fn viewer_scene_matches_selection(&self) -> bool {
        self.active_viewer_entry == self.selected_entry_key()
            && self.viewer3d_handle.with(|inner| inner.scene.is_some())
    }

    /// While an AGR re-plays on a picked model and that animation entry is
    /// the selected row, the played model stands in for the selection as the
    /// Texture tab's target: the dock's model picker then swaps both the
    /// viewport and the texture previews. Returns the model's entry index.
    pub(crate) fn agr_texture_follow(
        &self,
        archive_index: usize,
        entry_index: usize,
    ) -> Option<usize> {
        let archive = self.editor.archives().get(archive_index)?;
        let playback = self.agr_playback.as_ref()?;
        (playback.archive_index == archive_index
            && playback.archive_name == archive.file_name
            && playback.archive_generation == archive.generation()
            && playback.agr_entry == Some(entry_index))
        .then_some(playback.model_entry)
    }

    pub(crate) fn viewer_load_matches_selection(&self) -> bool {
        self.viewer_load
            .as_ref()
            .is_some_and(|load| Some(load.target) == self.selected_entry_key())
    }

    pub(crate) fn viewer_loading_entry_name(&self) -> Option<&str> {
        self.viewer_load
            .as_ref()
            .filter(|load| Some(load.target) == self.selected_entry_key())
            .map(|load| load.entry_name.as_str())
    }

    /// The floating toast snackbar's text and reveal progress (0 = hidden,
    /// 1 = fully shown). Returns `Some` while the toast is up and during
    /// its fade-out, so the view layer gets a continuous lifecycle.
    pub(crate) fn toast_overlay(&self) -> Option<(String, f32)> {
        let text = self.toast_reveal_text.clone()?;
        let reveal = if !self.config.motion_enabled {
            1.0
        } else if self.toast_reveal_fading {
            self.animator.get_or(ANIM_TOAST_REVEAL, 0.0).clamp(0.0, 1.0)
        } else {
            self.animator.get_or(ANIM_TOAST_REVEAL, 1.0).clamp(0.0, 1.0)
        };
        (reveal > 0.0).then_some((text, reveal))
    }

    fn begin_viewer_load(&mut self, target: (usize, usize), entry_name: String) {
        if self
            .viewer_load
            .as_ref()
            .is_some_and(|load| load.target == target)
        {
            return;
        }
        // The animation clock is intentionally idle when no other effect is
        // running. Reset it here so a first loader frame never skips ahead.
        if self.animator.running_count() == 0 && self.toast.is_none() {
            self.prev_tick = None;
        }
        self.viewer_load = Some(ViewerLoadState { target, entry_name });
        self.viewer_load_phase = 0.0;
    }

    fn clear_viewer_load(&mut self) {
        self.viewer_load = None;
        self.viewer_load_phase = 0.0;
    }

    fn clear_stale_viewer_load(&mut self) {
        if self.viewer_load.is_some() && !self.viewer_load_matches_selection() {
            self.clear_viewer_load();
        }
    }

    fn reset_texture_preview_state(&mut self) {
        self.selected_texture = 0;
        self.show_texture_uv = false;
    }

    /// Keep only the selected archive entry pinned in the texture cache.
    /// This lets a large NFT catalog remain available to the active viewer
    /// while allowing old previews to yield to normal cache pressure.
    fn set_active_texture_preview_target(&self, target: Option<(usize, usize)>) {
        for (archive_index, archive) in self.editor.archives().iter().enumerate() {
            let entry_index = target
                .filter(|(target_archive, _)| *target_archive == archive_index)
                .map(|(_, entry_index)| entry_index);
            archive.set_active_texture_preview_entry(entry_index);
        }
    }

    /// Keep the active inspector tab in sync with the selected previewable
    /// entry. This is intentionally limited to the tab the user is already
    /// viewing, so ordinary archive browsing does not unexpectedly steal
    /// focus from the export/info panel.
    fn refresh_active_preview(&mut self) -> Task<Message> {
        self.set_active_texture_preview_target(None);
        match self.selected_inspector_tab {
            InspectorTab::Model3D => {
                let is_model = self
                    .editor
                    .selected_archive()
                    .and_then(|archive_index| self.editor.archives().get(archive_index))
                    .and_then(|archive| {
                        self.editor
                            .selected_entry()
                            .and_then(|entry_index| archive.entries.get(entry_index))
                    })
                    .is_some_and(|entry| {
                        is_renderable_model_name(&entry.file_name)
                            || is_animation_group_name(&entry.file_name)
                    });
                if is_model {
                    self.load_selected_model(InspectorTab::Model3D)
                } else {
                    self.clear_viewer_load();
                    Task::none()
                }
            }
            InspectorTab::Texture => self.load_selected_texture(),
            InspectorTab::Export => Task::none(),
        }
    }

    fn load_selected_texture(&mut self) -> Task<Message> {
        let Some(archive_index) = self.editor.selected_archive() else {
            return Task::none();
        };
        let Some(entry_index) = self.editor.selected_entry() else {
            return Task::none();
        };
        let Some(entry) = self
            .editor
            .archives()
            .get(archive_index)
            .and_then(|archive| archive.entries.get(entry_index))
        else {
            return Task::none();
        };

        let lower = entry.file_name.to_ascii_lowercase();
        let previewable = lower.ends_with(".nif")
            || lower.ends_with(".dff")
            || lower.ends_with(".txd")
            || lower.ends_with(".nft");
        // A playing AGR's model stays pinned here: the Texture tab follows
        // the picked model and must keep its previews resident.
        let follow = self.agr_texture_follow(archive_index, entry_index);
        self.set_active_texture_preview_target(
            follow
                .map(|model_entry| (archive_index, model_entry))
                .or_else(|| previewable.then_some((archive_index, entry_index))),
        );
        self.selected_inspector_tab = InspectorTab::Texture;
        self.reset_texture_preview_state();
        if lower.ends_with(".nif") || lower.ends_with(".dff") {
            // Model textures are resolved through the scene decoder so the
            // texture tab and UV overlay share the same source of truth.
            if self.viewer_scene_matches_selection() {
                return Task::none();
            }
            return self.load_selected_model(InspectorTab::Texture);
        }
        if !lower.ends_with(".txd") && !lower.ends_with(".nft") {
            return Task::none();
        }
        let cached = self
            .editor
            .archives()
            .get(archive_index)
            .is_some_and(|archive| archive.texture_cache.contains_key(&entry_index));
        if cached {
            Task::none()
        } else {
            self.decode_texture_entry(entry_index)
        }
    }

    fn load_selected_model(&mut self, target_tab: InspectorTab) -> Task<Message> {
        let Some(archive_index) = self.editor.selected_archive() else {
            self.toast = Some(t::toast_select_model());
            return Task::none();
        };
        let Some(entry_index) = self.editor.selected_entry() else {
            self.toast = Some(t::toast_select_model());
            return Task::none();
        };
        let Some(entry) = self
            .editor
            .archives()
            .get(archive_index)
            .and_then(|archive| archive.entries.get(entry_index))
        else {
            self.toast = Some(t::toast_entry_unavailable());
            return Task::none();
        };
        if is_animation_group_name(&entry.file_name) {
            return self.load_selected_agr(archive_index, entry_index, target_tab);
        }
        if !is_renderable_model_name(&entry.file_name) {
            self.set_active_texture_preview_target(None);
            self.toast = Some(t::toast_viewer_unsupported(entry.file_name.as_str()));
            return Task::none();
        }

        self.set_active_texture_preview_target(Some((archive_index, entry_index)));
        self.selected_inspector_tab = target_tab;
        let target = (archive_index, entry_index);
        let entry_name = entry.file_name.to_string();
        if self.viewer_scene_matches_selection() {
            self.clear_viewer_load();
            return Task::none();
        }
        // A user can press the explicit load control while the automatic
        // selection load is in flight. Keep one decode task and one stable
        // transition instead of restarting the spinner or doing duplicate I/O.
        if self
            .viewer_load
            .as_ref()
            .is_some_and(|load| load.target == target)
        {
            return Task::none();
        }
        // Cache hit: the scene for this (archive, generation, entry) is
        // already decoded — restore it instantly instead of re-reading,
        // re-parsing, and re-resolving textures.
        if let Some(scene) = self.cached_scene_for(archive_index, entry_index) {
            self.clear_viewer_load();
            self.store_scene_texture_previews(&scene, archive_index, entry_index);
            self.viewer3d_handle.set_scene(scene);
            self.active_viewer_entry = Some((archive_index, entry_index));
            dev_logger::breadcrumb(&format!(
                "3D cache hit: entries {} (hits {}, misses {}, resident {:.1} MiB)",
                self.scene_cache.len(),
                self.scene_cache.hits(),
                self.scene_cache.misses(),
                self.scene_cache.weight() as f64 / (1024.0 * 1024.0),
            ));
            if let Some(archive) = self.editor.selected_archive_mut() {
                archive.add_log(t::log_viewer_ready_cached());
            }
            return Task::none();
        }
        self.active_viewer_entry = None;
        self.viewer3d_handle.clear();
        self.agr_playback = None;
        self.begin_viewer_load(target, entry_name);
        Task::done(Message::Viewer3dRequestLoad {
            archive_index,
            entry_index,
        })
    }

    /// Resolve the model paired with an animation group and start the
    /// combined load. The AGR has no model reference, so the pairing is a
    /// name heuristic: exact stem first (`PLAYER.agr` -> `PLAYER.nif`),
    /// then the stem suffix after the last underscore (`C_Player.agr` ->
    /// `Player.nif`).
    /// Load a GTA IFP animation and play it on a skinned DFF entry.
    /// After a successful load, the archive is scanned for all `.ifp`
    /// entries so the dock can offer an IFP picker for subsequent swaps.
    fn load_ifp_animation(&mut self, ifp_entry_index: usize) -> Task<Message> {
        let Some(archive_index) = self.editor.selected_archive() else {
            return Task::none();
        };
        let Some(archive) = self.editor.archives().get(archive_index) else {
            return Task::none();
        };
        let Some(ifp_entry) = archive.entries.get(ifp_entry_index) else {
            return Task::none();
        };
        if !crate::ui::app::is_ifp_animation_name(&ifp_entry.file_name) {
            self.toast = Some(t::toast_select_ifp());
            return Task::none();
        }

        // Scan the archive for all .ifp entries so the dock can offer a
        // picker for subsequent swaps.
        let available_ifps: Vec<(usize, String)> = archive
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| crate::ui::app::is_ifp_animation_name(&entry.file_name))
            .map(|(index, entry)| (index, entry.file_name.to_string()))
            .collect();

        // Pairing: the DFF from the retained playback (so an IFP swap keeps
        // the same model), or the previously viewed DFF, or the first .dff.
        let dff_entry_index = self
            .agr_playback
            .as_ref()
            .filter(|p| p.archive_index == archive_index && p.model_entry < archive.entries.len())
            .map(|p| p.model_entry)
            .or_else(|| {
                self.active_viewer_entry
                    .filter(|(idx, _)| *idx == archive_index)
                    .map(|(_, entry)| entry)
            })
            .or_else(|| {
                archive
                    .entries
                    .iter()
                    .position(|entry| entry.file_name_lower.ends_with(".dff"))
            });
        let Some(dff_entry_index) = dff_entry_index else {
            self.toast = Some(t::toast_no_dff_to_animate());
            return Task::none();
        };
        let Some(dff_entry) = archive.entries.get(dff_entry_index) else {
            return Task::none();
        };

        let archive_path = archive.path.clone();
        let source_mmap = archive.source_mmap.clone();
        let ifp_entry = ifp_entry.clone();
        let dff_entry = dff_entry.clone();
        let model_name = dff_entry.file_name.to_string();
        let ifp_name = ifp_entry.file_name.to_string();
        // The IFP load goes through the same completion path as AGR loads,
        // so the serial and playback state must be set up here.
        self.agr_serial += 1;
        let serial = self.agr_serial;
        self.agr_playback = Some(AgrPlayback {
            archive_index,
            archive_name: archive.file_name.clone(),
            archive_generation: archive.generation(),
            agr_entry: Some(ifp_entry_index),
            agr_path: None,
            hxd_record: None,
            hxd_source: String::new(),
            model_entry: dff_entry_index,
            models: Vec::new(),
            last_clip_name: None,
            pending: true,
            pending_label: format!("{ifp_name} on {model_name}"),
            available_ifps,
        });
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || -> Result<AgrLoadOutcome, String> {
                    let ifp_bytes = crate::parser::read_entry_bytes_with_source(
                        &ifp_entry,
                        archive_path.as_deref(),
                        source_mmap.as_deref(),
                    )
                    .map_err(|error| format!("IFP read: {error}"))?;
                    let dff_bytes = crate::parser::read_entry_bytes_with_source(
                        &dff_entry,
                        archive_path.as_deref(),
                        source_mmap.as_deref(),
                    )
                    .map_err(|error| format!("DFF read: {error}"))?;

                    let ifp_file = crate::parser::ifp::parse_ifp(&ifp_bytes)
                        .map_err(|error| format!("IFP parse: {error}"))?;
                    let rig = crate::parser::dff::parse_dff_rig(&dff_bytes)
                        .map_err(|error| format!("DFF rig: {error}"))?;
                    let model = crate::inspector::animation::gta::model_from_dff(
                        &rig,
                        &model_name,
                        &model_name,
                    )
                    .map_err(|error| format!("model: {error}"))?;
                    let library =
                        crate::inspector::animation::gta::library_from_ifp(&ifp_file, &ifp_name);
                    let summary = t::anim_summary_ifp(
                        ifp_name.as_str(),
                        model_name.as_str(),
                        library.clips.len(),
                    );
                    Ok(AgrLoadOutcome {
                        model: Arc::new(model),
                        library: Arc::new(library),
                        summary,
                        models: Vec::new(),
                        ide_map: None,
                    })
                })
                .await
                .unwrap_or_else(|error| Err(format!("task panicked: {error}")))
            },
            move |result| Message::ViewerAgrLoadCompleted { serial, result },
        )
    }

    fn load_selected_agr(
        &mut self,
        archive_index: usize,
        entry_index: usize,
        target_tab: InspectorTab,
    ) -> Task<Message> {
        self.set_active_texture_preview_target(None);
        self.selected_inspector_tab = target_tab;
        let Some(archive) = self.editor.archives().get(archive_index) else {
            return Task::none();
        };
        let Some(entry) = archive.entries.get(entry_index) else {
            return Task::none();
        };
        let agr_name = entry.file_name.clone();
        // The Anim/ HXD catalog names the model and its sequence list. That
        // gives an exact model pairing (and real clip names) before falling
        // back to the historical stem heuristic.
        let stem = agr_name
            .rsplit_once('.')
            .map(|(stem, _)| stem)
            .unwrap_or(&agr_name);
        let hxd = crate::inspector::animation::hxd::anim_dir_for_archive(archive.path.as_deref())
            .and_then(|anim| crate::inspector::animation::hxd::find_for_agr(&anim, stem));
        let model_entry = hxd
            .as_ref()
            .and_then(|record| {
                record
                    .model_for_source(stem)
                    .and_then(|model| {
                        crate::inspector::animation::hxd::find_model_entry(&archive.entries, model)
                    })
                    .or_else(|| {
                        crate::inspector::animation::hxd::find_model_entry(
                            &archive.entries,
                            &record.model,
                        )
                    })
            })
            .or_else(|| find_agr_model_entry(&archive.entries, &agr_name));
        let Some(model_entry) = model_entry else {
            self.toast = Some(t::toast_no_model_for_agr(agr_name.as_str()));
            return Task::none();
        };
        let model_name = archive.entries[model_entry].file_name.clone();
        let loading_toast = if hxd.is_none() {
            t::toast_loading_animation(agr_name.as_str(), model_name.as_str())
        } else {
            t::toast_loading_animation_hxd(agr_name.as_str(), model_name.as_str())
        };
        self.toast = Some(loading_toast);
        self.agr_serial += 1;
        Task::done(Message::ViewerAgrLoadRequest {
            archive_index,
            agr_entry: Some(entry_index),
            agr_path: None,
            model_entry,
            hxd_record: hxd,
            hxd_source: stem.to_string(),
            serial: self.agr_serial,
        })
    }

    /// Load a loose `Anim/*.agr` against the active archive's best model.
    ///
    /// Loose character groups (`C_Player.agr`, `Grap.agr`, `NPC_Cher.agr`)
    /// pair with archive NIFs through the same stem heuristic; HXD naming
    /// applies when a matching catalog record is found next to the file.
    fn load_loose_agr(&mut self, path: std::path::PathBuf) -> Task<Message> {
        let Some(archive_index) = self.editor.selected_archive() else {
            self.toast = Some(t::toast_open_img_for_model());
            return Task::none();
        };
        let Some(archive) = self.editor.archives().get(archive_index) else {
            return Task::none();
        };
        let agr_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let stem = agr_name
            .rsplit_once('.')
            .map(|(stem, _)| stem)
            .unwrap_or(&agr_name);
        let hxd = path
            .parent()
            .and_then(|anim| crate::inspector::animation::hxd::find_for_agr(anim, stem));
        let model_entry = hxd
            .as_ref()
            .and_then(|record| {
                record.model_for_source(stem).and_then(|model| {
                    crate::inspector::animation::hxd::find_model_entry(&archive.entries, model)
                })
            })
            .or_else(|| find_agr_model_entry(&archive.entries, &agr_name));
        let Some(model_entry) = model_entry else {
            self.toast = Some(t::toast_no_model_for_agr_open(agr_name.as_str()));
            return Task::none();
        };
        let model_name = archive.entries[model_entry].file_name.clone();
        let loading_toast = if hxd.is_none() {
            t::toast_loading_animation(agr_name.as_str(), model_name.as_str())
        } else {
            t::toast_loading_animation_hxd(agr_name.as_str(), model_name.as_str())
        };
        self.toast = Some(loading_toast);
        self.agr_serial += 1;
        Task::done(Message::ViewerAgrLoadRequest {
            archive_index,
            agr_entry: None,
            agr_path: Some(path),
            model_entry,
            hxd_record: hxd,
            hxd_source: stem.to_string(),
            serial: self.agr_serial,
        })
    }

    /// Drop the scene cache entries belonging to one archive. The scene
    /// cache lives on `App` (not on `ArchiveInfo`), so closing an archive
    /// would otherwise leave its decoded scenes resident until budget
    /// pressure evicts them.
    fn drop_scene_cache_for_archive(&self, archive_name: &str) {
        self.scene_cache.retain(|key, _| key.0 != archive_name);
    }

    /// Same as [`Self::drop_scene_cache_for_archive`] for cached AGR
    /// playback pairs.
    fn drop_agr_cache_for_archive(&self, archive_name: &str) {
        self.agr_cache.retain(|key, _| key.0 != archive_name);
    }

    /// `Cache::retain` skips in-flight placeholders, so closing the archive
    /// that owns a load would otherwise let the late decode publish into
    /// the closed archive's key. Removing the key drops the placeholder;
    /// the worker's `guard.insert` then fails and discards the stale scene.
    fn drop_in_flight_placeholder(
        &self,
        archive_name: &str,
        generation: u64,
        in_flight: Option<(usize, usize)>,
        closed_index: usize,
    ) {
        if let Some(target) = in_flight.filter(|target| target.0 == closed_index) {
            self.scene_cache
                .remove(&(archive_name.to_string(), generation, target.1));
        }
    }

    /// Look up a decoded scene for the selected entry, keyed by the
    /// archive's stable file name + generation so stale entries miss.
    fn cached_scene_for(
        &mut self,
        archive_index: usize,
        entry_index: usize,
    ) -> Option<Arc<crate::inspector::scene3d::Scene>> {
        let key = {
            let archive = self.editor.archives().get(archive_index)?;
            (archive.file_name.clone(), archive.generation(), entry_index)
        };
        self.scene_cache.get(&key)
    }

    /// Derive texture previews from a decoded scene and store them in the
    /// archive's texture cache for the texture tab. Shared by the async
    /// load completion and the synchronous cache-hit restore.
    fn store_scene_texture_previews(
        &mut self,
        scene: &crate::inspector::scene3d::Scene,
        archive_index: usize,
        entry_index: usize,
    ) {
        let texture_previews = crate::ui::texture_preview::decoded_textures_from_scene(scene);
        if !texture_previews.is_empty()
            && let Some(archive) = self.editor.archives_mut().get_mut(archive_index)
        {
            archive
                .texture_cache
                .insert(entry_index, Arc::new(texture_previews));
        }
    }

    /// Window title (taskbar, Alt+Tab, and the custom title bar): the
    /// selected archive, labelled like its tab.
    pub(crate) fn window_maximized(&self) -> bool {
        self.window_maximized
    }

    /// Whether the window controls are lifted above an open modal.
    pub(crate) fn modal_controls_visible(&self) -> bool {
        self.modal_open() && self.quitting.is_none()
    }

    pub fn window_title(&self) -> String {
        let archives = self.editor.archives();
        match self
            .editor
            .selected_archive()
            .and_then(|index| archives.get(index))
        {
            Some(archive) => {
                let label = crate::ui::view::archive_tab_label(archive, archives);
                let dirty = if archive.dirty { "● " } else { "" };
                format!("{dirty}{label} — IMG Editor Plus")
            }
            None => "IMG Editor Plus".to_string(),
        }
    }

    fn update_window_chrome(&mut self, message: ChromeMessage) -> Task<Message> {
        use iced::window;
        match message {
            ChromeMessage::TitleHovered(position) => {
                if self.title_drag.hover(position) {
                    window::latest().and_then(window::drag::<Message>)
                } else {
                    Task::none()
                }
            }
            ChromeMessage::TitlePressed => {
                self.title_drag.press();
                Task::none()
            }
            ChromeMessage::TitleReleased => {
                self.title_drag.release();
                Task::none()
            }
            ChromeMessage::TitleDoubleClicked | ChromeMessage::ToggleMaximize => {
                self.title_drag.release();
                window::latest().and_then(window::toggle_maximize::<Message>)
            }
            ChromeMessage::TitleRightClicked => {
                window::latest().and_then(window::show_system_menu::<Message>)
            }
            ChromeMessage::Minimize => {
                window::latest().and_then(|id| window::minimize::<Message>(id, true))
            }
            // Same path as the native close request, so the unsaved-changes
            // guard still runs.
            ChromeMessage::Close => {
                window::latest().and_then(|id| Task::done(Message::WindowCloseRequested(id)))
            }
            ChromeMessage::ResizeStart(direction) => {
                window::latest().and_then(move |id| window::drag_resize::<Message>(id, direction))
            }
            ChromeMessage::Resized => window::latest()
                .and_then(window::is_maximized)
                .map(|maximized| Message::WindowChrome(ChromeMessage::MaximizedChanged(maximized))),
            ChromeMessage::MaximizedChanged(maximized) => {
                self.window_maximized = maximized;
                Task::none()
            }
        }
    }

    /// Set (`Some`) or clear (`None`) the selected archive's game folder,
    /// then drop everything resolved through the old one: cached scenes,
    /// AGR pairings and companion textures. A model from this archive that
    /// is on screen reloads straight away.
    fn apply_game_folder(&mut self, root: Option<PathBuf>) -> Task<Message> {
        let Some(index) = self.editor.selected_archive() else {
            self.toast = Some(t::toast_no_archive_selected());
            return Task::none();
        };
        let Some((path, name)) = self
            .editor
            .archives()
            .get(index)
            .and_then(|archive| Some((archive.path.clone()?, archive.file_name.clone())))
        else {
            self.toast = Some(t::toast_game_folder_needs_save());
            return Task::none();
        };
        match &root {
            Some(root) => self.config.set_archive_game_root(&path, root),
            None => self.config.clear_archive_game_root(&path),
        }
        self.save_config();
        self.drop_scene_cache_for_archive(&name);
        self.drop_agr_cache_for_archive(&name);
        if let Some(archive) = self.editor.archives_mut().get_mut(index) {
            archive.texture_cache.clear();
        }
        self.toast = Some(match self.config.game_root_for(&path) {
            Some(resolved) if root.is_some() => {
                t::toast_game_folder_set(name.as_str(), resolved.display().to_string())
            }
            Some(resolved) => {
                t::toast_game_folder_automatic(name.as_str(), resolved.display().to_string())
            }
            None => t::toast_game_folder_none(name.as_str()),
        });

        let showing_this_archive = self
            .active_viewer_entry
            .is_some_and(|(archive_index, _)| archive_index == index);
        if showing_this_archive {
            self.active_viewer_entry = None;
            self.clear_viewer_load();
            self.viewer3d_handle.clear();
            self.agr_playback = None;
            if matches!(
                self.selected_inspector_tab,
                InspectorTab::Model3D | InspectorTab::Texture
            ) {
                return self.load_selected_model(self.selected_inspector_tab);
            }
        }
        Task::none()
    }

    /// Close an archive tab, guarded: a dirty archive opens the
    /// unsaved-changes dialog instead of dropping the edits silently.
    fn request_archive_close(&mut self, index: usize) -> Task<Message> {
        let Some(archive) = self.editor.archives().get(index) else {
            return Task::none();
        };
        if archive.dirty {
            self.pending_close = Some(PendingClose::Archive(index));
            return Task::none();
        }
        self.close_archive_at(index)
    }

    /// Actually close the archive and clean up everything keyed to it.
    fn close_archive_at(&mut self, index: usize) -> Task<Message> {
        self.compare_state = None;
        self.compare_phase = 0.0;
        let closing = self
            .editor
            .archives()
            .get(index)
            .map(|archive| (archive.file_name.clone(), archive.generation()));
        let in_flight = self.viewer_load.as_ref().map(|load| load.target);
        if let Some(archive) = self.editor.archives().get(index) {
            let (orphans, running): (Vec<_>, Vec<_>) = std::mem::take(&mut self.tasks_in_flight)
                .into_iter()
                .partition(|task| task.target.matches(archive));
            self.orphaned_tasks
                .extend(orphans.into_iter().map(|task| task.id));
            self.tasks_in_flight = running;
            if self
                .pending_save
                .as_ref()
                .is_some_and(|pending| pending.target.matches(archive))
            {
                self.pending_save = None;
            }
            if self
                .close_after_save
                .as_ref()
                .is_some_and(|target| target.matches(archive))
            {
                self.close_after_save = None;
            }
        }
        self.editor.close_archive(index);
        if self
            .pending_import
            .as_ref()
            .is_some_and(|pending| self.resolve_archive_target(&pending.target).is_none())
        {
            self.pending_import = None;
        }
        let editor = &self.editor;
        let open = |target: &ArchiveTarget| {
            editor
                .archives()
                .iter()
                .any(|archive| target.matches(archive))
        };
        self.pending_duplicates
            .retain(|pending| open(&pending.target));
        self.deferred_imports
            .retain(|deferred| open(&deferred.target));
        self.active_viewer_entry = None;
        self.clear_viewer_load();
        self.viewer3d_handle.clear();
        self.agr_playback = None;
        if let Some((name, generation)) = closing {
            self.drop_scene_cache_for_archive(&name);
            self.drop_agr_cache_for_archive(&name);
            self.drop_in_flight_placeholder(&name, generation, in_flight, index);
            crate::reclaim_allocator_memory();
        }
        let task = self.refresh_inspection();
        Task::batch(vec![task, Task::none()])
    }

    fn can_open_native_dialog(&self) -> bool {
        self.quitting.is_none() && !self.native_dialog_open
    }

    fn launch_native_dialog<T: Send + 'static>(
        &mut self,
        dialog_task: Task<T>,
        map: impl Fn(T) -> Message + Send + 'static,
    ) -> Task<Message> {
        if !self.can_open_native_dialog() {
            return Task::none();
        }
        self.native_dialog_open = true;
        dialog_task.map(move |value| Message::NativeDialogFinished(Box::new(map(value))))
    }

    /// Release UI-owned memory maps targeting `target_path` before an in-place
    /// save/pack so the worker's clone is the sole `Arc<Mmap>` and unmaps the
    /// OS handle before `std::fs::rename`.
    fn release_mmaps_for_path(&mut self, target_path: &std::path::Path) {
        for archive in self.editor.archives_mut() {
            if archive
                .path
                .as_deref()
                .is_some_and(|path| same_archive_file(path, target_path))
            {
                archive.source_mmap = None;
            }
        }
    }

    /// Best-effort re-mapping for open tabs whose `source_mmap` was released
    /// prior to a save/pack (e.g. after cancellation, failure, or cross-tab
    /// overwrite). Readers automatically fall back to `File::open` if a path
    /// cannot be remapped.
    fn restore_missing_mmaps(&mut self) {
        for archive in self.editor.archives_mut() {
            if archive.source_mmap.is_some() {
                continue;
            }
            let Some(path) = archive.path.as_deref() else {
                continue;
            };
            if let Ok(file) = std::fs::File::open(path)
                && let Ok(mmap) = crate::parser::map_archive_file(&file)
            {
                archive.source_mmap = Some(mmap);
            }
        }
    }

    /// Route a save through the pre-save check: silent when the stored
    /// report is clean (or no target is set), a review dialog when the
    /// target or consistency has issues, and a validation scan first
    /// when no report exists yet.
    fn begin_save(
        &mut self,
        index: usize,
        archive: ArchiveInfo,
        path: PathBuf,
        version: crate::parser::ImgVersion,
        remove_existing: bool,
    ) -> Task<Message> {
        if archive.target_game.is_none() {
            return self.run_save(index, archive, path, version, remove_existing);
        }

        let Some(report) = archive.compat_report.as_ref() else {
            // Claim synchronously on the UI thread so Iced activates the
            // progress/animation tickers immediately and refuses concurrent
            // operations on this archive.
            let Some(target) = self.claim_archive_task(index, TaskKind::Rewrites) else {
                self.toast = Some(t::toast_operation_running());
                return Task::none();
            };
            let progress_guard = archive.progress.clone();
            // No report yet: validate first, then resume the save.
            self.pending_save = Some(PendingSave {
                target: ArchiveTarget::from_archive(index, &archive),
                path,
                version,
                remove_existing,
                issue: None,
                fix: false,
            });
            let generation = archive.generation();
            return Task::perform(
                async move {
                    let _guard = FinishProgressOnDrop(progress_guard);
                    tokio::task::spawn_blocking(move || {
                        crate::compat::scan::validate_open_archive(
                            &archive,
                            &crate::compat::scan::ScanOptions {
                                decode_pixels: false,
                                target: archive.target_game,
                            },
                        )
                    })
                    .await
                    .unwrap_or_else(|err| Err(anyhow::anyhow!("task panicked: {err}")))
                },
                move |result| Message::CompatibilityValidated {
                    target,
                    generation,
                    result: result.map_err(|err| format!("{err}")),
                },
            );
        };

        let issue = crate::compat::save::evaluate_save(report, &archive);
        if issue.needs_review() {
            let fix = issue.has_fixable();
            self.pending_save = Some(PendingSave {
                target: ArchiveTarget::from_archive(index, &archive),
                path,
                version,
                remove_existing,
                issue: Some(issue),
                fix,
            });
            Task::none()
        } else {
            self.run_save(index, archive, path, version, remove_existing)
        }
    }

    fn run_save(
        &mut self,
        index: usize,
        archive: ArchiveInfo,
        path: PathBuf,
        version: ImgVersion,
        remove_existing: bool,
    ) -> Task<Message> {
        let Some(target) = self.claim_archive_task(index, TaskKind::Rewrites) else {
            self.toast = Some(t::toast_operation_running());
            return Task::none();
        };
        self.release_mmaps_for_path(&path);
        let progress_guard = archive.progress.clone();
        let task = SaveTask::new(archive, path, version).remove_existing(remove_existing);
        Task::perform(
            async move {
                let _guard = FinishProgressOnDrop(progress_guard);
                tokio::task::spawn_blocking(move || task.run_blocking())
                    .await
                    .map_err(|e| format!("save task panicked: {e}"))?
                    .map_err(|e| e.to_string())
            },
            move |result| Message::SaveCompleted { target, result },
        )
    }

    fn scan_import_folder_task(
        target: ArchiveTarget,
        archive: ArchiveInfo,
        folder: PathBuf,
    ) -> Task<Message> {
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || scan_import_folder(&folder, &archive))
                    .await
                    .map_err(|error| format!("folder scan task panicked: {error}"))?
                    .map_err(|error| error.to_string())
            },
            move |result| Message::FolderScanCompleted { target, result },
        )
    }

    fn run_folder_import(
        &mut self,
        index: usize,
        archive: ArchiveInfo,
        plan: FolderImportPlan,
        duplicate_policy: DuplicatePolicy,
    ) -> Task<Message> {
        let Some(target) = self.claim_archive_task(index, TaskKind::Rewrites) else {
            self.toast = Some(t::toast_operation_running());
            return Task::none();
        };
        let progress_guard = archive.progress.clone();
        let task = FolderImportTask::new(archive, plan, duplicate_policy);
        Task::perform(
            async move {
                let _guard = FinishProgressOnDrop(progress_guard);
                tokio::task::spawn_blocking(move || task.run_blocking())
                    .await
                    .map_err(|error| format!("folder import task panicked: {error}"))?
                    .map_err(|error| error.to_string())
            },
            move |result| Message::FolderImportCompleted { target, result },
        )
    }

    fn run_pack(
        &mut self,
        index: usize,
        archive: ArchiveInfo,
        path: PathBuf,
        version: ImgVersion,
    ) -> Task<Message> {
        let Some(target) = self.claim_archive_task(index, TaskKind::Rewrites) else {
            self.toast = Some(t::toast_operation_running());
            return Task::none();
        };
        self.release_mmaps_for_path(&path);
        let progress_guard = archive.progress.clone();
        let task = PackTask::new(archive, path, version);
        Task::perform(
            async move {
                let _guard = FinishProgressOnDrop(progress_guard);
                tokio::task::spawn_blocking(move || task.run_blocking())
                    .await
                    .map_err(|e| format!("pack task panicked: {e}"))?
                    .map_err(|e| e.to_string())
            },
            move |result| Message::PackCompleted { target, result },
        )
    }

    fn handle_shortcut(&mut self, shortcut: Shortcut) -> Task<Message> {
        match shortcut {
            Shortcut::New => Task::done(Message::NewArchive),
            Shortcut::Open => Task::done(Message::OpenArchive),
            Shortcut::Save => Task::done(Message::SaveArchive),
            Shortcut::SaveAs => Task::done(Message::SaveArchiveAs),
            Shortcut::Close => Task::done(Message::CloseSelectedArchive),
            Shortcut::Import => Task::done(Message::ImportFiles),
            Shortcut::ImportReplace => Task::done(Message::ImportReplaceFiles),
            Shortcut::ExportAll => Task::done(Message::ExportAll),
            Shortcut::ExportSelected => Task::done(Message::ExportSelected),
            Shortcut::ExportEntryList => Task::done(Message::ExportEntryList),
            Shortcut::CompareWithList => Task::done(Message::CompareWithList),
            Shortcut::SelectAll => Task::done(Message::SelectAll),
            Shortcut::InvertSelection => Task::done(Message::InvertSelection),
            Shortcut::ClearSelection => Task::done(Message::ClearSelection),
            Shortcut::Delete => Task::done(Message::DeleteSelected),
            Shortcut::FocusSearch => {
                if !self.config.show_search_bar {
                    self.config.show_search_bar = true;
                    self.save_config();
                }
                self.search_focused = true;
                iced::widget::operation::focus(iced::widget::Id::new(SEARCH_INPUT_ID))
            }
            Shortcut::CheckUpdates => Task::done(Message::CheckUpdatesManual),
            Shortcut::SwitchTab(tab) => Task::done(Message::Viewer3dSelectTab(tab)),
        }
    }
}

impl App {
    pub fn update(&mut self, message: Message) -> Task<Message> {
        let finished = message.finished_task().and_then(|target| target.task);
        if let Some(id) = finished {
            if let Some(at) = self.orphaned_tasks.iter().position(|&task| task == id) {
                // The archive was closed while this task ran: the work on
                // disk (if any) is done, and no open tab may take the result.
                self.orphaned_tasks.remove(at);
                self.restore_missing_mmaps();
                self.toast = Some(t::toast_archive_closed());
                return Task::none();
            }
            self.tasks_in_flight.retain(|task| task.id != id);
        }
        let task = self.update_message(message);
        if finished.is_some() && !self.deferred_imports.is_empty() {
            let resumed = self.resume_deferred_imports();
            return Task::batch([task, resumed]);
        }
        task
    }

    fn update_message(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Noop => Task::none(),
            Message::NativeDialogFinished(inner) => {
                self.native_dialog_open = false;
                self.update(*inner)
            }

            Message::ShortcutPressed(shortcut) => self.begin_shortcut_focus_check(shortcut),

            Message::NewArchive => {
                self.set_active_texture_preview_target(None);
                self.editor.new_archive();
                self.active_viewer_entry = None;
                self.clear_viewer_load();
                self.viewer3d_handle.clear();
                self.agr_playback = None;
                Task::none()
            }

            Message::OpenArchive => {
                self.toast = None;
                self.launch_native_dialog(dialogs::open_file(), Message::OpenArchiveResult)
            }

            Message::OpenArchiveResult(Some(path)) => self.open_archive_path(path),
            Message::OpenArchiveResult(None) => Task::none(),
            Message::ArchiveOpenCompleted { path, outcome } => {
                match outcome {
                    OpenArchiveOutcome::Opened(archive) => {
                        if self.editor.add_opened_archive(*archive) {
                            if let Some(opened) = self.editor.archives_mut().last_mut() {
                                Self::adopt_target(&self.config, opened);
                            }
                            self.config.recent_files.touch(&path);
                            self.save_config();
                        } else {
                            self.toast = Some(t::toast_already_open(path.display().to_string()));
                        }
                    }
                    OpenArchiveOutcome::Unsupported => {
                        self.show_unsupported = Some(path);
                    }
                    OpenArchiveOutcome::Failed(error) => {
                        self.toast = Some(t::toast_open_failed(error.to_string()));
                    }
                }
                Task::none()
            }

            Message::OpenRecent(path) => {
                // The menu only emits paths that still exist on disk
                // (RecentFiles::iter_existing), but the file may have
                // been deleted between menu render and click. Guard
                // anyway so we don't surprise the user with an
                // "unsupported format" toast.
                if !path.exists() {
                    self.config.recent_files.remove(&path);
                    self.save_config();
                    self.toast = Some(t::toast_file_gone(path.display().to_string()));
                    return Task::none();
                }
                self.open_archive_path(path)
            }

            Message::SaveArchive => {
                self.toast = None;
                let Some((index, archive)) = self.editor.clone_selected_archive() else {
                    self.toast = Some(t::toast_no_archive_selected());
                    return Task::none();
                };
                if self.archive_task_running(index) {
                    self.toast = Some(t::toast_operation_running());
                    return Task::none();
                }
                let Some(path) = archive.path.clone() else {
                    return Task::done(Message::SaveArchiveAs);
                };
                if !path.exists() {
                    return Task::done(Message::SaveArchiveAs);
                }
                let version = archive.version;
                self.begin_save(index, archive, path, version, false)
            }

            Message::SaveArchiveAs => {
                let Some((index, archive)) = self.editor.clone_selected_archive() else {
                    self.toast = Some(t::toast_no_archive_selected());
                    return Task::none();
                };
                if self.archive_task_running(index) {
                    self.toast = Some(t::toast_operation_running());
                    return Task::none();
                }
                let default_path = archive
                    .path
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(format!("{}.img", archive.file_name)));
                let version = archive.version;
                self.launch_native_dialog(
                    dialogs::save_archive(default_path, version),
                    Message::SaveArchiveAsResult,
                )
            }

            Message::SaveArchiveAsResult(Some(choice)) => {
                let Some((index, archive)) = self.editor.clone_selected_archive() else {
                    self.toast = Some(t::toast_no_archive_selected());
                    return Task::none();
                };
                if self.archive_task_running(index) {
                    self.toast = Some(t::toast_operation_running());
                    return Task::none();
                }
                // Overwriting a file another tab shows would leave that tab
                // reading the new file at its old entry offsets.
                if let Some(other) =
                    self.editor
                        .archives()
                        .iter()
                        .enumerate()
                        .find_map(|(other, open)| {
                            (other != index
                                && open
                                    .path
                                    .as_deref()
                                    .is_some_and(|path| same_archive_file(path, &choice.path)))
                            .then(|| open.file_name.clone())
                        })
                {
                    self.toast = Some(t::toast_save_as_open_elsewhere(other));
                    return Task::none();
                }
                // "Save as" writes a copy and keeps the source archive,
                // matching the original editor's `SaveArchiveAs`.
                self.begin_save(index, archive, choice.path, choice.version, false)
            }
            Message::SaveArchiveAsResult(None) => Task::none(),

            Message::SaveCheckConfirmed => {
                let Some(pending) = self.pending_save.take() else {
                    return Task::none();
                };
                let Some(index) = self.resolve_archive_target(&pending.target) else {
                    self.close_after_save = None;
                    self.toast = Some(t::toast_archive_closed());
                    return Task::none();
                };
                let archive = self.editor.archives()[index].clone();
                if pending.fix
                    && pending
                        .issue
                        .as_ref()
                        .is_some_and(|issue| issue.has_fixable())
                {
                    // Plan and patch on a background task so a big
                    // archive never freezes the dialog.
                    let Some(target) = self.claim_archive_task(index, TaskKind::Rewrites) else {
                        self.close_after_save = None;
                        self.toast = Some(t::toast_operation_running());
                        return Task::none();
                    };
                    let progress_guard = archive.progress.clone();
                    let generation = archive.generation();
                    let path = pending.path;
                    let version = pending.version;
                    let remove_existing = pending.remove_existing;
                    self.toast = None;
                    return Task::perform(
                        async move {
                            let _guard = FinishProgressOnDrop(progress_guard);
                            tokio::task::spawn_blocking(move || {
                                crate::compat::normalize::collect_fixes(&archive)
                            })
                            .await
                            .unwrap_or_default()
                        },
                        move |patches| Message::SaveFixesReady {
                            target,
                            generation,
                            patches: SavePatches(patches),
                            path,
                            version,
                            remove_existing,
                        },
                    );
                }
                self.run_save(
                    index,
                    archive,
                    pending.path,
                    pending.version,
                    pending.remove_existing,
                )
            }
            Message::SaveCheckFixToggled(fix) => {
                if let Some(pending) = self.pending_save.as_mut() {
                    pending.fix = fix;
                }
                Task::none()
            }
            Message::SaveFixesReady {
                target,
                generation,
                patches,
                path,
                version,
                remove_existing,
            } => {
                let patched = patches.len();
                let Some(index) = self.resolve_archive_target(&target) else {
                    self.close_after_save = None;
                    self.toast = Some(t::toast_archive_closed());
                    return Task::none();
                };
                let archive = &mut self.editor.archives_mut()[index];
                if archive.generation() != generation {
                    self.close_after_save = None;
                    self.toast = Some(t::toast_archive_changed_discarded());
                    return Task::none();
                }
                for (entry_index, bytes) in patches.0 {
                    if let Some(entry) = archive.entries.get_mut(entry_index) {
                        entry.override_bytes = Some(bytes);
                    }
                }
                if patched > 0 {
                    archive.dirty = true;
                    archive.invalidate_entry_caches_keeping_report();
                    self.toast = Some(t::toast_headers_repaired(patched));
                }
                let archive = archive.clone();
                self.run_save(index, archive, path, version, remove_existing)
            }
            Message::TextureReplaceRequested => {
                // Ignore a second request while one is already in flight.
                if self.replace_request.is_some() || self.replace_plan_in_flight {
                    self.toast = Some(t::toast_replace_busy());
                    return Task::none();
                }
                let Some(archive_index) = self.editor.selected_archive() else {
                    self.toast = Some(t::toast_no_archive_selected());
                    return Task::none();
                };
                if self.refuse_if_busy(archive_index) {
                    return Task::none();
                }
                let Some(entry_index) = self.editor.selected_entry() else {
                    self.toast = Some(t::toast_select_texture());
                    return Task::none();
                };
                let Some(archive) = self.editor.archives().get(archive_index) else {
                    return Task::none();
                };
                if !archive.entries[entry_index]
                    .file_name_lower
                    .ends_with(".txd")
                {
                    self.toast = Some(t::toast_replace_needs_txd());
                    return Task::none();
                }
                let Some(target_id) = archive.target_game else {
                    self.toast = Some(t::toast_no_target());
                    return self.open_validator_popup();
                };
                if let Err(error) = crate::compat::convert::writable_target(target_id) {
                    self.toast = Some(t::toast_target_error(error.to_string()));
                    return self.open_validator_popup();
                }
                if !self.can_open_native_dialog() {
                    return Task::none();
                }
                self.replace_request = Some((archive_index, entry_index));
                self.replace_attempt = self.replace_attempt.wrapping_add(1);
                let attempt = self.replace_attempt;
                self.launch_native_dialog(dialogs::pick_image_file(), move |path| {
                    Message::ReplaceImagePicked { attempt, path }
                })
            }
            Message::ReplaceImagePicked { attempt, path } => {
                if attempt != self.replace_attempt {
                    return Task::none();
                }
                let Some(path) = path else {
                    // A cancelled picker must not leave the flow armed.
                    self.replace_request = None;
                    return Task::none();
                };
                let Some((archive_index, entry_index)) = self.replace_request.take() else {
                    return Task::none();
                };
                let Some(archive) = self.editor.archives().get(archive_index) else {
                    return Task::none();
                };
                let Some(target_id) = archive.target_game else {
                    return Task::none();
                };
                let Ok(target) = crate::compat::convert::writable_target(target_id) else {
                    return Task::none();
                };
                let source_mmap = archive.source_mmap.clone();
                let job = ReplaceJob {
                    archive_index,
                    entry_index,
                    texture_index: self.selected_texture,
                    source_path: path,
                    entry: archive.entries[entry_index].clone(),
                    archive_path: archive.path.clone(),
                    target,
                    archive_name: archive.file_name.clone(),
                };
                self.replace_plan_in_flight = true;
                self.toast = Some(t::toast_preparing_replacement());
                job.plan_task(
                    source_mmap,
                    None,
                    crate::compat::encode::EncodeOptions::default(),
                    move |result| Message::ReplacePlanned { attempt, result },
                )
            }
            Message::ReplacePlanned { attempt, result } => {
                if attempt != self.replace_attempt {
                    return Task::none();
                }
                self.replace_plan_in_flight = false;
                let ready = match *result {
                    Ok(ready) => ready,
                    Err(error) => {
                        self.toast = Some(error);
                        return Task::none();
                    }
                };
                let before_handle = ready
                    .before
                    .as_ref()
                    .map(|(width, height, rgba)| {
                        iced::widget::image::Handle::from_rgba(
                            *width,
                            *height,
                            rgba.as_ref().clone(),
                        )
                    })
                    .unwrap_or_else(|| {
                        iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 0])
                    });
                let after_handle = iced::widget::image::Handle::from_rgba(
                    ready.plan.0.width,
                    ready.plan.0.height,
                    ready.plan.0.preview_rgba.clone(),
                );
                let before_dims = ready
                    .before
                    .as_ref()
                    .map(|(width, height, _)| (*width, *height))
                    .unwrap_or((ready.plan.0.width, ready.plan.0.height));
                self.pending_replace = Some(ReplaceState {
                    archive_index: ready.archive_index,
                    entry_index: ready.entry_index,
                    texture_index: ready.texture_index,
                    source_path: ready.source_path,
                    source_name: ready.source_name,
                    texture_name: ready.texture_name,
                    entry: ready.entry,
                    archive_path: ready.archive_path,
                    target: ready.target,
                    archive_name: ready.archive_name,
                    chooser: ready.plan.0.format,
                    high_quality: false,
                    plan: ready.plan,
                    before_handle,
                    before_dims,
                    after_handle,
                    planning: false,
                });
                self.toast = None;
                Task::none()
            }
            Message::ReplaceFormatChanged(format) => {
                let Some(state) = self.pending_replace.as_mut() else {
                    return Task::none();
                };
                state.chooser = format;
                state.planning = true;
                // A fresh attempt invalidates any completion still in
                // flight from an earlier toggle.
                self.replace_attempt = self.replace_attempt.wrapping_add(1);
                let attempt = self.replace_attempt;
                let high_quality = state.high_quality;
                let job = ReplaceJob::from_state(state);
                let source_mmap = self
                    .editor
                    .archives()
                    .get(job.archive_index)
                    .and_then(|archive| archive.source_mmap.clone());
                job.plan_task(
                    source_mmap,
                    Some(format),
                    replace_encode_options(high_quality),
                    move |result| Message::ReplacePlanRefreshed { attempt, result },
                )
            }
            Message::ReplaceHighQualityToggled(high_quality) => {
                let Some(state) = self.pending_replace.as_mut() else {
                    return Task::none();
                };
                state.high_quality = high_quality;
                state.planning = true;
                // A fresh attempt invalidates any completion still in
                // flight from an earlier toggle.
                self.replace_attempt = self.replace_attempt.wrapping_add(1);
                let attempt = self.replace_attempt;
                let format = state.chooser;
                let job = ReplaceJob::from_state(state);
                let source_mmap = self
                    .editor
                    .archives()
                    .get(job.archive_index)
                    .and_then(|archive| archive.source_mmap.clone());
                job.plan_task(
                    source_mmap,
                    Some(format),
                    replace_encode_options(high_quality),
                    move |result| Message::ReplacePlanRefreshed { attempt, result },
                )
            }
            Message::ReplacePlanRefreshed { attempt, result } => {
                if attempt != self.replace_attempt {
                    return Task::none();
                }
                let ready = match *result {
                    Ok(ready) => ready,
                    Err(error) => {
                        if let Some(state) = self.pending_replace.as_mut() {
                            state.planning = false;
                        }
                        self.toast = Some(error);
                        return Task::none();
                    }
                };
                if let Some(state) = self.pending_replace.as_mut() {
                    state.chooser = ready.plan.0.format;
                    state.after_handle = iced::widget::image::Handle::from_rgba(
                        ready.plan.0.width,
                        ready.plan.0.height,
                        ready.plan.0.preview_rgba.clone(),
                    );
                    state.plan = ready.plan;
                    state.planning = false;
                }
                Task::none()
            }
            Message::ReplaceConfirmed => {
                let Some(state) = self.pending_replace.take() else {
                    return Task::none();
                };
                // Invalidate any re-plan still in flight.
                self.replace_attempt = self.replace_attempt.wrapping_add(1);
                self.texture_fullscreen = None;
                let archive_index = state.archive_index;
                let entry_index = state.entry_index;
                let texture_index = state.texture_index;
                let entry = state.entry.clone();
                let archive_path = state.archive_path.clone();
                let Some(target) = self.claim_archive_task(archive_index, TaskKind::Reads) else {
                    if self.editor.archives().get(archive_index).is_none() {
                        self.toast = Some(t::toast_archive_closed());
                    } else {
                        // Keep the dialog so it can be confirmed once the
                        // running task ends.
                        self.toast = Some(t::toast_operation_running());
                        self.pending_replace = Some(state);
                    }
                    return Task::none();
                };
                let archive = &self.editor.archives()[archive_index];
                let generation = archive.generation();
                let source_mmap = archive.source_mmap.clone();
                let progress_guard = archive.progress.clone();
                let plan = state.plan.clone();
                Task::perform(
                    async move {
                        let _guard = FinishProgressOnDrop(progress_guard);
                        tokio::task::spawn_blocking(move || -> Result<Arc<Vec<u8>>, String> {
                            let bytes = crate::parser::read_entry_bytes_with_source(
                                &entry,
                                archive_path.as_deref(),
                                source_mmap.as_deref(),
                            )
                            .map_err(|error| error.to_string())?;
                            let converted = crate::compat::convert::apply_replace(
                                &bytes,
                                texture_index,
                                &plan.0,
                            )?;
                            Ok(Arc::new(converted))
                        })
                        .await
                        .unwrap_or_else(|error| Err(format!("task panicked: {error}")))
                    },
                    move |result| Message::ReplaceApplied {
                        target,
                        generation,
                        entry_index,
                        result: result.map(AppliedBytes),
                    },
                )
            }
            Message::ReplaceApplied {
                target,
                generation,
                entry_index,
                result,
            } => {
                match result {
                    Ok(AppliedBytes(bytes)) => {
                        let Some(archive_index) = self.resolve_archive_target(&target) else {
                            self.toast = Some(t::toast_archive_closed());
                            return Task::none();
                        };
                        let archive = &mut self.editor.archives_mut()[archive_index];
                        if archive.generation() != generation {
                            self.toast = Some(t::toast_archive_changed_discarded());
                            return Task::none();
                        }
                        if let Some(entry) = archive.entries.get_mut(entry_index) {
                            entry.override_bytes = Some(bytes);
                        }
                        archive.dirty = true;
                        archive.invalidate_entry_caches_keeping_report();
                        self.toast = Some(t::toast_texture_replaced());
                        if self.editor.selected_archive() == Some(archive_index) {
                            return self.decode_texture_entry(entry_index);
                        }
                        return Task::none();
                    }
                    Err(error) => {
                        self.toast = Some(t::toast_replace_failed(error.to_string()));
                    }
                }
                Task::none()
            }
            Message::ReplaceCancelled => {
                self.replace_attempt = self.replace_attempt.wrapping_add(1);
                self.pending_replace = None;
                self.texture_fullscreen = None;
                Task::none()
            }
            Message::ImportImageAsTxdRequested => {
                let Some(archive_index) = self.editor.selected_archive() else {
                    self.toast = Some(t::toast_no_archive_selected());
                    return Task::none();
                };
                if self.refuse_if_busy(archive_index) {
                    return Task::none();
                }
                let Some(archive) = self.editor.archives().get(archive_index) else {
                    return Task::none();
                };
                let Some(target_id) = archive.target_game else {
                    self.toast = Some(t::toast_no_target());
                    return self.open_validator_popup();
                };
                if let Err(error) = crate::compat::convert::writable_target(target_id) {
                    self.toast = Some(t::toast_target_error(error.to_string()));
                    return self.open_validator_popup();
                }
                if self.new_txd_picker_open || self.new_txd_plan_in_flight {
                    self.toast = Some(t::toast_import_busy());
                    return Task::none();
                }
                if !self.can_open_native_dialog() {
                    return Task::none();
                }
                self.new_txd_picker_open = true;
                self.new_txd_attempt = self.new_txd_attempt.wrapping_add(1);
                let attempt = self.new_txd_attempt;
                self.launch_native_dialog(dialogs::pick_image_file(), move |path| {
                    Message::NewTxdImagePicked { attempt, path }
                })
            }
            Message::NewTxdImagePicked { attempt, path } => {
                if attempt != self.new_txd_attempt {
                    return Task::none();
                }
                self.new_txd_picker_open = false;
                let Some(path) = path else {
                    return Task::none();
                };
                let Some(archive_index) = self.editor.selected_archive() else {
                    return Task::none();
                };
                let Some(archive) = self.editor.archives().get(archive_index) else {
                    return Task::none();
                };
                let Some(target_id) = archive.target_game else {
                    return Task::none();
                };
                let Ok(target) = crate::compat::convert::writable_target(target_id) else {
                    return Task::none();
                };
                let archive_name = archive.file_name.clone();
                self.new_txd_plan_in_flight = true;
                self.toast = Some(t::toast_preparing_import());
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            plan_txd_import(
                                archive_index,
                                path,
                                target,
                                &archive_name,
                                None,
                                crate::compat::encode::EncodeOptions::default(),
                            )
                        })
                        .await
                        .unwrap_or_else(|error| Err(format!("task panicked: {error}")))
                    },
                    move |result| Message::NewTxdPlanned {
                        attempt,
                        result: Box::new(result),
                    },
                )
            }
            Message::NewTxdPlanned { attempt, result } => {
                if attempt != self.new_txd_attempt {
                    return Task::none();
                }
                self.new_txd_plan_in_flight = false;
                let ready = match *result {
                    Ok(ready) => ready,
                    Err(error) => {
                        self.toast = Some(error);
                        return Task::none();
                    }
                };
                // Keep whatever name and quality choice the user already
                // set across a re-plan.
                let texture_name = self
                    .pending_new_txd
                    .as_ref()
                    .map(|state| state.texture_name.clone())
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| ready.texture_name.clone());
                let high_quality = self
                    .pending_new_txd
                    .as_ref()
                    .is_some_and(|state| state.high_quality);
                // The fullscreen view reuses the full-resolution pixels; the
                // inline dialog preview is a cheap 2x2-box downscale of the
                // same encoded result. The plan keeps its own copy behind
                // the Arc, so only the downscale costs extra work here.
                let rgba = ready.plan.0.preview_rgba.clone();
                let (preview_width, preview_height, preview_rgba) =
                    crate::ui::texture_preview::downscaled_rgba(
                        &rgba,
                        ready.plan.0.width,
                        ready.plan.0.height,
                        INLINE_PREVIEW_MAX_DIM,
                    );
                let preview_handle = iced::widget::image::Handle::from_rgba(
                    preview_width,
                    preview_height,
                    preview_rgba,
                );
                let after_handle = iced::widget::image::Handle::from_rgba(
                    ready.plan.0.width,
                    ready.plan.0.height,
                    rgba,
                );
                self.pending_new_txd = Some(NewTxdState {
                    archive_index: ready.archive_index,
                    source_path: ready.source_path,
                    source_name: ready.source_name,
                    texture_name,
                    target: ready.target,
                    chooser: ready.plan.0.format,
                    high_quality,
                    plan: ready.plan,
                    preview_handle,
                    after_handle,
                    planning: false,
                });
                self.toast = None;
                Task::none()
            }
            Message::NewTxdNameChanged(name) => {
                if let Some(state) = self.pending_new_txd.as_mut() {
                    state.texture_name = name;
                }
                Task::none()
            }
            Message::NewTxdFormatChanged(format) => {
                let Some(state) = self.pending_new_txd.as_mut() else {
                    return Task::none();
                };
                state.chooser = format;
                state.planning = true;
                self.new_txd_attempt = self.new_txd_attempt.wrapping_add(1);
                let attempt = self.new_txd_attempt;
                let archive_index = state.archive_index;
                let path = state.source_path.clone();
                let target = state.target;
                let high_quality = state.high_quality;
                let archive_name = self
                    .editor
                    .archives()
                    .get(archive_index)
                    .map(|archive| archive.file_name.clone())
                    .unwrap_or_default();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            plan_txd_import(
                                archive_index,
                                path,
                                target,
                                &archive_name,
                                Some(format),
                                replace_encode_options(high_quality),
                            )
                        })
                        .await
                        .unwrap_or_else(|error| Err(format!("task panicked: {error}")))
                    },
                    move |result| Message::NewTxdPlanned {
                        attempt,
                        result: Box::new(result),
                    },
                )
            }
            Message::NewTxdHighQualityToggled(high_quality) => {
                let Some(state) = self.pending_new_txd.as_mut() else {
                    return Task::none();
                };
                state.high_quality = high_quality;
                state.planning = true;
                self.new_txd_attempt = self.new_txd_attempt.wrapping_add(1);
                let attempt = self.new_txd_attempt;
                let archive_index = state.archive_index;
                let path = state.source_path.clone();
                let target = state.target;
                let format = state.chooser;
                let archive_name = self
                    .editor
                    .archives()
                    .get(archive_index)
                    .map(|archive| archive.file_name.clone())
                    .unwrap_or_default();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            plan_txd_import(
                                archive_index,
                                path,
                                target,
                                &archive_name,
                                Some(format),
                                replace_encode_options(high_quality),
                            )
                        })
                        .await
                        .unwrap_or_else(|error| Err(format!("task panicked: {error}")))
                    },
                    move |result| Message::NewTxdPlanned {
                        attempt,
                        result: Box::new(result),
                    },
                )
            }
            Message::NewTxdConfirmed => {
                let Some(state) = self.pending_new_txd.take() else {
                    return Task::none();
                };
                if self.refuse_if_busy(state.archive_index) {
                    self.pending_new_txd = Some(state);
                    return Task::none();
                }
                let mut name = state.texture_name.trim().to_string();
                if name.is_empty() {
                    self.toast = Some(t::toast_txd_name_required());
                    self.pending_new_txd = Some(state);
                    return Task::none();
                }
                if !name.to_ascii_lowercase().ends_with(".txd") {
                    name.push_str(".txd");
                }
                let bytes =
                    crate::compat::convert::build_new_txd(&state.plan.0, state.target, &name);
                let Some(archive) = self.editor.archives_mut().get_mut(state.archive_index) else {
                    self.toast = Some(t::toast_archive_closed());
                    return Task::none();
                };
                if archive
                    .entries
                    .iter()
                    .any(|entry| entry.file_name.eq_ignore_ascii_case(&name))
                {
                    self.toast = Some(t::toast_entry_exists(name.as_str()));
                    self.pending_new_txd = Some(state);
                    return Task::none();
                }
                // The entry is in: invalidate any plan still in flight so
                // it cannot re-open the dialog.
                self.new_txd_attempt = self.new_txd_attempt.wrapping_add(1);
                self.texture_fullscreen = None;
                let mut entry = crate::archive::EntryInfo::new(&name);
                entry.imported = true;
                entry.sector = (crate::parser::sector_rounded_size(bytes.len() as u64)
                    / crate::parser::SECTOR_SIZE) as u32;
                entry.override_bytes = Some(Arc::new(bytes));
                let new_index = archive.entries.len();
                archive.entries.push(entry);
                archive.dirty = true;
                archive.invalidate_entry_caches_keeping_report();
                let archive_index = state.archive_index;
                self.toast = Some(t::toast_entry_added(name.as_str()));
                if let Some(archive) = self.editor.archives_mut().get_mut(archive_index) {
                    for entry in archive.entries.iter_mut() {
                        entry.selected = false;
                    }
                    if let Some(entry) = archive.entries.get_mut(new_index) {
                        entry.selected = true;
                    }
                    archive.update_selected_list(&self.search, self.config.literal_file_types);
                }
                self.editor.select_entry(new_index, false, false);
                self.refresh_imported_verdicts(archive_index);
                Task::none()
            }
            Message::NewTxdCancelled => {
                self.new_txd_attempt = self.new_txd_attempt.wrapping_add(1);
                self.pending_new_txd = None;
                self.texture_fullscreen = None;
                Task::none()
            }
            Message::BulkConvertRequested => {
                let Some(archive_index) = self.editor.selected_archive() else {
                    self.toast = Some(t::toast_no_archive_selected());
                    return Task::none();
                };
                if self.refuse_if_busy(archive_index) {
                    return Task::none();
                }
                let Some(archive) = self.editor.archives().get(archive_index) else {
                    return Task::none();
                };
                let Some(target_id) = archive.target_game else {
                    self.toast = Some(t::toast_set_target_first());
                    return Task::none();
                };
                let Ok(target) = crate::compat::convert::writable_target(target_id) else {
                    self.toast = Some(t::toast_bully_texture_writing());
                    return Task::none();
                };
                // The user's selection is the per-entry `selected` flag.
                // `selected_indices` is the display-row list (every row the
                // table currently shows), not the selection — using it here
                // converted the whole visible list with nothing selected.
                let selected: Vec<usize> = archive
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| entry.selected)
                    .map(|(index, _)| index)
                    .collect();
                if selected.is_empty() {
                    self.toast = Some(t::toast_select_entries_to_convert());
                    return Task::none();
                }
                let selected_entries: Vec<(usize, EntryInfo)> = selected
                    .iter()
                    .filter_map(|&index| {
                        archive
                            .entries
                            .get(index)
                            .map(|entry| (index, entry.clone()))
                    })
                    .collect();
                let archive_path = archive.path.clone();
                let source_mmap = archive.source_mmap.clone();
                let source_label = archive.file_name.clone();
                let archive_generation = archive.generation();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            plan_bulk_convert(
                                archive_index,
                                archive_generation,
                                archive_path,
                                source_mmap.as_deref(),
                                source_label,
                                &selected_entries,
                                target,
                            )
                        })
                        .await
                        .unwrap_or_else(|error| Err(format!("task panicked: {error}")))
                    },
                    |result| Message::BulkConvertPlanned(Box::new(result)),
                )
            }
            Message::BulkConvertPlanned(result) => {
                let ready = match *result {
                    Ok(ready) => ready,
                    Err(error) => {
                        self.toast = Some(error);
                        return Task::none();
                    }
                };
                let current = self.editor.archives().get(ready.archive_index);
                if !current.is_some_and(|archive| {
                    archive.generation() == ready.archive_generation
                        && archive.file_name == ready.source_label
                        && archive.path == ready.source_path
                }) {
                    self.toast = Some(t::toast_archive_changed_planning());
                    return Task::none();
                }
                if ready.entries.is_empty() {
                    self.toast = Some(
                        if ready.ignored_non_txd == ready.selected_count && ready.selected_count > 0
                        {
                            t::toast_convert_only_txd()
                        } else {
                            t::toast_convert_all_native()
                        },
                    );
                    return Task::none();
                }
                self.pending_bulk = Some(BulkConvertState {
                    archive_index: ready.archive_index,
                    archive_generation: ready.archive_generation,
                    source_label: ready.source_label,
                    source_path: ready.source_path,
                    entries: ready.entries,
                    ignored_non_txd: ready.ignored_non_txd,
                });
                self.toast = None;
                Task::none()
            }
            Message::BulkConvertConfirmed => {
                let Some(state) = self.pending_bulk.take() else {
                    return Task::none();
                };
                let archive_index = state.archive_index;
                if self.refuse_if_busy(archive_index) {
                    return Task::none();
                }
                let Some(archive) = self.editor.archives().get(archive_index) else {
                    self.toast = Some(t::toast_archive_closed());
                    return Task::none();
                };
                if archive.generation() != state.archive_generation
                    || archive.file_name != state.source_label
                    || archive.path != state.source_path
                {
                    self.toast = Some(t::toast_archive_changed_after_plan());
                    return Task::none();
                }
                let Some(target) = self.claim_archive_task(archive_index, TaskKind::Reads) else {
                    self.toast = Some(t::toast_operation_running());
                    self.pending_bulk = Some(state);
                    return Task::none();
                };
                let archive = &self.editor.archives()[archive_index];
                let archive_path = archive.path.clone();
                let source_mmap = archive.source_mmap.clone();
                let progress_guard = archive.progress.clone();
                let archive_generation = state.archive_generation;
                let source_label = state.source_label;
                let source_path = state.source_path;
                let entries = state.entries;
                Task::perform(
                    async move {
                        let _guard = FinishProgressOnDrop(progress_guard);
                        tokio::task::spawn_blocking(move || {
                            convert_bulk_entries(
                                &entries,
                                archive_path.as_deref(),
                                source_mmap.as_deref(),
                            )
                        })
                        .await
                        .unwrap_or_else(|error| Err(format!("task panicked: {error}")))
                    },
                    move |result| Message::BulkConvertApplied {
                        target,
                        archive_index,
                        archive_generation,
                        source_label,
                        source_path,
                        result: result.map(SavePatches),
                    },
                )
            }
            Message::BulkConvertApplied {
                archive_index,
                archive_generation,
                source_label,
                source_path,
                result,
                ..
            } => {
                match result {
                    Ok(SavePatches(patches)) => {
                        let texture_count: usize = patches.len();
                        let Some(archive) = self.editor.archives_mut().get_mut(archive_index)
                        else {
                            self.toast = Some(t::toast_archive_closed());
                            return Task::none();
                        };
                        if archive.generation() != archive_generation
                            || archive.file_name != source_label
                            || archive.path != source_path
                        {
                            self.toast = Some(t::toast_archive_changed_during());
                            return Task::none();
                        }
                        for (entry_index, bytes) in patches {
                            if let Some(entry) = archive.entries.get_mut(entry_index) {
                                entry.override_bytes = Some(bytes);
                            }
                        }
                        archive.dirty = true;
                        archive.invalidate_entry_caches_keeping_report();
                        self.toast = Some(t::toast_converted(texture_count));
                        let _ = self.refresh_inspection();
                    }
                    Err(error) => {
                        self.toast = Some(t::toast_conversion_failed(error.to_string()));
                    }
                }
                Task::none()
            }
            Message::BulkConvertCancelled => {
                self.pending_bulk = None;
                Task::none()
            }
            Message::SaveCheckCancelled => {
                self.pending_save = None;
                // A guard-initiated save that got cancelled cancels the
                // whole close request.
                self.close_after_save = None;
                self.toast = Some(t::toast_save_cancelled());
                Task::none()
            }

            Message::SaveCompleted { target, result } => {
                match result {
                    Ok(archive) => {
                        let Some(index) = self.resolve_archive_target(&target) else {
                            // The tab was closed while saving: the file is
                            // written, and no other tab may take its place.
                            self.restore_missing_mmaps();
                            if self.close_after_save.as_ref() == Some(&target) {
                                self.close_after_save = None;
                            }
                            self.toast = Some(t::toast_archive_closed());
                            return Task::none();
                        };
                        self.editor.replace_archive(index, archive);
                        self.restore_missing_mmaps();
                        if let Some(archive) = self.editor.archives_mut().get_mut(index) {
                            Self::adopt_target(&self.config, archive);
                        }
                        if self.editor.selected_archive() == Some(index) {
                            let _ = self.refresh_inspection();
                        }
                        self.toast = Some(t::toast_archive_saved());
                        // The unsaved-changes guard may have saved in
                        // order to close: finish the close now.
                        if self.close_after_save.as_ref() == Some(&target) {
                            self.close_after_save = None;
                            return self.close_archive_at(index);
                        }
                    }
                    Err(err) => {
                        self.restore_missing_mmaps();
                        self.close_after_save = None;
                        self.toast = Some(t::toast_save_failed(err.to_string()));
                    }
                };
                Task::none()
            }
            Message::PackArchive => {
                self.toast = None;
                let Some((index, archive)) = self.editor.clone_selected_archive() else {
                    self.toast = Some(t::toast_no_archive_selected());
                    return Task::none();
                };
                if self.archive_task_running(index) {
                    self.toast = Some(t::toast_operation_running());
                    return Task::none();
                }
                let Some(path) = archive.path.clone() else {
                    self.toast = Some(t::toast_save_before_pack());
                    return Task::none();
                };
                if !path.exists() {
                    self.toast = Some(t::toast_archive_file_missing());
                    return Task::none();
                }
                let version = archive.version;
                self.run_pack(index, archive, path, version)
            }
            Message::PackCompleted { target, result } => {
                match result {
                    Ok(outcome) => {
                        let Some(index) = self.resolve_archive_target(&target) else {
                            self.restore_missing_mmaps();
                            self.toast = Some(t::toast_archive_closed());
                            return Task::none();
                        };
                        let reclaimed = outcome.stats.reclaimed_bytes();
                        let packed = outcome.stats.packed_bytes;
                        self.editor.replace_archive(index, outcome.archive);
                        self.restore_missing_mmaps();
                        if self.editor.selected_archive() == Some(index) {
                            let _ = self.refresh_inspection();
                        }
                        self.toast = if reclaimed > 0 {
                            Some(t::toast_packed(
                                format_byte_count(reclaimed),
                                format_byte_count(packed),
                            ))
                        } else {
                            Some(t::toast_packed_nothing(format_byte_count(packed)))
                        };
                    }
                    Err(err) => {
                        self.restore_missing_mmaps();
                        self.toast = Some(t::toast_pack_failed(err.to_string()));
                    }
                }
                Task::none()
            }
            _ => self.update_tail(message),
        }
    }

    fn update_tail(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Noop
            | Message::NativeDialogFinished(_)
            | Message::ShortcutPressed(_)
            | Message::NewArchive
            | Message::OpenArchive
            | Message::OpenArchiveResult(_)
            | Message::ArchiveOpenCompleted { .. }
            | Message::OpenRecent(_)
            | Message::SaveArchive
            | Message::SaveArchiveAs
            | Message::SaveArchiveAsResult(_)
            | Message::SaveCompleted { .. }
            | Message::SaveCheckConfirmed
            | Message::SaveCheckFixToggled(_)
            | Message::SaveFixesReady { .. }
            | Message::SaveCheckCancelled
            | Message::TextureReplaceRequested
            | Message::ReplaceImagePicked { .. }
            | Message::ReplacePlanned { .. }
            | Message::ReplaceFormatChanged(_)
            | Message::ReplaceHighQualityToggled(_)
            | Message::ReplacePlanRefreshed { .. }
            | Message::ReplaceConfirmed
            | Message::ReplaceApplied { .. }
            | Message::ReplaceCancelled
            | Message::ImportImageAsTxdRequested
            | Message::NewTxdImagePicked { .. }
            | Message::NewTxdPlanned { .. }
            | Message::NewTxdNameChanged(_)
            | Message::NewTxdFormatChanged(_)
            | Message::NewTxdHighQualityToggled(_)
            | Message::NewTxdConfirmed
            | Message::NewTxdCancelled
            | Message::BulkConvertRequested
            | Message::BulkConvertPlanned(_)
            | Message::BulkConvertConfirmed
            | Message::BulkConvertApplied { .. }
            | Message::BulkConvertCancelled
            | Message::PackArchive
            | Message::PackCompleted { .. } => Task::none(),

            Message::CloseSelectedArchive => {
                let Some(index) = self.editor.selected_archive() else {
                    return Task::none();
                };
                self.request_archive_close(index)
            }
            Message::CloseArchiveTab(index) => self.request_archive_close(index),
            Message::WindowChrome(message) => self.update_window_chrome(message),
            Message::ShowToast(text) => {
                self.toast = Some(text);
                Task::none()
            }
            Message::WindowCloseRequested(window) => {
                // Keep the owner HWND alive while a parented OS file dialog is
                // open so we never destroy the window out from under
                // `IFileDialog::Show(hwnd)`.
                if self.native_dialog_open {
                    return Task::none();
                }
                if self.editor.archives().iter().any(|archive| archive.dirty) {
                    self.pending_close = Some(PendingClose::Window(window));
                    Task::none()
                } else {
                    self.hide_window_then_close(window)
                }
            }
            Message::CloseGuardSave => {
                let Some(pending) = self.pending_close else {
                    return Task::none();
                };
                match pending {
                    PendingClose::Archive(index) => {
                        let Some(archive) = self.editor.archives().get(index).cloned() else {
                            self.pending_close = None;
                            return Task::none();
                        };
                        self.pending_close = None;
                        self.close_after_save = Some(ArchiveTarget::from_archive(index, &archive));
                        // Route through the normal save (and its pre-save
                        // report when one is needed).
                        let Some(path) = archive.path.clone() else {
                            return Task::done(Message::SaveArchiveAs);
                        };
                        if !path.exists() {
                            return Task::done(Message::SaveArchiveAs);
                        }
                        let version = archive.version;
                        self.begin_save(index, archive, path, version, false)
                    }
                    PendingClose::Window(_) => {
                        // Quitting saves nothing by itself; the dialog
                        // only offers discard for the whole window.
                        Task::none()
                    }
                }
            }
            Message::CloseGuardDiscard => {
                let Some(pending) = self.pending_close.take() else {
                    return Task::none();
                };
                match pending {
                    PendingClose::Archive(index) => self.close_archive_at(index),
                    PendingClose::Window(window) => {
                        // Fade to black before closing: the last visible
                        // frame must be dark, so swapchain/DWM teardown
                        // cannot flash the (light) desktop buffer at
                        // low-light users. The deadline guarantees the
                        // close even if the fade is interrupted.
                        self.quitting = Some(window);
                        self.animator.animate_from_current(
                            ANIM_QUIT_FADE,
                            1.0,
                            QUIT_FADE_DURATION,
                            crate::ui::easing::Easing::CubicOut,
                        );
                        Task::perform(
                            async {
                                tokio::time::sleep(QUIT_FADE_DEADLINE).await;
                            },
                            |_| Message::QuitFadeDone,
                        )
                    }
                }
            }
            Message::QuitFadeDone => {
                if let Some(window) = self.quitting {
                    // Keep `quitting` set until the window is hidden. Clearing
                    // it here can produce one unmasked frame at the exact
                    // point where the compositor is being torn down.
                    self.hide_window_then_close(window)
                } else {
                    Task::none()
                }
            }
            Message::OpenTextureFullscreen(snapshot) => {
                self.texture_fullscreen = Some(snapshot);
                Task::none()
            }
            Message::CloseTextureFullscreen => {
                self.texture_fullscreen = None;
                Task::none()
            }
            Message::QuitWindowHidden => {
                if let Some(window) = self.quitting.take() {
                    iced::window::close::<Message>(window).map(|_| Message::Noop)
                } else {
                    Task::none()
                }
            }
            Message::CloseGuardCancel => {
                self.pending_close = None;
                self.close_after_save = None;
                Task::none()
            }
            Message::SelectArchiveTab(index) => {
                self.compare_state = None;
                self.compare_phase = 0.0;
                self.start_archive_tab_feedback(index);
                self.start_click_ripple(RippleTarget::ArchiveTab(index));
                self.set_active_texture_preview_target(None);
                self.editor.select_archive(index);
                self.active_viewer_entry = None;
                self.clear_viewer_load();
                self.viewer3d_handle.clear();
                self.agr_playback = None;
                let task = self.refresh_inspection();
                Task::batch(vec![task, Task::none()])
            }

            Message::ImportFiles => {
                self.toast = None;
                self.launch_native_dialog(dialogs::import_files(), Message::ImportFilesResult)
            }
            Message::ImportFilesResult(paths) => {
                if paths.is_empty() {
                    return Task::none();
                }
                let Some(index) = self.editor.selected_archive() else {
                    self.toast = Some(t::toast_open_archive_to_import());
                    return Task::none();
                };
                self.begin_import(index, paths, None, None)
            }
            Message::ImportReplaceFiles => {
                self.toast = None;
                self.launch_native_dialog(
                    dialogs::import_files(),
                    Message::ImportReplaceFilesResult,
                )
            }
            Message::ImportReplaceFilesResult(paths) => {
                if paths.is_empty() {
                    return Task::none();
                }
                let Some(index) = self.editor.selected_archive() else {
                    self.toast = Some(t::toast_open_archive_to_import());
                    return Task::none();
                };
                self.begin_import(index, paths, None, Some(DuplicatePolicy::Replace))
            }
            Message::ImportPreflightCompleted {
                target,
                paths,
                folder,
                on_duplicate,
                checks,
            } => {
                let folder = folder.map(|boxed| *boxed);
                if checks.iter().any(|check| check.has_issues()) {
                    if let Some(existing) = self.pending_import.as_mut()
                        && existing.target == target
                        && existing.folder.is_none()
                        && folder.is_none()
                        && existing.on_duplicate == on_duplicate
                    {
                        existing.paths.extend(paths);
                        existing.checks.extend(checks);
                    } else {
                        self.pending_import = Some(PendingImport {
                            target,
                            paths,
                            folder,
                            on_duplicate,
                            checks,
                        });
                    }
                    return Task::none();
                }
                let Some(index) = self.resolve_archive_target(&target) else {
                    self.toast = Some(t::toast_target_archive_closed());
                    return Task::none();
                };
                match folder {
                    Some((plan, policy)) => {
                        let archive = self.editor.archives()[index].clone();
                        self.run_folder_import(index, archive, plan, policy)
                    }
                    None => {
                        let version = self.editor.archives()[index].version;
                        Self::import_archive_task(target, version, paths, true, on_duplicate)
                    }
                }
            }
            Message::ImportCheckConfirmed => {
                let Some(pending) = self.pending_import.take() else {
                    return Task::none();
                };
                let Some(index) = self.resolve_archive_target(&pending.target) else {
                    self.toast = Some(t::toast_target_archive_closed());
                    return Task::none();
                };
                match pending.folder {
                    Some((plan, policy)) => {
                        let archive = self.editor.archives()[index].clone();
                        self.run_folder_import(index, archive, plan, policy)
                    }
                    None => {
                        let version = self.editor.archives()[index].version;
                        Self::import_archive_task(
                            pending.target,
                            version,
                            pending.paths,
                            true,
                            pending.on_duplicate,
                        )
                    }
                }
            }
            Message::ImportCheckCancelled => {
                self.pending_import = None;
                self.toast = Some(t::toast_import_cancelled());
                Task::none()
            }
            Message::ImportCompleted {
                target,
                checked,
                on_duplicate,
                result,
            } => {
                let batch = match result {
                    Ok(batch) => batch,
                    Err(error) => {
                        self.toast = Some(t::toast_import_failed(error));
                        return Task::none();
                    }
                };
                let Some(index) = self.resolve_archive_target(&target) else {
                    self.toast = Some(t::toast_target_archive_closed());
                    return Task::none();
                };
                if self.archive_rewriting(index) {
                    self.deferred_imports.push(DeferredImport {
                        target,
                        checked,
                        on_duplicate,
                        batch,
                    });
                    self.toast = Some(t::toast_import_waiting());
                    return Task::none();
                }
                match on_duplicate {
                    Some(policy) => self.apply_import(index, batch, checked, move |_| {
                        policy == DuplicatePolicy::Replace
                    }),
                    None => self.apply_import_or_ask(index, target, checked, batch),
                }
            }
            Message::ToggleImportDuplicate { index, replace } => {
                if let Some(conflict) = self
                    .pending_duplicates
                    .front_mut()
                    .and_then(|pending| pending.conflicts.get_mut(index))
                {
                    conflict.replace = replace;
                }
                Task::none()
            }
            Message::ToggleAllImportDuplicates(replace) => {
                if let Some(pending) = self.pending_duplicates.front_mut() {
                    for conflict in &mut pending.conflicts {
                        conflict.replace = replace;
                    }
                }
                Task::none()
            }
            Message::ResolveImportDuplicates => {
                let Some(pending) = self.pending_duplicates.pop_front() else {
                    return Task::none();
                };
                let Some(index) = self.resolve_archive_target(&pending.target) else {
                    self.toast = Some(t::toast_target_archive_closed());
                    return Task::none();
                };
                if self.refuse_if_busy(index) {
                    self.pending_duplicates.push_front(pending);
                    return Task::none();
                }
                let replacing: crate::collections::HashSet<compact_str::CompactString> = pending
                    .conflicts
                    .into_iter()
                    .filter(|conflict| conflict.replace)
                    .map(|conflict| conflict.key)
                    .collect();
                self.apply_import(index, pending.batch, pending.checked, move |name| {
                    replacing.contains(name)
                })
            }
            Message::CancelImportDuplicates => {
                if self.pending_duplicates.pop_front().is_some() {
                    self.toast = Some(t::toast_import_cancelled());
                }
                Task::none()
            }

            Message::ImportFolder => {
                self.toast = None;
                if self.editor.selected_archive().is_none() {
                    self.toast = Some(t::toast_open_archive_to_import_folder());
                    return Task::none();
                }
                self.launch_native_dialog(dialogs::import_folder(), Message::ImportFolderResult)
            }
            Message::ImportFolderResult(Some(folder)) => {
                let Some((index, archive)) = self.editor.clone_selected_archive() else {
                    self.toast = Some(t::toast_open_archive_to_import_folder());
                    return Task::none();
                };
                Self::scan_import_folder_task(
                    ArchiveTarget::from_archive(index, &archive),
                    archive,
                    folder,
                )
            }
            Message::ImportFolderResult(None) => Task::none(),
            Message::PickGameFolder => {
                let current = self
                    .editor
                    .selected_archive()
                    .and_then(|index| self.editor.archives().get(index))
                    .and_then(|archive| archive.path.as_deref())
                    .and_then(|path| self.config.game_root_for(path));
                self.launch_native_dialog(
                    dialogs::pick_game_folder(current),
                    Message::GameFolderPicked,
                )
            }
            Message::GameFolderPicked(Some(root)) => self.apply_game_folder(Some(root)),
            Message::GameFolderPicked(None) => Task::none(),
            Message::ResetGameFolder => self.apply_game_folder(None),
            Message::FolderScanCompleted { target, result } => {
                match result {
                    Ok(plan) if plan.files.is_empty() => {
                        self.toast = Some(t::toast_no_files_in_folder(
                            plan.folder.display().to_string(),
                        ));
                    }
                    Ok(plan) => {
                        if self.resolve_archive_target(&target).is_some() {
                            self.pending_folder_import = Some((target, plan));
                        } else {
                            self.toast = Some(t::toast_folder_scan_target_changed());
                        }
                    }
                    Err(error) => {
                        self.toast = Some(t::toast_folder_scan_failed(error.to_string()));
                    }
                }
                Task::none()
            }
            Message::ConfirmFolderImport(duplicate_policy) => {
                let Some((target, plan)) = self.pending_folder_import.take() else {
                    return Task::none();
                };
                let Some(index) = self.resolve_archive_target(&target) else {
                    self.toast = Some(t::toast_target_archive_closed());
                    return Task::none();
                };
                if self.archive_task_running(index) {
                    self.toast = Some(t::toast_operation_running());
                    return Task::none();
                }
                self.begin_import(
                    index,
                    plan.files.clone(),
                    Some((plan, duplicate_policy)),
                    None,
                )
            }
            Message::CancelFolderImport => {
                self.pending_folder_import = None;
                Task::none()
            }
            Message::FolderImportCompleted { target, result } => {
                match result {
                    Ok(outcome) => {
                        let Some(index) = self.resolve_archive_target(&target) else {
                            self.toast = Some(t::toast_folder_import_discarded());
                            return Task::none();
                        };
                        let summary = outcome.summary;
                        self.editor.replace_archive(index, outcome.archive);
                        if let Some(archive) = self.editor.archives_mut().get_mut(index) {
                            archive
                                .update_selected_list(&self.search, self.config.literal_file_types);
                        }
                        self.refresh_imported_verdicts(index);
                        self.toast = Some(format_folder_import_summary(&summary));
                        return self.after_entries_replaced(index, outcome.entries_shifted);
                    }
                    Err(error) => {
                        self.toast = Some(t::toast_folder_import_failed(error.to_string()));
                    }
                }
                Task::none()
            }

            Message::ExportAll => self.start_export(ExportMode::All),
            Message::ExportSelected => self.start_export(ExportMode::Selected),

            Message::ExportFolderResult(Some(folder)) => {
                let Some((index, archive)) = self.editor.clone_selected_archive() else {
                    return Task::none();
                };
                let Some(target) = self.claim_archive_task(index, TaskKind::Reads) else {
                    self.toast = Some(t::toast_operation_running());
                    return Task::none();
                };
                let mode = if self.last_export_selected_only {
                    ExportMode::Selected
                } else {
                    ExportMode::All
                };
                self.last_export_selected_only = false;
                self.config.last_export_folder = Some(folder.clone());
                self.save_config();
                if let Some(archive) = self.editor.selected_archive_mut() {
                    archive.last_export_folder = Some(folder.clone());
                }
                let progress_guard = archive.progress.clone();
                let task = ExportTask::new(archive, folder, mode);
                Task::perform(
                    async move {
                        let _guard = FinishProgressOnDrop(progress_guard);
                        tokio::task::spawn_blocking(move || task.run_blocking())
                            .await
                            .map_err(|e| format!("export task panicked: {e}"))?
                            .map_err(|e| e.to_string())
                    },
                    move |result| Message::ExportCompleted { target, result },
                )
            }
            Message::ExportFolderResult(None) => Task::none(),

            Message::ExportCompleted { target, result } => {
                let index = self.resolve_archive_target(&target);
                if let Some(archive) =
                    index.and_then(|index| self.editor.archives_mut().get_mut(index))
                {
                    match result {
                        Ok((count, names)) => {
                            archive.export_status = ExportStatus::Done;
                            archive.last_export_count = count;
                            let now = chrono::Local::now().format("%H:%M:%S");
                            let summary = if count == 1 {
                                names
                                    .first()
                                    .cloned()
                                    .unwrap_or_else(|| t::recent_exported_files(1))
                            } else {
                                t::recent_exported_files(count)
                            };
                            archive
                                .recent_exports
                                .push(format!("[{now}] {}", t::recent_exported(summary)));
                            archive.add_log(t::log_exported(count));
                            self.toast = Some(t::toast_exported(count));
                        }
                        Err(err) => {
                            archive.export_status = ExportStatus::Idle;
                            archive.last_export_count = 0;
                            archive.add_log(t::log_export_failed(err.to_string()));
                            self.toast = Some(t::toast_export_failed(err.to_string()));
                        }
                    }
                }
                Task::none()
            }

            Message::ExportEntryList => self.start_manifest_export(),

            Message::ExportEntryListResult(Some(path)) => {
                self.manifest_export_picker_open = false;
                let Some((archive_index, archive)) = self.editor.clone_selected_archive() else {
                    self.toast = Some(t::toast_no_archive_selected());
                    return Task::none();
                };
                let archive_name = archive.file_name.to_string();
                let archive_path = archive.path.clone();
                let archive_generation = archive.generation();
                let names: Vec<String> = archive
                    .entries
                    .iter()
                    .map(|entry| entry.file_name.to_string())
                    .collect();
                let count = names.len();
                if let Some(parent) = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                {
                    self.config.last_compare_folder = Some(parent.to_path_buf());
                    self.save_config();
                }
                let task_path = path.clone();
                let callback_name = archive_name.clone();
                let callback_path = archive_path.clone();
                dev_logger::breadcrumb(&format!(
                    "entry-list export started: {archive_name} ({count} entries)"
                ));
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            crate::compare::write_manifest_file(&task_path, &names)
                                .map_err(|error| error.to_string())
                        })
                        .await
                        .map_err(|error| format!("entry-list export task panicked: {error}"))?
                    },
                    move |result| Message::ExportEntryListCompleted {
                        archive_index,
                        archive_name: callback_name,
                        archive_path: callback_path,
                        archive_generation,
                        path,
                        count,
                        result,
                    },
                )
            }
            Message::ExportEntryListResult(None) => {
                self.manifest_export_picker_open = false;
                Task::none()
            }
            Message::ExportEntryListCompleted {
                archive_index,
                archive_name,
                archive_path,
                archive_generation,
                path,
                count,
                result,
            } => {
                let target_matches = self.compare_archive_matches(
                    archive_index,
                    &archive_name,
                    archive_path.as_ref(),
                    archive_generation,
                );
                match result {
                    Ok(()) => {
                        if target_matches
                            && let Some(archive) = self.editor.archives_mut().get_mut(archive_index)
                        {
                            archive.add_log(t::log_entry_list_exported(
                                count,
                                path.display().to_string(),
                            ));
                        }
                        self.toast = Some(t::toast_entry_list_exported(
                            count,
                            path.display().to_string(),
                        ));
                        dev_logger::breadcrumb(&format!(
                            "entry-list export completed: {} ({count} entries)",
                            path.display()
                        ));
                    }
                    Err(error) => {
                        self.toast = Some(t::toast_entry_list_export_failed(error.to_string()));
                    }
                }
                Task::none()
            }

            Message::CompareWithList => self.start_manifest_compare(),

            Message::CompareManifestResult(Some(path)) => {
                self.compare_picker_open = false;
                let Some((archive_index, archive)) = self.editor.clone_selected_archive() else {
                    self.toast = Some(t::toast_no_archive_selected());
                    return Task::none();
                };
                let target = CompareTarget {
                    request_id: self.compare_request_id.wrapping_add(1),
                    archive_name: archive.file_name.to_string(),
                    archive_path: archive.path.clone(),
                    archive_generation: archive.generation(),
                    manifest_path: path.clone(),
                    archive_entries: archive
                        .entries
                        .iter()
                        .map(|entry| entry.file_name.to_string())
                        .collect(),
                };
                self.compare_request_id = target.request_id;
                let request_id = target.request_id;
                if let Some(parent) = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                {
                    self.config.last_compare_folder = Some(parent.to_path_buf());
                    self.save_config();
                }
                let task_entries = target.archive_entries.clone();
                let task_path = target.manifest_path.clone();
                let archive_name = target.archive_name.clone();
                let archive_path = target.archive_path.clone();
                let archive_generation = target.archive_generation;
                let manifest_path = target.manifest_path.clone();
                self.compare_state = Some(CompareState {
                    target,
                    manifest: None,
                    report: None,
                    case_sensitive: true,
                    show_archive_only: false,
                });
                self.compare_phase = 0.0;
                dev_logger::breadcrumb(&format!(
                    "entry-list comparison started: {archive_name} against {}",
                    manifest_path.display()
                ));
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let manifest = crate::compare::read_manifest_file(&task_path)?;
                            let report = crate::compare::compare_names(
                                &task_entries,
                                &manifest,
                                crate::compare::CompareOptions::default(),
                            );
                            Ok((manifest, report))
                        })
                        .await
                        .map_err(|error| format!("comparison task panicked: {error}"))?
                    },
                    move |result| Message::CompareCompleted {
                        request_id,
                        archive_index,
                        archive_name,
                        archive_path,
                        archive_generation,
                        manifest_path,
                        result,
                    },
                )
            }
            Message::CompareManifestResult(None) => {
                self.compare_picker_open = false;
                Task::none()
            }
            Message::CompareCompleted {
                request_id,
                archive_index,
                archive_name,
                archive_path,
                archive_generation,
                manifest_path,
                result,
            } => {
                let target_matches = self.compare_archive_matches(
                    archive_index,
                    &archive_name,
                    archive_path.as_ref(),
                    archive_generation,
                );
                let state_matches = self.compare_state.as_ref().is_some_and(|state| {
                    state.target.request_id == request_id
                        && state.target.manifest_path == manifest_path
                });
                if !target_matches || !state_matches {
                    let current_request = self
                        .compare_state
                        .as_ref()
                        .map(|state| state.target.request_id);
                    if current_request == Some(request_id) {
                        self.compare_state = None;
                        self.compare_phase = 0.0;
                        self.toast = Some(t::toast_compare_discarded());
                    }
                    dev_logger::breadcrumb("entry-list comparison discarded as stale");
                    return Task::none();
                }
                match result {
                    Ok((manifest, report)) => {
                        let missing = report.missing.len();
                        let archive_only = report.archive_only.len();
                        if let Some(state) = self.compare_state.as_mut() {
                            state.manifest = Some(manifest);
                            state.report = Some(report);
                        }
                        self.compare_phase = 0.0;
                        dev_logger::breadcrumb(&format!(
                            "entry-list comparison completed: {missing} missing, {archive_only} archive-only"
                        ));
                    }
                    Err(error) => {
                        self.compare_state = None;
                        self.compare_phase = 0.0;
                        self.toast = Some(t::toast_compare_failed(error.to_string()));
                    }
                }
                Task::none()
            }
            Message::CompareCaseSensitivityToggled(case_sensitive) => {
                if let Some(state) = self.compare_state.as_mut() {
                    state.case_sensitive = case_sensitive;
                }
                self.recompute_compare_report();
                Task::none()
            }
            Message::CompareShowArchiveOnlyToggled(show_archive_only) => {
                if let Some(state) = self.compare_state.as_mut() {
                    state.show_archive_only = show_archive_only;
                }
                Task::none()
            }
            Message::CopyCompareMissing => {
                let Some(report) = self
                    .compare_state
                    .as_ref()
                    .and_then(|state| state.report.as_ref())
                else {
                    return Task::none();
                };
                if report.missing.is_empty() {
                    self.toast = Some(t::toast_no_missing_to_copy());
                    return Task::none();
                }
                let count = report.missing.len();
                self.toast = Some(t::toast_copied_missing(count));
                iced::clipboard::write::<Message>(report.missing.join("\r\n"))
            }
            Message::CloseCompare => {
                self.compare_state = None;
                self.compare_phase = 0.0;
                Task::none()
            }

            Message::SelectAll => {
                self.editor.select_all(true);
                let task = self.refresh_inspection();
                Task::batch(vec![task, Task::none()])
            }
            Message::InvertSelection => {
                self.editor.invert_selection();
                let task = self.refresh_inspection();
                Task::batch(vec![task, Task::none()])
            }
            Message::ClearSelection => {
                // Escape also dismisses any pending dialog. This is the
                // safety net: a modal with a rendering bug must never be
                // able to trap the user (the window close is intercepted
                // while a dirty-archive guard is open).
                // The fullscreen texture preview sits on top of its dialog,
                // so Escape steps out of it first.
                if self.texture_fullscreen.take().is_some() {
                    return Task::none();
                }
                if self.pending_close.is_some() {
                    self.pending_close = None;
                    self.close_after_save = None;
                    return Task::none();
                }
                if self.compare_state.is_some() {
                    self.compare_state = None;
                    self.compare_phase = 0.0;
                    return Task::none();
                }
                if self.pending_import.is_some() {
                    self.pending_import = None;
                    return Task::none();
                }
                if self.pending_folder_import.take().is_some() {
                    return Task::none();
                }
                if self.pending_duplicates.pop_front().is_some() {
                    self.toast = Some(t::toast_import_cancelled());
                    return Task::none();
                }
                if self.pending_save.is_some() {
                    self.pending_save = None;
                    self.close_after_save = None;
                    self.toast = Some(t::toast_save_cancelled());
                    return Task::none();
                }
                if self.pending_replace.is_some() {
                    self.pending_replace = None;
                    self.texture_fullscreen = None;
                    return Task::none();
                }
                if self.pending_new_txd.is_some() {
                    self.pending_new_txd = None;
                    self.texture_fullscreen = None;
                    return Task::none();
                }
                if self.pending_bulk.is_some() {
                    self.pending_bulk = None;
                    return Task::none();
                }
                self.editor.clear_selection();
                self.set_active_texture_preview_target(None);
                self.inspected_entry = None;
                self.reset_texture_preview_state();
                self.active_viewer_entry = None;
                self.clear_viewer_load();
                self.viewer3d_handle.clear();
                self.agr_playback = None;
                Task::none()
            }
            Message::DeleteSelected => {
                if self.refuse_if_selected_busy() {
                    return Task::none();
                }
                self.editor.delete_selected();
                let task = self.refresh_inspection();
                Task::batch(vec![task, Task::none()])
            }
            Message::StartRename => {
                if self.refuse_if_selected_busy() {
                    return Task::none();
                }
                if let Some(index) = self.editor.selected_entry() {
                    if let Some(archive) = self
                        .editor
                        .archives()
                        .get(self.editor.selected_archive().unwrap_or(0))
                        && let Some(entry) = archive.entries.get(index)
                    {
                        self.rename_buffer = entry.file_name.to_string();
                    }
                    if let Some(archive) = self.editor.selected_archive_mut() {
                        archive.set_rename(index);
                    }
                    self.rename_focused = true;
                    return iced::widget::operation::focus(iced::widget::Id::new(RENAME_INPUT_ID));
                }
                Task::none()
            }
            Message::RenameInputChanged(value) => {
                self.rename_buffer = value;
                self.rename_focused = true;
                Task::none()
            }
            Message::CommitRename => {
                if self.refuse_if_selected_busy() {
                    return Task::none();
                }
                let new_name = self.rename_buffer.clone();
                // Keep the rename box open so the name can be fixed; storing
                // it would make the saved archive unreadable.
                if let Some(problem) = self
                    .editor
                    .selected_archive()
                    .and_then(|index| self.editor.archives().get(index))
                    .and_then(|archive| {
                        crate::parser::entry_name_problem(&new_name, archive.version)
                    })
                {
                    self.toast = Some(t::toast_rename_rejected(problem));
                    return Task::none();
                }
                // The games look entries up by name, so a second entry with
                // the same name could never be used.
                let selected_entry = self.editor.selected_entry();
                let lower = crate::collections::compact_to_lowercase(&new_name);
                let taken = self
                    .editor
                    .selected_archive()
                    .and_then(|index| self.editor.archives().get(index))
                    .is_some_and(|archive| {
                        archive.entries.iter().enumerate().any(|(index, entry)| {
                            Some(index) != selected_entry && entry.file_name_lower == lower
                        })
                    });
                if taken {
                    self.toast = Some(t::toast_rename_rejected(t::import_skip_duplicate()));
                    return Task::none();
                }
                self.editor.rename_selected(&new_name);
                self.rename_buffer.clear();
                self.rename_focused = false;
                Task::none()
            }
            Message::CancelRename => {
                if let Some(archive) = self.editor.selected_archive_mut() {
                    archive.clear_rename();
                }
                self.rename_buffer.clear();
                self.rename_focused = false;
                Task::none()
            }
            Message::CancelActive => {
                for archive in self.editor.archives_mut() {
                    if archive.progress.in_use() {
                        archive.progress.request_cancel();
                    }
                }
                Task::none()
            }

            Message::SearchChanged(value) => {
                // Update the bound search text immediately so the text_input
                // widget stays in sync with the user's keystrokes. The
                // expensive filter rebuild is deferred to DebounceTick.
                if value != self.search {
                    self.search = value;
                    self.filter_pending = true;
                }
                self.predictions_dismissed = false;
                self.prediction_index = None;
                self.search_focused = true;
                Task::none()
            }
            Message::ClearSearch => {
                self.search.clear();
                self.filter_pending = true;
                self.predictions_dismissed = false;
                self.prediction_index = None;
                self.search_focused = true;
                iced::widget::operation::focus(iced::widget::Id::new(SEARCH_INPUT_ID))
            }
            Message::SearchPredictMove(direction) => {
                if !self.predictions_open() {
                    return Task::none();
                }
                let count =
                    self.search_predictions.len() + usize::from(self.did_you_mean.is_some());
                if count == 0 {
                    return Task::none();
                }
                let current = match self.prediction_index {
                    Some(index) => index as i32,
                    // Down selects the first row, Up selects the last.
                    None => {
                        if direction < 0 {
                            count as i32
                        } else {
                            -1
                        }
                    }
                };
                let next = (current + direction).clamp(0, count as i32 - 1);
                self.prediction_index = Some(next as usize);
                Task::none()
            }
            Message::SearchPredictCommit => {
                if !self.predictions_open() {
                    return Task::none();
                }
                let match_count = self.search_predictions.len();
                let entry_index = match self.prediction_index {
                    Some(index) if index < match_count => Some(self.search_predictions[index].0),
                    Some(_) => self.did_you_mean.as_ref().map(|(entry, _)| *entry),
                    None => {
                        if match_count > 0 {
                            Some(self.search_predictions[0].0)
                        } else {
                            self.did_you_mean.as_ref().map(|(entry, _)| *entry)
                        }
                    }
                };
                match entry_index {
                    Some(entry_index) => self.commit_search_prediction(entry_index),
                    None => Task::none(),
                }
            }
            Message::SearchPredictDismiss => {
                self.predictions_dismissed = true;
                self.prediction_index = None;
                Task::none()
            }
            Message::SearchPredictPick(index) => match self.search_predictions.get(index) {
                Some(&(entry_index, _)) => self.commit_search_prediction(entry_index),
                None => Task::none(),
            },
            Message::SearchPickDidYouMean => match self.did_you_mean.as_ref() {
                Some(&(entry_index, _)) => self.commit_search_prediction(entry_index),
                None => Task::none(),
            },
            Message::UncapturedPress => {
                if self.predictions_open() {
                    self.close_predictions();
                }
                Task::none()
            }
            Message::FocusSearchInput => {
                self.search_focused = true;
                iced::widget::operation::focus(iced::widget::Id::new(SEARCH_INPUT_ID))
            }
            Message::SearchFocusChanged(focused) => {
                self.search_focused = focused;
                self.pending_search_focus = Some(focused);
                self.resolve_shortcut_focus_check()
            }
            Message::RenameFocusChanged(focused) => {
                self.rename_focused = focused;
                self.pending_rename_focus = Some(focused);
                self.resolve_shortcut_focus_check()
            }
            Message::DebounceTick => {
                if self.filter_pending {
                    self.filter_pending = false;
                    return self.run_refresh_filter();
                }
                Task::none()
            }
            Message::RefreshFilter => {
                self.editor.update_filtered_list(&self.search);
                Task::none()
            }

            Message::CopySelectedEntryDetails => {
                let Some((_, inspection)) = self.inspected_entry.as_ref() else {
                    return Task::none();
                };
                let mut lines = Vec::new();
                lines.push(format!("{}: {}", t::inspect_name(), inspection.file_name));
                lines.push(format!(
                    "{}: {}",
                    t::inspect_type(),
                    crate::archive::file_type_display(&inspection.file_type)
                ));
                lines.push(format!(
                    "{}: {}",
                    t::inspect_size(),
                    t::inspect_size_bytes(inspection.size_bytes, inspection.size_sectors)
                ));
                lines.push(format!(
                    "{}: {}",
                    t::inspect_offset(),
                    t::inspect_offset_value(
                        inspection.offset_bytes / 2048,
                        inspection.offset_bytes
                    )
                ));
                lines.push(format!("{}: {}", t::inspect_source(), inspection.source));
                for (key, value) in &inspection.summary {
                    lines.push(format!("{key}: {value}"));
                }
                let text = lines.join("\n");
                self.toast = Some(t::toast_copied_entry_details());
                iced::clipboard::write::<Message>(text)
            }
            Message::CopyLogs => {
                let Some(archive) = self
                    .editor
                    .archives()
                    .get(self.editor.selected_archive().unwrap_or(0))
                else {
                    return Task::none();
                };
                let text = archive.logs.join("\n");
                self.toast = Some(t::toast_copied_logs());
                iced::clipboard::write::<Message>(text)
            }

            Message::EntryClicked(display_row) => {
                if self.predictions_open() {
                    self.close_predictions();
                }
                if let Some(entry_index) = self.display_row_to_entry(display_row) {
                    if let Some(archive_index) = self.editor.selected_archive() {
                        self.start_entry_feedback((archive_index, entry_index));
                        self.start_click_ripple(RippleTarget::Entry {
                            archive_index,
                            entry_index,
                        });
                    }
                    let shift = self.modifiers.shift();
                    let ctrl = self.modifiers.command();
                    self.editor.select_entry(entry_index, shift, ctrl);
                    self.set_active_texture_preview_target(None);
                    self.clear_stale_viewer_load();
                    self.reset_texture_preview_state();
                    let inspection_task = self.refresh_inspection();
                    let preview_task = if shift || ctrl {
                        Task::none()
                    } else {
                        self.refresh_active_preview()
                    };
                    Task::batch(vec![inspection_task, preview_task])
                } else {
                    Task::none()
                }
            }
            Message::EntryDoubleClicked(display_row) => {
                let task = if let Some(entry_index) = self.display_row_to_entry(display_row) {
                    self.editor.set_selected_entry(Some(entry_index));
                    self.editor.select_entry(entry_index, false, false);
                    self.set_active_texture_preview_target(None);
                    self.clear_stale_viewer_load();
                    self.reset_texture_preview_state();
                    if let Some(archive) = self.editor.selected_archive_mut() {
                        archive.set_rename(entry_index);
                        if let Some(entry) = archive.entries.get(entry_index) {
                            self.rename_buffer = entry.file_name.to_string();
                        }
                    }
                    self.rename_focused = true;
                    Task::batch(vec![
                        self.refresh_inspection(),
                        iced::widget::operation::focus(iced::widget::Id::new(RENAME_INPUT_ID)),
                    ])
                } else {
                    Task::none()
                };
                Task::batch(vec![task, Task::none()])
            }
            Message::EntryRightClicked(display_row) => {
                let task = if let Some(entry_index) = self.display_row_to_entry(display_row) {
                    self.editor.select_context_entry(entry_index);
                    self.set_active_texture_preview_target(None);
                    self.clear_stale_viewer_load();
                    self.reset_texture_preview_state();
                    self.context_menu = Some((entry_index, display_row));
                    self.refresh_inspection()
                } else {
                    Task::none()
                };
                Task::batch(vec![task, Task::none()])
            }
            Message::EntryContextAction(action) => {
                self.context_menu = None;
                match action {
                    EntryAction::CopyName => {
                        if let Some(archive_index) = self.editor.selected_archive()
                            && let Some(entry_index) = self.editor.selected_entry()
                            && let Some(archive) = self.editor.archives().get(archive_index)
                            && let Some(entry) = archive.entries.get(entry_index)
                        {
                            let name = entry.file_name.to_string();
                            self.toast = Some(t::toast_copied_name(name.as_str()));
                            return iced::clipboard::write::<Message>(name);
                        }
                        Task::none()
                    }
                    EntryAction::Rename => Task::done(Message::StartRename),
                    EntryAction::Delete => {
                        if self.refuse_if_selected_busy() {
                            return Task::none();
                        }
                        self.editor.delete_selected();
                        Task::batch(vec![self.refresh_inspection(), Task::none()])
                    }
                    EntryAction::Export => {
                        self.last_export_selected_only = true;
                        let dir = self.last_export_directory();
                        self.launch_native_dialog(
                            dialogs::save_folder(dir),
                            Message::ExportFolderResult,
                        )
                    }
                    EntryAction::ViewTextures => self.load_selected_texture(),
                    EntryAction::ExportEmbeddedTextures => {
                        let Some(archive_index) = self.editor.selected_archive() else {
                            return Task::none();
                        };
                        let Some(entry_index) = self.editor.selected_entry() else {
                            return Task::none();
                        };
                        let (nif_basename, archive_path) = {
                            let Some(archive) = self.editor.archives().get(archive_index) else {
                                return Task::none();
                            };
                            let Some(entry) = archive.entries.get(entry_index) else {
                                return Task::none();
                            };
                            let stem = std::path::Path::new(&entry.file_name)
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .map(|s| s.to_string());
                            let stem = match stem {
                                Some(s) => s,
                                None => {
                                    self.toast =
                                        Some(t::toast_basename_unknown(entry.file_name.as_str()));
                                    return Task::none();
                                }
                            };
                            (stem, archive.path.clone())
                        };
                        let _ = archive_path;
                        Task::done(Message::ExportEmbeddedTexturesRequest {
                            entry_index,
                            nif_basename,
                        })
                    }
                    EntryAction::ViewIfpAnimation => {
                        let Some(ifp_entry) = self.editor.selected_entry() else {
                            return Task::none();
                        };
                        self.load_ifp_animation(ifp_entry)
                    }
                    EntryAction::Render => {
                        dev_logger::breadcrumb("user: open in 3D viewer (in-app)");
                        self.load_selected_model(InspectorTab::Model3D)
                    }
                    EntryAction::RenderExternal => {
                        dev_logger::breadcrumb("user: open in external viewer (PLY)");
                        let Some(archive_index) = self.editor.selected_archive() else {
                            return Task::none();
                        };
                        let Some(entry_index) = self.editor.selected_entry() else {
                            return Task::none();
                        };
                        let (entry, archive_name, archive_path, source_mmap, name) = {
                            let Some(archive) = self.editor.archives().get(archive_index) else {
                                return Task::none();
                            };
                            let Some(entry) = archive.entries.get(entry_index) else {
                                return Task::none();
                            };
                            (
                                entry.clone(),
                                archive.file_name.clone(),
                                archive.path.clone(),
                                archive.source_mmap.clone(),
                                entry.file_name.to_string(),
                            )
                        };
                        let game_root = archive_path
                            .as_deref()
                            .and_then(|p| self.config.game_root_for(p));
                        let cached_ide_map = game_root
                            .as_ref()
                            .and_then(|root| self.ide_maps.get(root).cloned());

                        if let Some(archive) = self.editor.archives_mut().get_mut(archive_index) {
                            archive.add_log(t::log_external_viewer(name.as_str()));
                        }

                        Task::perform(
                            async move {
                                tokio::task::spawn_blocking(move || {
                                    let bytes = match crate::parser::read_entry_bytes_with_source(
                                        &entry,
                                        archive_path.as_deref(),
                                        source_mmap.as_deref(),
                                    ) {
                                        Ok(bytes) => bytes,
                                        Err(error) => {
                                            return (
                                                ViewerEvent::Failed {
                                                    reason: t::toast_read_failed(
                                                        name.as_str(),
                                                        error.to_string(),
                                                    ),
                                                },
                                                None,
                                            );
                                        }
                                    };
                                    let lower = name.to_ascii_lowercase();
                                    if lower.ends_with(".dff") {
                                        (viewer3d::open_dff_external_viewer(&bytes, &name), None)
                                    } else if lower.ends_with(".col") {
                                        (viewer3d::open_col_external_viewer(&bytes, &name), None)
                                    } else {
                                        viewer3d::open_nif_external_viewer_with_ide_map(
                                            &bytes,
                                            &name,
                                            game_root.as_deref(),
                                            cached_ide_map.as_deref(),
                                        )
                                    }
                                })
                                .await
                                .unwrap_or_else(|err| {
                                    (
                                        ViewerEvent::Failed {
                                            reason: format!("viewer panicked: {err}"),
                                        },
                                        None,
                                    )
                                })
                            },
                            move |(event, built_ide_map)| Message::ExternalViewerFinished {
                                archive_index,
                                archive_name: archive_name.clone(),
                                event,
                                built_ide_map,
                            },
                        )
                    }
                }
            }

            Message::ExternalViewerFinished {
                archive_index,
                archive_name,
                event,
                built_ide_map,
            } => {
                if let Some((root, map)) = built_ide_map {
                    self.ide_maps.entry(root).or_insert(map);
                }
                let target_archive = self
                    .editor
                    .archives_mut()
                    .get_mut(archive_index)
                    .filter(|archive| archive.file_name == archive_name);
                match event {
                    ViewerEvent::Opened { name } => {
                        if let Some(archive) = target_archive {
                            archive.add_log(t::log_viewer_opened(name.as_str()));
                        }
                    }
                    ViewerEvent::Failed { reason } => {
                        self.toast = Some(reason.clone());
                        if let Some(archive) = target_archive {
                            archive.add_log(t::log_viewer_failed(reason.as_str()));
                        }
                    }
                }
                Task::none()
            }

            Message::ShowAbout => {
                self.show_about = true;
                Task::none()
            }
            Message::HideAbout => {
                self.show_about = false;
                Task::none()
            }
            Message::ShowWelcome => {
                self.show_welcome = true;
                Task::none()
            }
            Message::HideWelcome => {
                self.show_welcome = false;
                if self.welcome_persist {
                    self.config.first_run_complete = true;
                }
                self.save_config();
                Task::none()
            }
            Message::ToggleWelcomePersist(val) => {
                self.welcome_persist = val;
                Task::none()
            }
            Message::ToggleUpdateDisabled(val) => {
                self.config.update_check_enabled = !val;
                self.save_config();
                Task::none()
            }
            Message::ToggleUpdateNotifyDisabled(val) => {
                self.config.update_notify_disabled = val;
                self.save_config();
                Task::none()
            }
            Message::ShowUnsupported(path) => {
                self.show_unsupported = Some(path);
                Task::none()
            }
            Message::HideUnsupported => {
                self.show_unsupported = None;
                Task::none()
            }
            Message::VisitRepository => {
                App::visit_repository();
                Task::none()
            }
            Message::OpenReleases => {
                let url = match &self.update_state {
                    UpdateState::Available { url, .. } => url.as_str(),
                    _ => "https://github.com/CloudyTabzy/IMGEditor-Plus/releases",
                };
                let _ = webbrowser::open(url);
                Task::none()
            }
            Message::HideUpdateStatus => {
                self.show_update_status = None;
                Task::none()
            }

            Message::CheckUpdatesManual => {
                self.update_check_manual = true;
                self.update_state = UpdateState::Checking;
                let repo = UPDATER_REPO.to_string();
                let current = env!("CARGO_PKG_VERSION").to_string();
                Task::perform(
                    check_updates_future(repo, current),
                    Message::UpdateResultReceived,
                )
            }
            Message::UpdateResultReceived(result) => {
                let was_manual = self.update_check_manual;
                self.update_check_manual = false;
                let suppressed = !was_manual && self.config.update_notify_disabled;
                match result {
                    UpdateResult::Available { version, url } => {
                        self.update_state = UpdateState::Available {
                            version: version.clone(),
                            url,
                        };
                        if !suppressed {
                            self.show_update_status =
                                Some(t::update_available(version.to_string()));
                        }
                    }
                    UpdateResult::UpToDate => {
                        self.update_state = UpdateState::UpToDate;
                        if !suppressed {
                            self.show_update_status = Some(t::update_latest());
                        }
                    }
                    UpdateResult::Error(err) => {
                        self.update_state = UpdateState::Error(err.clone());
                        if !suppressed {
                            self.show_update_status = Some(t::update_failed(err.to_string()));
                        }
                    }
                }
                Task::none()
            }

            Message::SetLanguage(setting) => {
                self.config.language = setting;
                crate::i18n::set_language(setting.resolve());
                // Rebuild the list so the Type header picks up the new language.
                self.filter_pending = true;
                self.save_config();
                Task::none()
            }
            Message::SetTheme(theme) => {
                self.config.theme = theme;
                self.save_config();
                Task::none()
            }
            Message::ToastTimeout => {
                self.toast = None;
                Task::none()
            }
            Message::TickProgress => {
                // Animate the progress bar smoothly towards the current value.
                // The baseline must fall back to the current value when no
                // animation is registered (get() reads 0.0 and finished
                // animations are reaped): comparing against 0 re-armed a
                // 0 -> current fill every tick, glitching the bar.
                if let Some(archive_idx) = self.editor.selected_archive() {
                    let current_progress =
                        self.editor.archives()[archive_idx].progress.percentage();
                    let visual = self.animator.get_or(ANIM_PROGRESS, current_progress);
                    if (visual - current_progress).abs() > 0.005 {
                        self.animator.animate_from_current(
                            ANIM_PROGRESS,
                            current_progress,
                            Duration::from_millis(200),
                            crate::ui::easing::Easing::CubicOut,
                        );
                    }
                }
                // Toast pulse: a finite random number (3–6) of smooth
                // green → neutral → green cycles, then settle.
                let toast_active = self.toast.is_some();
                if toast_active && self.toast_pulses_remaining == 0 {
                    // Toast just appeared: start N random pulses (3–6).
                    let seed = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos();
                    let count = 3 + (seed % 4) as u32;
                    self.toast_pulses_remaining = count;
                    self.toast_pulse_target = 1.0;
                    self.animator.animate_from_current(
                        ANIM_TOAST_OPACITY,
                        self.toast_pulse_target,
                        Duration::from_millis(300),
                        crate::ui::easing::Easing::CubicOut,
                    );
                } else if toast_active && self.toast_pulses_remaining > 0 {
                    // A pulse finished: chain to the next if more remain.
                    if !self.animator.is_running(ANIM_TOAST_OPACITY) {
                        self.toast_pulses_remaining -= 1;
                        if self.toast_pulses_remaining > 0 {
                            // Toggle target: 1.0 → 0.0 → 1.0 → 0.0 → ...
                            self.toast_pulse_target = if self.toast_pulse_target > 0.5 {
                                0.0
                            } else {
                                1.0
                            };
                            self.animator.animate(
                                ANIM_TOAST_OPACITY,
                                self.animator.get(ANIM_TOAST_OPACITY),
                                self.toast_pulse_target,
                                Duration::from_millis(300),
                                crate::ui::easing::Easing::CubicOut,
                            );
                        } else {
                            // Final pulse: settle on green.
                            self.toast_pulse_target = 1.0;
                            self.animator.animate(
                                ANIM_TOAST_OPACITY,
                                self.animator.get(ANIM_TOAST_OPACITY),
                                1.0,
                                Duration::from_millis(300),
                                crate::ui::easing::Easing::CubicOut,
                            );
                        }
                    }
                } else if !toast_active && self.toast_pulses_remaining > 0 {
                    // Toast was cleared mid-pulse: fade back immediately.
                    self.toast_pulses_remaining = 0;
                    self.toast_pulse_target = 0.0;
                    self.animator.animate_from_current(
                        ANIM_TOAST_OPACITY,
                        0.0,
                        Duration::from_millis(200),
                        crate::ui::easing::Easing::CubicOut,
                    );
                }
                // Reap finished animations to keep the animator lean.
                self.animator.reap_finished();
                self.prepare_interaction_animation();
                Task::none()
            }
            Message::AnimationTick(now) => {
                let mut autoscroll_task = Task::none();
                if let Some(prev) = self.prev_tick {
                    // A window can be suspended or the subscription can be
                    // restarted after a long idle period. Cap one frame so a
                    // short interaction remains visible instead of completing
                    // instantly after resume.
                    let dt = now
                        .saturating_duration_since(prev)
                        .min(Duration::from_millis(50));
                    self.animator.update(dt);
                    if self.viewer_load.is_some()
                        || self
                            .agr_playback
                            .as_ref()
                            .is_some_and(|playback| playback.pending)
                    {
                        self.viewer_load_phase =
                            (self.viewer_load_phase + dt.as_secs_f32() * 0.72).fract();
                    }
                    if self
                        .compare_state
                        .as_ref()
                        .is_some_and(|state| state.report.is_none())
                    {
                        self.compare_phase = (self.compare_phase + dt.as_secs_f32() * 0.8).fract();
                    }
                    if self.has_active_progress() {
                        self.shimmer_phase = (self.shimmer_phase + dt.as_secs_f32() * 0.9).fract();
                    }
                    if self.editor.archives().is_empty() && self.config.motion_enabled {
                        // Slow idle clock for the empty-state hero (~6.7 s
                        // drift cycle).
                        self.empty_state_phase =
                            (self.empty_state_phase + dt.as_secs_f32() * 0.15).fract();
                    }
                    autoscroll_task = self.advance_autoscroll_momentum(dt);
                }
                self.prev_tick = Some(now);

                self.clear_stale_viewer_load();

                if !self.animator.is_running(ANIM_ENTRY_FEEDBACK) {
                    self.entry_feedback_target = None;
                }
                if !self.animator.is_running(ANIM_ARCHIVE_TAB_FEEDBACK) {
                    self.archive_tab_feedback_target = None;
                }
                if !self.animator.is_running(ANIM_INSPECTOR_TAB_FEEDBACK) {
                    self.inspector_tab_feedback_target = None;
                }
                if !self.animator.is_running(ANIM_CLICK_RIPPLE) {
                    self.ripple = None;
                }

                // Auto-dismiss toasts after their duration elapses so the
                // green status pulse does not appear to stay on
                // indefinitely. The default is snappy; notices that need
                // read time opt into a longer duration.
                if self.toast.is_some() {
                    match self.toast_start {
                        None => self.toast_start = Some(now),
                        Some(start) => {
                            if now.duration_since(start) >= self.toast_dismiss_after {
                                self.toast = None;
                                self.toast_start = None;
                                self.toast_dismiss_after = Duration::from_millis(2500);
                                self.toast_extended_duration = false;
                            }
                        }
                    }
                } else {
                    self.toast_start = None;
                }

                // Floating toast snackbar reveal: slide+fade in when the
                // toast text changes, fade out once the toast clears.
                if let Some(current) = self.toast.clone() {
                    let is_new = self.toast_reveal_text.as_ref() != Some(&current);
                    if is_new {
                        self.toast_reveal_text = Some(current);
                        // A fresh toast resets to the snappy dismissal
                        // unless the setter opted into a long notice.
                        self.toast_dismiss_after = if self.toast_extended_duration {
                            Duration::from_millis(6500)
                        } else {
                            Duration::from_millis(2500)
                        };
                        self.toast_extended_duration = false;
                    }
                    if is_new || self.toast_reveal_fading {
                        self.toast_reveal_fading = false;
                        if self.config.motion_enabled {
                            self.animator.animate(
                                ANIM_TOAST_REVEAL,
                                self.animator.get_or(ANIM_TOAST_REVEAL, 0.0),
                                1.0,
                                Duration::from_millis(220),
                                crate::ui::easing::Easing::CubicOut,
                            );
                        }
                    }
                } else if self.toast_reveal_text.is_some() {
                    if !self.config.motion_enabled {
                        self.toast_reveal_text = None;
                        self.toast_reveal_fading = false;
                        self.animator.cancel(ANIM_TOAST_REVEAL);
                    } else if !self.toast_reveal_fading {
                        self.toast_reveal_fading = true;
                        self.animator.animate(
                            ANIM_TOAST_REVEAL,
                            self.animator.get_or(ANIM_TOAST_REVEAL, 1.0),
                            0.0,
                            Duration::from_millis(220),
                            crate::ui::easing::Easing::CubicOut,
                        );
                    } else if !self.animator.is_running(ANIM_TOAST_REVEAL) {
                        self.toast_reveal_text = None;
                        self.toast_reveal_fading = false;
                    }
                }

                self.prepare_interaction_animation();

                autoscroll_task
            }
            Message::AnimationFrame(now) => self.on_animation_frame(now),
            Message::AnimationDemoStart => self.start_animation_demo(),
            Message::PickAgrFile => {
                let dir = self.default_agr_directory();
                self.launch_native_dialog(dialogs::open_agr_file(dir), Message::AgrFileChosen)
            }
            Message::AgrFileChosen(Some(path)) => self.load_loose_agr(path),
            Message::AgrFileChosen(None) => Task::none(),
            Message::AnimationDemoExit => {
                self.viewer3d_handle.clear();
                self.agr_playback = None;
                self.selected_inspector_tab = InspectorTab::Model3D;
                self.toast = Some(t::toast_demo_closed());
                Task::none()
            }
            Message::AnimationSelectIfp(ifp_entry_index) => {
                self.load_ifp_animation(ifp_entry_index)
            }
            Message::AnimationSelectClip(id) => {
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.select_clip(id, Instant::now()));
                let name = self
                    .viewer3d_handle
                    .animation_session(|session| session.clip_name().map(str::to_string))
                    .flatten();
                if let Some(playback) = &mut self.agr_playback {
                    playback.last_clip_name = name;
                }
                Task::none()
            }
            Message::AnimationSelectModel(model_entry) => {
                let Some(playback) = self.agr_playback.clone() else {
                    return Task::none();
                };
                let Some(archive) = self.editor.archives().get(playback.archive_index) else {
                    self.agr_playback = None;
                    return Task::none();
                };
                if archive.generation() != playback.archive_generation
                    || archive.file_name != playback.archive_name
                    || model_entry == playback.model_entry
                    || archive.entries.get(model_entry).is_none()
                {
                    return Task::none();
                }
                let last_clip_name = self
                    .viewer3d_handle
                    .animation_session(|session| session.clip_name().map(str::to_string))
                    .flatten()
                    .or_else(|| playback.last_clip_name.clone());
                self.agr_serial += 1;
                if let Some(playback) = &mut self.agr_playback {
                    playback.model_entry = model_entry;
                    playback.last_clip_name = last_clip_name;
                }
                Task::done(Message::ViewerAgrLoadRequest {
                    archive_index: playback.archive_index,
                    agr_entry: playback.agr_entry,
                    agr_path: playback.agr_path,
                    model_entry,
                    hxd_record: playback.hxd_record,
                    hxd_source: playback.hxd_source,
                    serial: self.agr_serial,
                })
            }
            Message::AnimationTogglePlay => {
                let now = Instant::now();
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.toggle_play_pause(now));
                Task::none()
            }
            Message::AnimationStop => {
                let now = Instant::now();
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.stop(now));
                Task::none()
            }
            Message::AnimationSeek(time) => {
                let now = Instant::now();
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.seek(now, time));
                Task::none()
            }
            Message::AnimationStep(direction) => {
                let now = Instant::now();
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.step(now, direction));
                Task::none()
            }
            Message::AnimationJumpToStart => {
                let now = Instant::now();
                self.viewer3d_handle.with_animation_session_mut(|session| {
                    let start = session.transport.range().0;
                    session.seek(now, start);
                });
                Task::none()
            }
            Message::AnimationJumpToEnd => {
                let now = Instant::now();
                self.viewer3d_handle.with_animation_session_mut(|session| {
                    let end = session.transport.range().1;
                    session.seek(now, end);
                });
                Task::none()
            }
            Message::AnimationScrubStart(time) => {
                let now = Instant::now();
                self.viewer3d_handle.with_animation_session_mut(|session| {
                    session.begin_scrub(now);
                    session.scrub_to(time);
                });
                Task::none()
            }
            Message::AnimationScrubTo(time) => {
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.scrub_to(time));
                Task::none()
            }
            Message::AnimationScrubCancel => {
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.cancel_scrub());
                Task::none()
            }
            Message::AnimationScrubEnd => {
                let now = Instant::now();
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.end_scrub(now));
                Task::none()
            }
            Message::AnimationSetSpeed(speed) => {
                let now = Instant::now();
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.set_speed(now, speed));
                Task::none()
            }
            Message::AnimationSetLoop(mode) => {
                let now = Instant::now();
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.set_loop_mode(now, mode));
                Task::none()
            }
            Message::AnimationSetRootPolicy(policy) => {
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.set_root_policy(policy));
                Task::none()
            }
            Message::AnimationToggleFollowRoot(value) => {
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.panel.follow_root = value);
                Task::none()
            }
            Message::AnimationToggleSkeleton(value) => {
                self.viewer3d_handle.with_animation_session_mut(|session| {
                    session.panel.show_skeleton = value;
                });
                Task::none()
            }
            Message::AnimationToggleGroundClip(value) => {
                self.viewer3d_handle.with_animation_session_mut(|session| {
                    session.panel.ground_clip = value;
                    session.evaluate();
                });
                Task::none()
            }
            Message::AnimationRangeDragStart(time) => {
                let now = Instant::now();
                self.viewer3d_handle.with_animation_session_mut(|session| {
                    let end = session.transport.range().1;
                    let start = time.clamp(0.0, (end - 1e-3).max(0.0));
                    session.set_range(now, start, end);
                });
                Task::none()
            }
            Message::AnimationRangeDragEnd(time) => {
                let now = Instant::now();
                self.viewer3d_handle.with_animation_session_mut(|session| {
                    let start = session.transport.range().0;
                    let end = time.max(start + 1e-3);
                    session.set_range(now, start, end);
                });
                Task::none()
            }
            Message::AnimationFrameRest => {
                self.viewer3d_handle.frame_animation_rest();
                Task::none()
            }
            Message::AnimationFramePose => {
                self.viewer3d_handle.frame_animation_current();
                Task::none()
            }
            Message::AnimationFrameMotion => {
                self.viewer3d_handle.frame_animation_motion();
                Task::none()
            }
            Message::AnimationToggleMotionPath(value) => {
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.panel.show_motion_path = value);
                Task::none()
            }
            Message::AnimationToggleCrossfade(value) => {
                self.viewer3d_handle
                    .with_animation_session_mut(|session| session.panel.crossfade = value);
                Task::none()
            }
            Message::PaneResized(event) => {
                self.panes.resize(event.split, event.ratio);
                Task::none()
            }
            Message::ScrollOffsetChanged {
                y,
                max_y,
                viewport_height,
            } => {
                self.entry_table_max_scroll_y = max_y.max(0.0);
                if viewport_height.is_finite() && viewport_height > 0.0 {
                    self.entry_table_viewport_height = viewport_height;
                }
                self.entry_table_viewport_known = true;
                self.scroll_y = y.clamp(0.0, self.entry_table_max_scroll_y);
                Task::none()
            }
            Message::HideContextMenu => {
                self.context_menu = None;
                Task::none()
            }
            Message::ModifiersChanged(mods) => {
                self.modifiers = mods;
                Task::none()
            }
            Message::PointerMoved(position) => {
                self.last_pointer_position = Some(position);
                self.update_autoscroll_momentum(position);
                Task::none()
            }
            Message::EntryTableHoverChanged(hovered) => {
                self.entry_table_hovered = hovered;
                Task::none()
            }
            Message::AutoScrollStarted => {
                if self.autoscroll {
                    self.end_autoscroll();
                    return Task::none();
                }

                // Middle-clicking while the context menu is open only dismisses it.
                if self.context_menu.take().is_some() {
                    return Task::none();
                }

                let has_entries = self
                    .editor
                    .selected_archive()
                    .and_then(|index| self.editor.archives().get(index))
                    .is_some_and(|archive| !archive.selected_indices.is_empty());
                if !self.entry_table_hovered || !has_entries {
                    return Task::none();
                }

                self.autoscroll = true;
                self.autoscroll_momentum.begin(self.last_pointer_position);
                if !self.autoscroll_notice_shown {
                    self.autoscroll_notice_shown = true;
                    self.toast = Some(t::toast_autoscroll());
                    self.toast_extended_duration = true;
                }
                Task::none()
            }
            Message::AutoScrollEnded => {
                self.end_autoscroll();
                Task::none()
            }
            Message::AutoScrollEscape => {
                if self.predictions_open() {
                    self.predictions_dismissed = true;
                    self.prediction_index = None;
                }
                self.end_autoscroll();
                Task::none()
            }
            Message::OpenLastExportFolder => {
                if let Some(index) = self.editor.selected_archive()
                    && let Some(archive) = self.editor.archives().get(index)
                    && let Some(folder) = archive.last_export_folder.clone()
                {
                    open_export_folder(&folder);
                }
                Task::none()
            }
            Message::SortBy(column) => {
                let updated_chain = if let Some(archive) = self.editor.selected_archive_mut() {
                    let unique_types = archive
                        .unique_file_types(self.config.literal_file_types)
                        .to_vec();
                    match column {
                        SortColumn::Name => {
                            if archive.sort.column == SortColumn::Name {
                                archive.sort.direction = match archive.sort.direction {
                                    SortDirection::Ascending => SortDirection::Descending,
                                    SortDirection::Descending => SortDirection::Ascending,
                                };
                            } else {
                                archive.sort.column = SortColumn::Name;
                                archive.sort.direction = SortDirection::Ascending;
                            }
                        }
                        SortColumn::Type => {
                            if archive.sort.column == SortColumn::Type {
                                let count = unique_types.len().max(1);
                                archive.sort.type_index = (archive.sort.type_index + 1) % count;
                            } else {
                                archive.sort.column = SortColumn::Type;
                                archive.sort.type_index = 0;
                                archive.sort.direction = SortDirection::Ascending;
                            }
                        }
                        SortColumn::Size => {
                            if archive.sort.column == SortColumn::Size {
                                archive.sort.direction = match archive.sort.direction {
                                    SortDirection::Ascending => SortDirection::Descending,
                                    SortDirection::Descending => SortDirection::Ascending,
                                };
                            } else {
                                archive.sort.column = SortColumn::Size;
                                archive.sort.direction = SortDirection::Descending;
                            }
                        }
                    }

                    archive.sort_chain = match archive.sort.column {
                        SortColumn::Name => SortChain::new([SortPriority::new(
                            SortKey::Name,
                            archive.sort.direction,
                        )]),
                        SortColumn::Type => SortChain::new([
                            SortPriority::new(SortKey::Type, SortDirection::Ascending),
                            SortPriority::new(SortKey::Name, SortDirection::Ascending),
                        ]),
                        SortColumn::Size => SortChain::new([SortPriority::new(
                            SortKey::Size,
                            archive.sort.direction,
                        )]),
                    };
                    archive.sync_sort_state_from_chain();
                    let filter = self.search.clone();
                    archive.update_selected_list(&filter, self.config.literal_file_types);
                    Some(archive.sort_chain.clone())
                } else {
                    None
                };

                if let Some(updated_chain) = updated_chain {
                    // Promote the current chain to the global default
                    // so the next archive opened inherits this sort.
                    // Cheap, since the chain is at most 10 priorities.
                    self.config.default_sort_chain = updated_chain.clone();
                    self.editor.set_default_sort_chain(updated_chain);
                    self.save_config();
                }
                Task::none()
            }

            Message::OpenValidatorPopup => self.open_validator_popup(),
            Message::TargetProbed {
                archive_index,
                hint,
            } => {
                if let Some(archive) = self.editor.archives_mut().get_mut(archive_index) {
                    archive.target_hint = hint;
                }
                Task::none()
            }
            Message::CloseValidatorPopup => {
                self.validator_popup_open = false;
                Task::none()
            }
            Message::SetCompatHighlight(enabled) => {
                self.compat_highlight_enabled = enabled;
                Task::none()
            }
            Message::TabResizeStarted => {
                self.tab_resize_drag = Some(f32::NAN);
                Task::none()
            }
            Message::TabResizeMoved(x) => {
                if let Some(last) = self.tab_resize_drag
                    && last.is_finite()
                {
                    self.archive_tab_width =
                        crate::config::clamp_archive_tab_width(self.archive_tab_width + (x - last));
                }
                self.tab_resize_drag = Some(x);
                Task::none()
            }
            Message::TabResizeEnded => {
                if self.tab_resize_drag.take().is_some() {
                    self.config.archive_tab_width = self.archive_tab_width;
                    self.save_config();
                }
                Task::none()
            }
            Message::ValidateArchiveFor(target_id) => {
                let Some(archive_index) = self.editor.selected_archive() else {
                    self.toast = Some(t::toast_open_archive_to_validate());
                    return Task::none();
                };
                let Some(target) = self.claim_archive_task(archive_index, TaskKind::Reads) else {
                    self.toast = Some(t::toast_task_running());
                    return Task::none();
                };
                // Picking a game both selects and persists the archive's
                // target, then runs the validation against it.
                let mut archive_path = None;
                if let Some(archive) = self.editor.archives_mut().get_mut(archive_index) {
                    archive.target_game = Some(target_id);
                    archive_path = archive.path.clone();
                }
                if let Some(path) = archive_path {
                    self.config.set_archive_target(&path, target_id);
                    self.save_config();
                }
                // The popup is a picker: running closes it so the user
                // sees the highlighted rows underneath.
                self.validator_popup_open = false;
                // The snapshot shares the archive's ProgressInfo (Arc), so
                // the toolbar progress bar and its cancel button drive the
                // background scan.
                let snapshot = self.editor.archives()[archive_index].clone();
                let progress_guard = snapshot.progress.clone();
                let generation = snapshot.generation();
                Task::perform(
                    async move {
                        let _guard = FinishProgressOnDrop(progress_guard);
                        tokio::task::spawn_blocking(move || {
                            crate::compat::scan::validate_open_archive(
                                &snapshot,
                                &crate::compat::scan::ScanOptions {
                                    decode_pixels: false,
                                    target: Some(target_id),
                                },
                            )
                        })
                        .await
                        .unwrap_or_else(|err| Err(anyhow::anyhow!("task panicked: {err}")))
                    },
                    move |result| Message::CompatibilityValidated {
                        target,
                        generation,
                        result: result.map_err(|err| format!("{err}")),
                    },
                )
            }
            Message::CompatibilityValidated {
                target: archive_target,
                generation,
                result,
            } => {
                match result {
                    Ok(report) => {
                        let Some(archive_index) = self.resolve_archive_target(&archive_target)
                        else {
                            self.toast = Some(t::toast_validated_archive_closed());
                            return Task::none();
                        };
                        let archive = &mut self.editor.archives_mut()[archive_index];
                        if archive.generation() != generation {
                            // Row verdicts are keyed by entry index; a scan of
                            // entries that changed since would mark wrong rows.
                            if self
                                .pending_save
                                .as_ref()
                                .is_some_and(|pending| pending.target == archive_target)
                            {
                                self.pending_save = None;
                                self.close_after_save = None;
                            }
                            self.toast = Some(t::toast_archive_changed_discarded());
                            return Task::none();
                        }
                        let errors = report.error_count();
                        let warnings = report.warning_count();
                        let target = report.target.unwrap_or("gta3");
                        let display = crate::compat::games::profile_by_id(target)
                            .map(|game| game.display)
                            .unwrap_or(target);
                        let verdict_summary = report
                            .verdicts
                            .get(target)
                            .map(crate::compat::games::Verdict::counts_summary)
                            .unwrap_or_else(t::validator_no_textures);
                        let summary = t::validation_summary(
                            report.txd_entries,
                            report.textures,
                            display,
                            verdict_summary,
                            errors,
                            warnings,
                        );
                        archive.add_log(t::log_compat_check(summary.as_str()));
                        for (code, count) in &report.anomaly_counts {
                            let example = report
                                .anomaly_examples
                                .get(code)
                                .and_then(|examples| examples.first())
                                .cloned()
                                .unwrap_or_default();
                            archive.add_log(format!(
                                "  {}",
                                t::save_check_anomaly(code.to_string(), count.to_string(), example,)
                            ));
                        }
                        archive.compat_report = Some(report);
                        // The summary is long; keep it readable (6.5 s
                        // instead of the snappy default).
                        self.toast_extended_duration = true;
                        self.toast = Some(if errors == 0 && warnings == 0 {
                            t::toast_no_compat_issues(summary)
                        } else {
                            summary
                        });

                        // A save may be waiting on this report: review it
                        // or continue silently.
                        if let Some(pending) = self.pending_save.take() {
                            if pending.target != archive_target || pending.issue.is_some() {
                                self.pending_save = Some(pending);
                            } else {
                                let issue =
                                    self.editor
                                        .archives()
                                        .get(archive_index)
                                        .and_then(|archive| {
                                            archive.compat_report.as_ref().map(|report| {
                                                crate::compat::save::evaluate_save(report, archive)
                                            })
                                        });
                                match issue {
                                    Some(issue) if issue.needs_review() => {
                                        let fix = issue.has_fixable();
                                        self.pending_save = Some(PendingSave {
                                            issue: Some(issue),
                                            fix,
                                            ..pending
                                        });
                                        self.toast = None;
                                        return Task::none();
                                    }
                                    _ => {
                                        let archive = self.editor.archives()[archive_index].clone();
                                        return self.run_save(
                                            archive_index,
                                            archive,
                                            pending.path,
                                            pending.version,
                                            pending.remove_existing,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        // A save waiting on this check cannot go ahead; drop
                        // it rather than leave an invisible dialog blocking
                        // shortcuts (and a later validation resuming it).
                        if self.pending_save.as_ref().is_some_and(|pending| {
                            pending.target == archive_target && pending.issue.is_none()
                        }) {
                            self.pending_save = None;
                            self.close_after_save = None;
                        }
                        if err.contains("cancelled") {
                            self.toast = Some(t::toast_validation_cancelled());
                        } else {
                            self.toast_extended_duration = true;
                            self.toast = Some(t::toast_validation_failed(err.to_string()));
                        }
                    }
                }
                Task::none()
            }

            Message::FilesDropped(path) => {
                self.pending_drop_paths.push(path);
                if !self.drop_flush_scheduled {
                    self.drop_flush_scheduled = true;
                    return Task::done(Message::FlushDroppedFiles);
                }
                Task::none()
            }
            Message::FlushDroppedFiles => self.flush_dropped_files(),

            Message::TextureDecodeRequested => {
                let Some(entry_index) = self.editor.selected_entry() else {
                    return Task::none();
                };
                // Cache miss or first request: decode in the background.
                self.selected_texture = 0;
                self.show_texture_uv = false;
                self.decode_texture_entry(entry_index)
            }

            Message::TextureDecoded {
                archive_index,
                index,
                result,
            } => {
                let is_active = self.selected_entry_key() == Some((archive_index, index));
                match result {
                    Ok(textures) => {
                        if let Some(archive) = self.editor.archives_mut().get_mut(archive_index) {
                            // The decode task already published via its
                            // placeholder guard; re-insert only if the entry
                            // was evicted between publish and completion.
                            if !archive.texture_cache.contains_key(&index) {
                                archive.texture_cache.insert(index, Arc::clone(&textures));
                            }
                            let count = textures.len();
                            let retained = archive.texture_cache.contains_key(&index);
                            archive.add_log(t::log_decoded(count));
                            if is_active {
                                self.toast = Some(if retained {
                                    t::toast_decoded(count)
                                } else {
                                    t::toast_decoded_not_retained(count)
                                });
                            }
                        }
                    }
                    Err(err) => {
                        if is_active {
                            self.toast = Some(err);
                        }
                    }
                }
                Task::none()
            }

            Message::TextureSelect(index) => {
                self.selected_texture = index;
                Task::none()
            }

            Message::TextureExport => {
                let dir = self.last_export_directory();
                self.launch_native_dialog(
                    dialogs::save_folder(dir),
                    Message::TextureExportFolderResult,
                )
            }

            Message::TextureExportFolderResult(Some(folder)) => {
                let Some(archive_index) = self.editor.selected_archive() else {
                    return Task::none();
                };
                let Some(selected_entry) = self.editor.selected_entry() else {
                    return Task::none();
                };
                // Export whichever entry the tab is showing, including the
                // model picked while an AGR re-plays.
                let entry_index = self
                    .agr_texture_follow(archive_index, selected_entry)
                    .unwrap_or(selected_entry);
                let textures = self
                    .editor
                    .archives()
                    .get(archive_index)
                    .and_then(|a| a.texture_cache.get(&entry_index));
                let Some(textures) = textures else {
                    self.toast = Some(t::toast_no_decoded_textures());
                    return Task::none();
                };

                let folder = folder.clone();
                let count = textures.len();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || -> Result<(), String> {
                            for tex in textures.iter() {
                                let safe_name: String = tex
                                    .name
                                    .chars()
                                    .map(|c| {
                                        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                                            c
                                        } else {
                                            '_'
                                        }
                                    })
                                    .collect();
                                let path = folder.join(format!("{}.tga", safe_name));
                                let mut tga = Vec::with_capacity(18 + tex.rgba.len());
                                tga.push(0);
                                tga.push(0);
                                tga.push(2);
                                tga.extend_from_slice(&[0, 0, 0, 0, 0]);
                                tga.extend_from_slice(&[0, 0]);
                                tga.extend_from_slice(&[0, 0]);
                                tga.extend_from_slice(&(tex.width as u16).to_le_bytes());
                                tga.extend_from_slice(&(tex.height as u16).to_le_bytes());
                                tga.push(32);
                                tga.push(0x20);
                                for chunk in tex.rgba.chunks_exact(4) {
                                    tga.push(chunk[2]);
                                    tga.push(chunk[1]);
                                    tga.push(chunk[0]);
                                    tga.push(chunk[3]);
                                }
                                std::fs::write(&path, tga).map_err(|e| {
                                    t::error_write_file(path.display().to_string(), e.to_string())
                                })?;
                            }
                            Ok(())
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("task panicked: {e}")))
                    },
                    move |result| {
                        Message::ShowToast(match result {
                            Ok(()) => t::toast_textures_exported(count),
                            Err(error) => t::toast_textures_export_failed(error),
                        })
                    },
                )
            }

            Message::TextureExportFolderResult(None) => Task::none(),

            Message::TextureUvToggled(show) => {
                self.show_texture_uv = show;
                Task::none()
            }

            Message::ViewTextureGridToggled(show) => {
                self.show_texture_grid = show;
                self.config.show_texture_grid = show;
                self.save_config();
                Task::none()
            }

            Message::ViewTextureGridSize(divisions) => {
                self.texture_grid_divisions = divisions;
                self.config.texture_grid_divisions = divisions;
                self.save_config();
                Task::none()
            }

            Message::SetNavigationGizmoVisible(show) => {
                self.config.show_navigation_gizmo = show;
                self.viewer3d_handle.set_navigation_visible(show);
                self.save_config();
                Task::none()
            }

            Message::ToggleAutoscrollMomentum(enabled) => {
                self.config.autoscroll_momentum_enabled = enabled;
                if !enabled {
                    self.autoscroll_momentum.clear_tail();
                    self.prepare_interaction_animation();
                }
                self.save_config();
                Task::none()
            }
            Message::SetFileAssociation(enable) => {
                let result = if enable {
                    crate::file_association::register()
                } else {
                    crate::file_association::unregister()
                };
                self.file_association = crate::file_association::state();
                self.toast = Some(match (enable, result) {
                    (true, Ok(())) => {
                        crate::file_association::open_default_apps_settings();
                        t::toast_association_added()
                    }
                    (false, Ok(())) => t::toast_association_removed(),
                    (_, Err(error)) => t::toast_association_failed(error.to_string()),
                });
                Task::none()
            }
            Message::OpenFromCommandLine(path) => {
                if path.exists() {
                    self.open_archive_path(path)
                } else {
                    self.toast = Some(t::toast_file_not_found(path.display().to_string()));
                    Task::none()
                }
            }
            Message::ToggleMotionEffects(enabled) => {
                self.config.motion_enabled = enabled;
                if !enabled {
                    self.stop_interaction_animations();
                }
                self.save_config();
                Task::none()
            }
            Message::ToggleSelectionPulse(enabled) => {
                self.config.selection_pulse_enabled = enabled;
                if !enabled {
                    self.animator.cancel(ANIM_ENTRY_FEEDBACK);
                    self.animator.cancel(ANIM_ARCHIVE_TAB_FEEDBACK);
                    self.animator.cancel(ANIM_INSPECTOR_TAB_FEEDBACK);
                    self.entry_feedback_target = None;
                    self.archive_tab_feedback_target = None;
                    self.inspector_tab_feedback_target = None;
                }
                self.save_config();
                Task::none()
            }
            Message::ToggleClickRipple(enabled) => {
                self.config.click_ripple_enabled = enabled;
                if !enabled {
                    self.animator.cancel(ANIM_CLICK_RIPPLE);
                    self.ripple = None;
                }
                self.save_config();
                Task::none()
            }
            Message::ToggleIconMicroMotion(enabled) => {
                self.config.icon_micro_motion_enabled = enabled;
                self.save_config();
                Task::none()
            }
            Message::ToggleSearchBar(show) => {
                self.config.show_search_bar = show;
                if !show {
                    // The filter box is gone, so a stale filter would
                    // silently hide entries. Reset to show everything.
                    self.search.clear();
                    self.filter_pending = true;
                    self.search_focused = false;
                    self.close_predictions();
                }
                self.save_config();
                Task::none()
            }

            Message::ToggleSearchSelectionContext(enabled) => {
                self.config.search_selection_context = enabled;
                self.save_config();
                Task::none()
            }

            Message::ToggleLiteralFileTypes(literal) => {
                self.config.literal_file_types = literal;
                self.editor.file_type_literal = literal;
                for archive in self.editor.archives_mut() {
                    archive.invalidate_type_cache();
                }
                self.filter_pending = true;
                self.save_config();
                Task::none()
            }

            Message::ToggleContextAccumulate(accumulates) => {
                self.config.context_selection_accumulates = accumulates;
                self.editor.context_selection_accumulates = accumulates;
                self.save_config();
                Task::none()
            }

            Message::ToggleAlwaysOnTop(enabled) => {
                self.config.always_on_top = enabled;
                self.save_config();
                let level = if enabled {
                    iced::window::Level::AlwaysOnTop
                } else {
                    iced::window::Level::Normal
                };
                iced::window::latest().and_then(move |id| iced::window::set_level(id, level))
            }

            Message::ExportEmbeddedTexturesRequest {
                entry_index,
                nif_basename,
            } => {
                let _ = entry_index;
                self.toast = Some(t::toast_pick_embedded_folder(nif_basename.as_str()));
                let nb = nif_basename.clone();
                let dir = self.last_export_directory();
                self.launch_native_dialog(dialogs::save_folder(dir), move |folder| {
                    Message::ExportEmbeddedTexturesFolderResult {
                        entry_index,
                        nif_basename: nb.clone(),
                        folder,
                    }
                })
            }
            Message::ExportEmbeddedTexturesFolderResult {
                entry_index,
                nif_basename,
                folder: Some(folder),
            } => {
                let archive_path = self
                    .editor
                    .selected_archive()
                    .and_then(|i| self.editor.archives().get(i))
                    .and_then(|a| a.path.clone());
                let game_root = archive_path
                    .as_deref()
                    .and_then(|p| self.config.game_root_for(p));
                let Some(game_root) = game_root else {
                    self.toast = Some(t::toast_no_game_root());
                    return Task::none();
                };
                let nb_for_callback = nif_basename.clone();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let ide_map = crate::inspector::texture::IdeMap::build(&game_root);
                            crate::inspector::texture_export::export_embedded_textures(
                                &nif_basename,
                                &ide_map,
                                &folder,
                            )
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("export task panicked: {e}")))
                    },
                    move |result| Message::ExportEmbeddedTexturesCompleted {
                        entry_index,
                        nif_basename: nb_for_callback.clone(),
                        result,
                    },
                )
            }
            Message::ExportEmbeddedTexturesFolderResult { folder: None, .. } => Task::none(),
            Message::ExportEmbeddedTexturesCompleted {
                entry_index,
                nif_basename,
                result,
            } => {
                let _ = entry_index;
                let now = chrono::Local::now().format("%H:%M:%S");
                let archive_index = self.editor.selected_archive().unwrap_or(0);
                if let Some(archive) = self.editor.archives_mut().get_mut(archive_index) {
                    match &result {
                        Ok(report) => {
                            let line = format!("[{}] {}: {}", now, nif_basename, report.summary());
                            archive.recent_exports.push(line.clone());
                            archive.add_log(line);
                            self.toast = Some(report.summary());
                        }
                        Err(err) => {
                            let line = format!(
                                "[{now}] {}",
                                t::log_texture_export_failed(
                                    nif_basename.as_str(),
                                    err.to_string()
                                )
                            );
                            archive.add_log(line.clone());
                            self.toast = Some(line);
                        }
                    }
                }
                Task::none()
            }
            Message::Viewer3dLoadSelected => {
                let target_tab = self.selected_inspector_tab;
                self.load_selected_model(target_tab)
            }
            Message::ViewerAgrLoadRequest {
                archive_index,
                agr_entry,
                agr_path,
                model_entry,
                hxd_record,
                hxd_source,
                serial,
            } => {
                let (
                    agr_entry_data,
                    model_entry_data,
                    archive_path,
                    source_mmap,
                    archive_entries,
                    archive_generation,
                    archive_name,
                ) = {
                    let Some(archive) = self.editor.archives().get(archive_index) else {
                        return Task::none();
                    };
                    let Some(model) = archive.entries.get(model_entry) else {
                        return Task::none();
                    };
                    let agr = match agr_entry {
                        Some(agr_entry) => archive.entries.get(agr_entry).cloned(),
                        None => None,
                    };
                    (
                        agr,
                        model.clone(),
                        archive.path.clone(),
                        archive.source_mmap.clone(),
                        archive.entries.clone(),
                        archive.generation(),
                        archive.file_name.clone(),
                    )
                };
                let agr_display = agr_path
                    .as_ref()
                    .and_then(|path| {
                        path.file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                    })
                    .or_else(|| {
                        agr_entry_data
                            .as_ref()
                            .map(|entry| entry.file_name.to_string())
                    })
                    .unwrap_or_else(|| "animation".to_string());
                let model_display = model_entry_data.file_name.clone();
                // Repeat loads of the same pair are served from the cache;
                // build the key while the archive identity is still owned.
                let cache_key = match (agr_entry, agr_path.as_ref()) {
                    (Some(entry), _) => Some((
                        archive_name.clone(),
                        archive_generation,
                        AgrCacheSource::Entry(entry),
                        model_entry,
                    )),
                    (None, Some(path)) => Some((
                        archive_name.clone(),
                        archive_generation,
                        AgrCacheSource::Path(path.clone()),
                        model_entry,
                    )),
                    (None, None) => None,
                };
                // Retain the request so the dock's model picker can re-play
                // the same clip set on another model. A re-dispatch for the
                // same AGR keeps the candidate list and the selected clip.
                let previous = self.agr_playback.take();
                let (models, last_clip_name) = match previous {
                    Some(previous)
                        if previous.archive_index == archive_index
                            && previous.agr_entry == agr_entry
                            && previous.agr_path == agr_path =>
                    {
                        (previous.models, previous.last_clip_name)
                    }
                    _ => (Vec::new(), None),
                };
                self.agr_playback = Some(AgrPlayback {
                    archive_index,
                    archive_name,
                    archive_generation,
                    agr_entry,
                    agr_path: agr_path.clone(),
                    hxd_record: hxd_record.clone(),
                    hxd_source: hxd_source.clone(),
                    model_entry,
                    models,
                    last_clip_name,
                    pending: true,
                    pending_label: format!("{agr_display} on {model_display}"),
                    available_ifps: Vec::new(),
                });
                // Mirror the static viewer load: reset the animation clock so
                // the first spinner frame never skips ahead.
                if self.animator.running_count() == 0 && self.toast.is_none() {
                    self.prev_tick = None;
                }
                // Cache hit: no parse, no texture decode — install straight
                // from the stored pair through the regular completion path.
                if let Some(key) = &cache_key
                    && let Some(cached) = self.agr_cache.get(key)
                {
                    return Task::done(Message::ViewerAgrLoadCompleted {
                        serial,
                        result: Ok(AgrLoadOutcome {
                            model: Arc::clone(&cached.model),
                            library: Arc::clone(&cached.library),
                            summary: cached.summary.clone(),
                            models: cached.models.clone(),
                            ide_map: None,
                        }),
                    });
                }
                // Reuse a memoized IdeMap for this game root when one has
                // already been built; otherwise the task builds one and
                // hands it back for memoization.
                let game_root = archive_path
                    .as_deref()
                    .and_then(|p| self.config.game_root_for(p));
                let ide_map_hit: Option<BuiltIdeMap> = game_root.as_ref().and_then(|root| {
                    self.ide_maps
                        .get(root)
                        .map(|map| (root.clone(), Arc::clone(map)))
                });
                // The resolver keys its NFT catalog lookup by the model's
                // file stem (`PLAYER`), not the file name (`PLAYER.nif`).
                let model_stem = std::path::Path::new(&model_display)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(|stem| stem.to_string())
                    .unwrap_or_else(|| model_display.to_string());
                Task::perform(
                    async move {
                        let joined = tokio::task::spawn_blocking(move || {
                            let agr_bytes = match (&agr_path, &agr_entry_data) {
                                (Some(path), _) => std::borrow::Cow::Owned(
                                    std::fs::read(path)
                                        .map_err(|e| format!("I/O {}: {e}", path.display()))?,
                                ),
                                (None, Some(entry)) => crate::parser::read_entry_bytes_with_source(
                                    entry,
                                    archive_path.as_deref(),
                                    source_mmap.as_deref(),
                                )
                                .map_err(|e| format!("I/O: {e}"))?,
                                (None, None) => return Err("no AGR source".to_string()),
                            };
                            let model_bytes = crate::parser::read_entry_bytes_with_source(
                                &model_entry_data,
                                archive_path.as_deref(),
                                source_mmap.as_deref(),
                            )
                            .map_err(|e| format!("I/O: {e}"))?;
                            let mut nif = crate::inspector::nif::NifFile::parse(&model_bytes)
                                .map_err(|e| format!("NIF parse: {e:?}"))?;
                            nif.resolve_string_indices();
                            let mut model = crate::inspector::animation::bully::model_from_nif(
                                &nif,
                                model_display.as_str(),
                                model_display.as_str(),
                            )
                            .map_err(|e| format!("model: {e}"))?;
                            // Textured playback: resolve each mesh's diffuse
                            // through the same three-tier resolver the static
                            // preview uses (one decode per texture name).
                            let (ide_map, ide_map_new): (
                                Option<Arc<crate::inspector::texture::IdeMap>>,
                                Option<BuiltIdeMap>,
                            ) = match ide_map_hit {
                                Some((_, map)) => (Some(map), None),
                                None => match &game_root {
                                    Some(root) => {
                                        let map = Arc::new(
                                            crate::inspector::texture::IdeMap::build(root),
                                        );
                                        (Some(Arc::clone(&map)), Some((root.clone(), map)))
                                    }
                                    None => (None, None),
                                },
                            };
                            let models = crate::inspector::animation::hxd::candidate_models(
                                crate::inspector::animation::hxd::anim_dir_for_archive(
                                    archive_path.as_deref(),
                                )
                                .as_deref(),
                                &archive_entries,
                            );
                            if model.meshes.iter().any(|mesh| mesh.texture_name.is_some()) {
                                let resolver = nif_texture_resolver(
                                    crate::inspector::texture::ArchiveTextureIndex::from_entries_owned(
                                        archive_entries,
                                        archive_path.as_deref(),
                                    )
                                    .with_source_mmap(source_mmap.clone()),
                                    ide_map.clone(),
                                    model_stem.as_str(),
                                );
                                let mut resolved: crate::collections::HashMap<
                                    String,
                                    Option<SceneTexture>,
                                > = crate::collections::HashMap::new();
                                for mesh in &mut model.meshes {
                                    let Some(name) = mesh.texture_name.as_deref() else {
                                        continue;
                                    };
                                    let texture = resolved
                                        .entry_ref(name)
                                        .or_insert_with(|| resolver(name))
                                        .clone();
                                    mesh.diffuse = texture;
                                }
                            }
                            let file = crate::inspector::animation::bully::parse_agr(&agr_bytes)
                                .map_err(|e| format!("AGR: {e}"))?;
                            let clip_names = hxd_record
                                .as_ref()
                                .map(|record| {
                                    let signatures: Vec<_> = file
                                        .clips
                                        .iter()
                                        .map(|clip| {
                                            crate::inspector::animation::hxd::HxdClipSignature {
                                                source_size: clip.source_size,
                                                duration_s: clip.duration_s,
                                            }
                                        })
                                        .collect();
                                    record.sequence_names_for_agr(&hxd_source, &signatures)
                                })
                                .unwrap_or_default();
                            let mut library = crate::inspector::animation::bully::to_library(
                                &file,
                                agr_display.as_str(),
                            );
                            let named = crate::inspector::animation::bully::apply_clip_names(
                                &mut library,
                                &clip_names,
                            );
                            let summary = if named > 0 {
                                t::anim_summary_agr_named(
                                    agr_display.as_str(),
                                    model_display.as_str(),
                                    library.clips.len(),
                                )
                            } else {
                                t::anim_summary_agr(
                                    agr_display.as_str(),
                                    model_display.as_str(),
                                    library.clips.len(),
                                )
                            };
                            Ok(AgrLoadOutcome {
                                model: Arc::new(model),
                                library: Arc::new(library),
                                summary,
                                models,
                                ide_map: ide_map_new,
                            })
                        })
                        .await;
                        match joined {
                            Ok(result) => Message::ViewerAgrLoadCompleted { serial, result },
                            Err(error) => Message::ViewerAgrLoadCompleted {
                                serial,
                                result: Err(format!("task: {error}")),
                            },
                        }
                    },
                    |message| message,
                )
            }
            Message::ViewerAgrLoadCompleted { serial, result } => {
                // A newer load or model switch supersedes older completions.
                if serial != self.agr_serial {
                    return Task::none();
                }
                // A closed archive or a static load superseded this request
                // while it was in flight; never install a session for it.
                if self.agr_playback.is_none() {
                    return Task::none();
                }
                match result {
                    Ok(outcome) => {
                        let AgrLoadOutcome {
                            model,
                            library,
                            summary,
                            models,
                            ide_map,
                        } = outcome;
                        if let Some((root, map)) = ide_map {
                            self.ide_maps.insert(root, map);
                        }
                        // Restore the previously selected clip when the
                        // re-play uses the same library, else open on the
                        // most substantial clip: object groups often lead
                        // with a one-frame reference pose.
                        let selected = self
                            .agr_playback
                            .as_ref()
                            .and_then(|playback| playback.last_clip_name.clone())
                            .and_then(|name| library.clips.iter().find(|clip| clip.name == name))
                            .or_else(|| {
                                library
                                    .clips
                                    .iter()
                                    .max_by(|a, b| a.duration.total_cmp(&b.duration))
                            })
                            .map(|clip| clip.id);
                        let selected_name = selected
                            .and_then(|id| library.clips.iter().find(|clip| clip.id == id))
                            .map(|clip| clip.name.clone());
                        self.viewer3d_handle.install_animation_session(
                            Arc::clone(&model),
                            Arc::clone(&library),
                            false,
                            Instant::now(),
                        );
                        if let Some(best) = selected {
                            self.viewer3d_handle.with_animation_session_mut(|session| {
                                session.select_clip(best, Instant::now());
                            });
                        }
                        // The Texture tab follows the played model: publish
                        // its decoded companion textures under the model
                        // entry and pin that entry as the preview target, so
                        // switching models swaps the shown textures too.
                        if let Some(playback) = self.agr_playback.as_ref() {
                            let (archive_index, model_entry) =
                                (playback.archive_index, playback.model_entry);
                            if let Some(scene) =
                                self.viewer3d_handle.with(|inner| inner.scene.clone())
                            {
                                self.set_active_texture_preview_target(Some((
                                    archive_index,
                                    model_entry,
                                )));
                                self.store_scene_texture_previews(
                                    &scene,
                                    archive_index,
                                    model_entry,
                                );
                            }
                        }
                        if let Some(playback) = &mut self.agr_playback {
                            playback.models = models.clone();
                            playback.last_clip_name = selected_name;
                            playback.pending = false;
                        }
                        self.selected_inspector_tab = InspectorTab::Model3D;
                        self.active_viewer_entry = None;
                        self.toast = Some(t::toast_animation_ready(summary.as_str()));
                        dev_logger::breadcrumb(&format!("AGR load ok: {summary}"));
                        // Publish the freshly decoded pair so replays of the
                        // same AGR+model install instantly.
                        if let Some(playback) = self.agr_playback.as_ref()
                            && let Some(archive) =
                                self.editor.archives().get(playback.archive_index)
                            && archive.file_name == playback.archive_name
                            && archive.generation() == playback.archive_generation
                        {
                            let source = match (playback.agr_entry, playback.agr_path.clone()) {
                                (Some(entry), _) => Some(AgrCacheSource::Entry(entry)),
                                (None, Some(path)) => Some(AgrCacheSource::Path(path)),
                                (None, None) => None,
                            };
                            if let Some(source) = source {
                                self.agr_cache.insert(
                                    (
                                        playback.archive_name.clone(),
                                        playback.archive_generation,
                                        source,
                                        playback.model_entry,
                                    ),
                                    Arc::new(AgrCached {
                                        model,
                                        library,
                                        summary,
                                        models,
                                    }),
                                );
                            }
                        }
                    }
                    Err(error) => {
                        // A failed model switch leaves the previous animation
                        // installed: put the picker back on that model instead
                        // of dropping the retained request.
                        let installed = self
                            .viewer3d_handle
                            .animation_session(|session| session.asset.name.clone());
                        let restored = installed.is_some_and(|name| {
                            let Some(playback) = self.agr_playback.as_mut() else {
                                return false;
                            };
                            let Some(archive) = self.editor.archives().get(playback.archive_index)
                            else {
                                return false;
                            };
                            let Some(entry_index) = archive
                                .entries
                                .iter()
                                .position(|entry| entry.file_name == name)
                            else {
                                return false;
                            };
                            playback.model_entry = entry_index;
                            playback.pending = false;
                            true
                        });
                        if !restored {
                            self.agr_playback = None;
                        }
                        dev_logger::breadcrumb(&format!("AGR load failed: {error}"));
                        self.toast = Some(t::toast_animation_failed(error.to_string()));
                    }
                }
                Task::none()
            }
            Message::Viewer3dRequestLoad {
                archive_index,
                entry_index,
            } => {
                // A static preview replaces any animation playback session.
                self.agr_playback = None;
                let (entry_clone, archive_path, source_mmap, archive_entries, cache_key) = {
                    let Some(archive) = self.editor.archives().get(archive_index) else {
                        return Task::none();
                    };
                    let Some(entry) = archive.entries.get(entry_index) else {
                        return Task::none();
                    };
                    (
                        entry.clone(),
                        archive.path.clone(),
                        archive.source_mmap.clone(),
                        archive.entries.clone(),
                        (archive.file_name.clone(), archive.generation(), entry_index),
                    )
                };
                let nif_basename = std::path::Path::new(&entry_clone.file_name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| entry_clone.file_name.to_string());
                let model_kind = renderable_model_kind(&entry_clone.file_name);
                // Reuse a memoized IdeMap for this game root when one has
                // already been built; otherwise the background task builds
                // one and hands it back for memoization.
                let game_root = archive_path
                    .as_deref()
                    .and_then(|p| self.config.game_root_for(p));
                let ide_map_hit: Option<BuiltIdeMap> =
                    if model_kind == Some(RenderableModelKind::Col) {
                        None
                    } else {
                        game_root.as_ref().and_then(|root| {
                            self.ide_maps
                                .get(root)
                                .map(|map| (root.clone(), Arc::clone(map)))
                        })
                    };
                let scene_cache = Arc::clone(&self.scene_cache);
                Task::perform(
                    async move {
                        // Single-flight: the scene cache hands the
                        // placeholder guard to exactly one loader per
                        // (archive, generation, entry). A zero-timeout turn
                        // into `Timeout` while another load runs and into
                        // `Value` if the scene landed meanwhile - both skip
                        // the work. Holding the guard across the build also
                        // deduplicates the fallback `IdeMap` scan below.
                        match scene_cache.get_value_or_guard(&cache_key, Some(Duration::ZERO)) {
                            GuardResult::Value(_) | GuardResult::Timeout => Message::Noop,
                            GuardResult::Guard(guard) => {
                                let (result, ide_map_new) =
                                    tokio::task::spawn_blocking(move || {
                                        let (ide_map, ide_map_new): (
                                            Option<Arc<crate::inspector::texture::IdeMap>>,
                                            Option<BuiltIdeMap>,
                                        ) = if model_kind == Some(RenderableModelKind::Col) {
                                            (None, None)
                                        } else {
                                            match ide_map_hit {
                                                Some((_, map)) => (Some(map), None),
                                                None => match game_root {
                                                    Some(root) => {
                                                        let map = Arc::new(
                                                            crate::inspector::texture::IdeMap::build(
                                                                &root,
                                                            ),
                                                        );
                                                        (Some(Arc::clone(&map)), Some((root, map)))
                                                    }
                                                    None => (None, None),
                                                },
                                            }
                                        };
                            let result = (|| -> Result<crate::inspector::scene3d::Scene, String> {
                                let bytes = crate::parser::read_entry_bytes_with_source(
                                    &entry_clone,
                                    archive_path.as_deref(),
                                    source_mmap.as_deref(),
                                )
                                .map_err(|e| format!("I/O: {e}"))?;
                                if model_kind == Some(RenderableModelKind::Col) {
                                    let col = crate::parser::col::parse_col(&bytes)
                                        .map_err(|e| format!("COL parse: {e}"))?;
                                    let base =
                                        crate::inspector::scene3d::camera::BaseOrientation::Zup;
                                    return crate::inspector::scene3d::decode::build_scene_from_col(
                                        &col, base,
                                    )
                                    .map_err(|e| format!("scene: {e:?}"));
                                }
                                let archive_texture_index =
                                    crate::inspector::texture::ArchiveTextureIndex::from_entries_owned(
                                        archive_entries,
                                        archive_path.as_deref(),
                                    )
                                    .with_source_mmap(source_mmap.clone());
                                if model_kind == Some(RenderableModelKind::Dff) {
                                    let dff_meshes = crate::parser::dff::parse_dff(&bytes)
                                        .map_err(|e| format!("DFF parse: {e}"))?;
                                    let texture_names = dff_meshes
                                        .iter()
                                        .filter_map(|mesh| mesh.texture_name.clone())
                                        .collect::<Vec<_>>();
                                    let renderware_textures =
                                        archive_texture_index.resolve_textures_for_dff(
                                            &nif_basename,
                                            &texture_names,
                                            ide_map.as_deref(),
                                        );
                                    let resolver = move |name: &str| {
                                        let key =
                                            crate::inspector::texture::texture_key(name);
                                        renderware_textures.get(&key).cloned()
                                    };
                                    let base = if crate::parser::dff::has_hanim(&bytes) {
                                        crate::inspector::scene3d::camera::BaseOrientation::Yup
                                    } else {
                                        crate::inspector::scene3d::camera::BaseOrientation::Zup
                                    };
                                    return crate::inspector::scene3d::decode::build_scene_from_dff(
                                        &dff_meshes,
                                        base,
                                        resolver,
                                    )
                                        .map_err(|e| format!("scene: {e:?}"));
                                }
                                let nft_catalog = ide_map
                                    .as_deref()
                                    .and_then(|map| {
                                        crate::inspector::texture::resolve_textures_for_nif(
                                            &nif_basename,
                                            map,
                                        )
                                    })
                                    .or_else(|| {
                                        archive_texture_index.resolve_textures_for_nif(
                                            &nif_basename,
                                            ide_map.as_deref(),
                                        )
                                    });
                                let resolver = move |name: &str| {
                                    nft_catalog
                                        .as_ref()
                                        .and_then(|cat| cat.get_pixels(name))
                                        .and_then(SceneTexture::from_tga)
                                        .or_else(|| {
                                            archive_texture_index
                                                .read(name)
                                                .and_then(|bytes| SceneTexture::from_tga(&bytes))
                                        })
                                        .or_else(|| {
                                            ide_map
                                                .as_deref()
                                                .and_then(|map| map.locate_external_texture(name))
                                                .and_then(|path| std::fs::read(path).ok())
                                                .and_then(|bytes| {
                                                    SceneTexture::from_tga(&bytes)
                                                })
                                        })
                                };
                                let base = if crate::parser::dff::has_hanim(&bytes) {
                                    crate::inspector::scene3d::camera::BaseOrientation::Yup
                                } else {
                                    crate::inspector::scene3d::camera::BaseOrientation::Zup
                                };
                                crate::inspector::scene3d::decode::parse_and_build_scene(
                                    &bytes, base, resolver,
                                )
                                .map_err(|e| format!("scene: {e:?}"))
                            })();
                             (result, ide_map_new)
                        })
                        .await
                        .unwrap_or_else(|e| {
                            (Err(format!("join: {e}")), None)
                        });
                                match result {
                                    Ok(scene) => {
                                        let scene = Arc::new(scene);
                                        // Publishing through the placeholder
                                        // keeps the single-flight atomic with
                                        // the insert. An `Err` means the cache
                                        // was invalidated mid-load (entries
                                        // changed), so the scene is stale.
                                        if guard.insert(Arc::clone(&scene)).is_err() {
                                            return Message::Noop;
                                        }
                                        Message::Viewer3dLoadCompleted {
                                            archive_index,
                                            entry_index,
                                            generation: cache_key.1,
                                            result: Ok(scene),
                                            ide_map: ide_map_new,
                                        }
                                    }
                                    Err(e) => {
                                        // Release the placeholder so a retry
                                        // can claim the load.
                                        drop(guard);
                                        Message::Viewer3dLoadCompleted {
                                            archive_index,
                                            entry_index,
                                            generation: cache_key.1,
                                            result: Err(e),
                                            ide_map: ide_map_new,
                                        }
                                    }
                                }
                            }
                        }
                    },
                    |message| message,
                )
            }
            Message::Viewer3dLoadCompleted {
                archive_index,
                entry_index,
                generation,
                result,
                ide_map,
            } => {
                if let Some((root, map)) = ide_map {
                    self.ide_maps.entry(root).or_insert(map);
                }
                let completed_target = (archive_index, entry_index);
                // The scene cache is generation-keyed but not cleared on
                // entry mutations, so an in-flight load completing after
                // entries changed must not resolve onto the new data at
                // the same index.
                let generation_matches = self
                    .editor
                    .archives()
                    .get(archive_index)
                    .is_some_and(|archive| archive.generation() == generation);
                if !generation_matches {
                    if self
                        .viewer_load
                        .as_ref()
                        .is_some_and(|load| load.target == completed_target)
                    {
                        self.clear_viewer_load();
                    }
                    return Task::none();
                }
                if self.editor.selected_archive() != Some(archive_index)
                    || self.editor.selected_entry() != Some(entry_index)
                {
                    if self
                        .viewer_load
                        .as_ref()
                        .is_some_and(|load| load.target == completed_target)
                    {
                        self.clear_viewer_load();
                    }
                    return Task::none();
                }
                self.clear_viewer_load();
                match result {
                    Ok(scene) => {
                        dev_logger::breadcrumb(&format!(
                            "3D load ok: {} verts, {} tris, {} textured meshes",
                            scene.total_vertices(),
                            scene.total_triangles(),
                            scene.textured_mesh_count()
                        ));
                        if let Some(archive) = self.editor.archives().get(archive_index) {
                            let key =
                                (archive.file_name.clone(), archive.generation(), entry_index);
                            // The load task published via its placeholder
                            // guard; re-insert only if the entry was evicted
                            // between publish and completion.
                            if !self.scene_cache.contains_key(&key) {
                                self.scene_cache.insert(key, Arc::clone(&scene));
                            }
                        }
                        self.store_scene_texture_previews(&scene, archive_index, entry_index);
                        self.viewer3d_handle.set_scene(scene);
                        self.active_viewer_entry = Some((archive_index, entry_index));
                        if let Some(archive) = self.editor.selected_archive_mut() {
                            archive.add_log(t::log_viewer_ready());
                        }
                    }
                    Err(e) => {
                        dev_logger::breadcrumb(&format!("3D load failed: {e}"));
                        self.toast = Some(t::toast_3d_load_failed(e.to_string()));
                    }
                }
                Task::none()
            }
            Message::Viewer3dSelectTab(tab) => {
                self.start_inspector_tab_feedback(tab);
                self.start_click_ripple(RippleTarget::InspectorTab(tab));
                self.selected_inspector_tab = tab;
                self.refresh_active_preview()
            }
            Message::Viewer3dClear => {
                self.active_viewer_entry = None;
                self.clear_viewer_load();
                self.viewer3d_handle.clear();
                self.agr_playback = None;
                Task::none()
            }
            Message::Viewer3dReset => {
                self.viewer3d_handle.reset_camera();
                Task::none()
            }
            Message::Viewer3dToggleCenterOrigin => {
                self.viewer3d_handle.toggle_center_origin();
                Task::none()
            }
            Message::Viewer3dToggleWireframe => {
                self.viewer3d_handle.toggle_wireframe();
                Task::none()
            }
            Message::Viewer3dToggleGrid => {
                self.viewer3d_handle.toggle_grid();
                Task::none()
            }
            Message::Viewer3dToggleCullBackfaces => {
                self.viewer3d_handle.toggle_cull_back();
                Task::none()
            }
            Message::Viewer3dToggleTextured => {
                self.viewer3d_handle.toggle_textured();
                Task::none()
            }
            Message::Viewer3dToggleAlphaBlend => {
                self.viewer3d_handle.toggle_alpha_blend();
                Task::none()
            }

            // ---- Sort Manager dialog ----
            Message::OpenSortManager => {
                // Seed the draft from the active archive's chain. If
                // no archive is open, seed from the global default.
                // The `take` would be tempting but the dialog is the
                // only place the draft lives, so we just overwrite.
                let draft = self
                    .editor
                    .selected_archive()
                    .and_then(|i| self.editor.archives().get(i))
                    .map(|a| a.sort_chain.clone())
                    .unwrap_or_else(|| self.config.default_sort_chain.clone());
                self.sort_draft = Some(draft);
                self.show_sort_manager = true;
                Task::none()
            }
            Message::CloseSortManager => {
                // Discard the draft on close. "Apply" was the only
                // path that committed changes; everything else just
                // leaves the live archive alone.
                self.sort_draft = None;
                self.show_sort_manager = false;
                Task::none()
            }
            Message::SortResetDraft => {
                // Re-seed the draft from the active archive so the
                // user can undo in-progress edits without closing the
                // dialog.
                if let Some(draft) = self.sort_draft.as_mut()
                    && let Some(i) = self.editor.selected_archive()
                    && let Some(a) = self.editor.archives().get(i)
                {
                    *draft = a.sort_chain.clone();
                }
                Task::none()
            }
            Message::SortApplyDraft => {
                // Commit the draft to the live archive, the editor's
                // default chain (so new archives inherit), and the
                // persisted config (so the change survives a restart).
                if let Some(draft) = self.sort_draft.take() {
                    if let Some(i) = self.editor.selected_archive()
                        && let Some(a) = self.editor.archives_mut().get_mut(i)
                    {
                        a.sort_chain = draft.clone();
                        a.sync_sort_state_from_chain();
                        let filter = self.search.clone();
                        a.update_selected_list(&filter, self.config.literal_file_types);
                    }
                    self.config.default_sort_chain = draft.clone();
                    self.editor.set_default_sort_chain(draft);
                    self.save_config();
                }
                self.show_sort_manager = false;
                Task::none()
            }
            Message::SortAddSlot => {
                if let Some(draft) = self.sort_draft.as_mut() {
                    // Add a disabled Size ASC slot as a neutral
                    // default — the user almost always wants to
                    // change the key after adding.
                    draft.push(crate::sort::SortPriority::new(
                        crate::sort::SortKey::Size,
                        crate::sort::SortDirection::Ascending,
                    ));
                }
                Task::none()
            }
            Message::SortRemoveSlot(SortSlotIndex(index)) => {
                if let Some(draft) = self.sort_draft.as_mut() {
                    draft.remove(index);
                }
                Task::none()
            }
            Message::SortMoveSlotUp(SortSlotIndex(index)) => {
                if let Some(draft) = self.sort_draft.as_mut()
                    && index > 0
                {
                    draft.move_slot(index, index - 1);
                }
                Task::none()
            }
            Message::SortMoveSlotDown(SortSlotIndex(index)) => {
                if let Some(draft) = self.sort_draft.as_mut() {
                    draft.move_slot(index, index + 1);
                }
                Task::none()
            }
            Message::SortToggleSlotEnabled(SortSlotIndex(index)) => {
                if let Some(draft) = self.sort_draft.as_mut() {
                    draft.toggle_enabled(index);
                }
                Task::none()
            }
            Message::SortSetSlotKey(SortSlotIndex(index), key) => {
                if let Some(draft) = self.sort_draft.as_mut() {
                    draft.set_key(index, key);
                }
                Task::none()
            }
            Message::SortSetSlotDirection(SortSlotIndex(index), direction) => {
                if let Some(draft) = self.sort_draft.as_mut() {
                    draft.set_direction(index, direction);
                }
                Task::none()
            }
            Message::SortSelectPreset(preset) => {
                // Built-in presets — each is a one-line chain shape
                // the user can further edit. Direction is encoded in
                // the variant so a single call site handles them all.
                if let Some(draft) = self.sort_draft.as_mut() {
                    *draft = preset.to_chain();
                }
                Task::none()
            }

            // ---- Drag-and-drop between archives ----
            // Rust-flavored approach (vs IMGF's MFC OLE):
            //   - The whole drag state lives in `App::drag_state` as
            //     a Copy value, so the borrow checker enforces
            //     consistent update with no heap pointers.
            //   - We never copy entry data on press — the source
            //     archive stays open in the Editor, and the move
            //     handler reads + re-imports through the standard
            //     parser pipeline.
            //   - The release handler either commits (target != source)
            //     or simply drops the state. No try/finally needed
            //     for cleanup; `Option::take` is the cleanup.
            Message::ArchiveDragStarted { source } => {
                if let Some(archive) = self.editor.archives().get(source) {
                    let selected: Vec<usize> = archive
                        .selected_indices
                        .iter()
                        .copied()
                        .filter(|&i| i < archive.entries.len())
                        .collect();
                    if !selected.is_empty() {
                        self.drag_state = Some(crate::ui::drag::DragState::new(source, &selected));
                    }
                }
                Task::none()
            }
            Message::ArchiveDragMoved { over } => {
                if let Some(state) = self.drag_state.as_mut() {
                    state.hover_target = over;
                }
                Task::none()
            }
            Message::ArchiveDragReleased => {
                // Take the state so cancel-on-anything-else is just
                // `self.drag_state = None` (no drop glue needed).
                let Some(state) = self.drag_state.take() else {
                    return Task::none();
                };
                if !state.has_valid_target() {
                    // Drop on the source or empty space = cancel.
                    self.toast = Some(t::toast_drag_cancelled());
                    return Task::none();
                }
                let Some(target) = state.hover_target else {
                    return Task::none();
                };
                if self.refuse_if_busy(state.source) || self.refuse_if_busy(target) {
                    return Task::none();
                }
                self.move_entries_between_archives(state.source, target, state.indices());
                Task::none()
            }
            Message::ArchiveDragCancelled => {
                self.drag_state = None;
                self.toast = Some(t::toast_drag_cancelled());
                Task::none()
            }
        }
    }

    /// Move a slice of entries from `source` to `target` archive.
    /// The entries are cloned (their data + flags) so the move is
    /// in-memory and reversible; we don't touch the disk. The
    /// source entries are removed by index, which avoids issues
    /// with renamed/removed indices after a move.
    fn move_entries_between_archives(
        &mut self,
        source: usize,
        target: usize,
        entry_indices: &[usize],
    ) {
        if source == target {
            return;
        }

        let archive_count = self.editor.archives().len();
        if source >= archive_count || target >= archive_count {
            return;
        }

        let search = self.search.clone();
        let mut skipped: Vec<(String, String)> = Vec::new();

        // We need to collect the entries first because we'd
        // otherwise borrow the source archive mutably while also
        // needing to mutate the target archive. Two-phase move
        // avoids the borrow conflict.
        let (source_name, target_name, valid_indices, entries) = {
            let archives = self.editor.archives();
            let source_archive = &archives[source];
            let source_name = source_archive.file_name.clone();
            let target_name = archives[target].file_name.clone();

            let target_version = archives[target].version;

            let mut candidates: Vec<usize> = entry_indices
                .iter()
                .copied()
                .filter(|&index| index < source_archive.entries.len())
                .collect();
            candidates.sort_unstable();
            candidates.dedup();

            let mut valid_indices = Vec::with_capacity(candidates.len());
            let mut entries: Vec<crate::archive::EntryInfo> = Vec::with_capacity(candidates.len());
            for index in candidates {
                let mut entry = source_archive.entries[index].clone();
                if let Some(problem) =
                    crate::parser::entry_name_problem(&entry.file_name, target_version)
                {
                    skipped.push((entry.file_name.to_string(), problem));
                    continue;
                }
                if entry.override_bytes.is_none() && !entry.imported {
                    // The entry's offset points into the source file, which
                    // the target cannot read, so the entry carries its bytes.
                    match crate::parser::read_entry_bytes(source_archive, &entry) {
                        Ok(bytes) => entry.override_bytes = Some(Arc::new(bytes.into_owned())),
                        Err(error) => {
                            skipped.push((entry.file_name.to_string(), error.to_string()));
                            continue;
                        }
                    }
                }
                valid_indices.push(index);
                entries.push(entry);
            }

            (source_name, target_name, valid_indices, entries)
        };
        if let Some(source_archive) = self.editor.archives_mut().get_mut(source) {
            for (name, reason) in &skipped {
                source_archive.add_log(t::log_import_skipped(name.as_str(), reason.as_str()));
            }
        }
        if entries.is_empty() {
            return;
        }

        let moved_count = entries.len();
        let selected_archive = self.editor.selected_archive();
        let selected_entry = self.editor.selected_entry();
        let selected_entry_after_move = if selected_archive == Some(source) {
            selected_entry.and_then(|index| {
                if valid_indices.binary_search(&index).is_ok() {
                    None
                } else {
                    let shift = valid_indices
                        .iter()
                        .take_while(|&&removed| removed < index)
                        .count();
                    Some(index.saturating_sub(shift))
                }
            })
        } else {
            selected_entry
        };

        // Generation invalidation prevents an entry index from resolving to
        // a stale preview after the source list changes. Evicting both names
        // as well releases old scene allocations immediately instead of
        // waiting for the byte-budgeted cache to pressure them out.
        self.drop_scene_cache_for_archive(&source_name);
        self.drop_scene_cache_for_archive(&target_name);
        self.drop_agr_cache_for_archive(&source_name);
        self.drop_agr_cache_for_archive(&target_name);

        // Insert into the target archive. A moved entry whose name the
        // target already uses (ignoring case, as the games do) is kept as a
        // backup copy under a free `.bak` name instead of overwriting, as
        // IMGF's drag-and-drop does on conflict.
        if let Some(target_archive) = self.editor.archives_mut().get_mut(target) {
            let target_version = target_archive.version;
            let mut taken: crate::collections::HashSet<compact_str::CompactString> = target_archive
                .entries
                .iter()
                .map(|entry| entry.file_name_lower.clone())
                .collect();
            for mut entry in entries {
                let name = if taken.contains(entry.file_name_lower.as_str()) {
                    backup_entry_name(&entry.file_name, &taken, target_version)
                } else {
                    entry.file_name.clone()
                };
                // Re-encoding also fits the stored name to the target's
                // name field (Xbox 360 names are a byte longer).
                entry.rename_for_version(name, target_version);
                taken.insert(entry.file_name_lower.clone());
                target_archive.entries.push(entry);
            }
            target_archive.dirty = true;
            target_archive.invalidate_entry_caches();
            target_archive.update_selected_list(&search, self.config.literal_file_types);
        }

        // Remove from the source. We do this in reverse index order
        // so earlier removals don't shift the indices of later
        // removals. Rebuilding the filtered list below also repairs
        // the display-row lookup after raw entry indices shift.
        if let Some(source_archive) = self.editor.archives_mut().get_mut(source) {
            for &index in valid_indices.iter().rev() {
                source_archive.entries.remove(index);
            }
            source_archive.dirty = true;
            source_archive.invalidate_entry_caches();
            source_archive.update_selected_list(&search, self.config.literal_file_types);
        }

        if selected_archive == Some(source) {
            self.editor.set_selected_entry(selected_entry_after_move);
        }

        if let Some((archive_index, entry_index)) = self.active_viewer_entry
            && archive_index == source
        {
            if valid_indices.binary_search(&entry_index).is_ok() {
                self.active_viewer_entry = None;
                self.clear_viewer_load();
                self.viewer3d_handle.clear();
                self.agr_playback = None;
                self.reset_texture_preview_state();
            } else {
                let shift = valid_indices
                    .iter()
                    .take_while(|&&removed| removed < entry_index)
                    .count();
                self.active_viewer_entry = Some((source, entry_index.saturating_sub(shift)));
            }
        }

        if selected_archive == Some(source) {
            self.inspected_entry = self.inspected_entry.take().and_then(|(index, inspection)| {
                if valid_indices.binary_search(&index).is_ok() {
                    None
                } else {
                    let shift = valid_indices
                        .iter()
                        .take_while(|&&removed| removed < index)
                        .count();
                    Some((index.saturating_sub(shift), inspection))
                }
            });
        }

        self.context_menu = None;
        self.toast = Some(t::toast_moved_entries(moved_count, target + 1));
    }

    fn decode_texture_entry(&mut self, entry_index: usize) -> Task<Message> {
        let Some(archive_index) = self.editor.selected_archive() else {
            return Task::none();
        };
        self.set_active_texture_preview_target(Some((archive_index, entry_index)));
        let (entry_clone, archive_path, source_mmap, archive_entries, texture_cache) = {
            let Some(archive) = self.editor.archives().get(archive_index) else {
                return Task::none();
            };
            let Some(entry) = archive.entries.get(entry_index) else {
                return Task::none();
            };
            let extension = std::path::Path::new(entry.file_name.as_str())
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            // Only NFT catalogs need random access to sibling entries;
            // TXD previews decode from the entry's own bytes, so the
            // (potentially huge) entry list is not cloned for them.
            let archive_entries = if extension == "nft" {
                archive.entries.clone()
            } else {
                Vec::new()
            };
            (
                entry.clone(),
                archive.path.clone(),
                archive.source_mmap.clone(),
                archive_entries,
                Arc::clone(&archive.texture_cache),
            )
        };

        Task::perform(
            async move {
                // Single-flight: the cache hands the placeholder guard to
                // exactly one decoder. A zero-timeout turn into `Timeout`
                // when a decode is already running, and `Value` when the
                // entry was decoded meanwhile — both skip the work.
                match texture_cache.get_value_or_guard(&entry_index, Some(Duration::ZERO)) {
                    GuardResult::Value(_) | GuardResult::Timeout => Message::Noop,
                    GuardResult::Guard(guard) => {
                        let result = tokio::task::spawn_blocking(
                            move || -> Result<Vec<DecodedTexture>, String> {
                                let data = crate::parser::read_entry_bytes_with_source(
                                    &entry_clone,
                                    archive_path.as_deref(),
                                    source_mmap.as_deref(),
                                ).map_err(|e| t::error_read_entry(e.to_string()))?;
                                let extension = std::path::Path::new(entry_clone.file_name.as_str())
                                    .extension()
                                    .and_then(|ext| ext.to_str())
                                    .unwrap_or_default()
                                    .to_ascii_lowercase();

                                match extension.as_str() {
                                    "txd" => {
                                        let txd = crate::parser::txd::parse_txd(&data)
                                            .map_err(|e| format!("TXD parse failed: {e}"))?;
                                        decode_txd_catalog(&txd.textures)
                                    }
                                    "nft" => {
                                        let archive_texture_index =
                                            crate::inspector::texture::ArchiveTextureIndex::from_entries_owned(
                                                archive_entries,
                                                archive_path.as_deref(),
                                            )
                                            .with_source_mmap(source_mmap.clone());
                                        crate::inspector::texture::decode_nft_textures_with_resolver(
                                            &data,
                                            |source_path| archive_texture_index.read(source_path),
                                        )
                                    }
                                    _ => Err(t::error_texture_preview_unsupported(entry_clone.file_name.as_str())),
                                }
                            },
                        )
                        .await;

                        match result.unwrap_or_else(|e| Err(format!("task panicked: {e}"))) {
                            Ok(textures) => {
                                let textures = Arc::new(textures);
                                // Publishing through the placeholder keeps the
                                // dedup atomic with the insert. An `Err` means
                                // the cache was invalidated mid-decode (entries
                                // changed), so the decode is stale - drop it.
                                if guard.insert(Arc::clone(&textures)).is_err() {
                                    return Message::Noop;
                                }
                                Message::TextureDecoded {
                                    archive_index,
                                    index: entry_index,
                                    result: Ok(textures),
                                }
                            }
                            Err(err) => {
                                // Dropping the guard releases the placeholder so
                                // the user can retry the decode.
                                drop(guard);
                                Message::TextureDecoded {
                                    archive_index,
                                    index: entry_index,
                                    result: Err(err),
                                }
                            }
                        }
                    }
                }
            },
            |message| message,
        )
    }

    fn start_export(&mut self, mode: ExportMode) -> Task<Message> {
        self.last_export_selected_only = matches!(mode, ExportMode::Selected);
        self.toast = None;
        let dir = self.last_export_directory();
        self.launch_native_dialog(dialogs::save_folder(dir), Message::ExportFolderResult)
    }

    fn start_manifest_export(&mut self) -> Task<Message> {
        if self.manifest_export_picker_open || !self.can_open_native_dialog() {
            return Task::none();
        }
        let Some((_index, archive)) = self.editor.clone_selected_archive() else {
            self.toast = Some(t::toast_no_archive_selected());
            return Task::none();
        };
        let archive_name = archive.file_name.to_string();
        let default_directory = self
            .config
            .last_compare_folder
            .clone()
            .filter(|path| path.is_dir())
            .or_else(|| {
                archive
                    .path
                    .as_deref()
                    .and_then(|path| path.parent())
                    .map(PathBuf::from)
            });
        let default_path = default_directory
            .clone()
            .map(|directory| directory.join(format!("{archive_name}.compare")))
            .unwrap_or_else(|| PathBuf::from(format!("{archive_name}.compare")));
        self.manifest_export_picker_open = true;
        dev_logger::breadcrumb("user: export archive entry list");
        self.launch_native_dialog(
            dialogs::save_compare_manifest(default_path, default_directory),
            Message::ExportEntryListResult,
        )
    }

    fn start_manifest_compare(&mut self) -> Task<Message> {
        if self.compare_picker_open
            || self.compare_state.is_some()
            || !self.can_open_native_dialog()
        {
            return Task::none();
        }
        let Some((_index, archive)) = self.editor.clone_selected_archive() else {
            self.toast = Some(t::toast_no_archive_selected());
            return Task::none();
        };
        if archive.entries.is_empty() {
            self.toast = Some(t::toast_compare_empty_archive());
            return Task::none();
        }
        self.compare_picker_open = true;
        dev_logger::breadcrumb("user: compare archive with entry list");
        let dir = self.config.last_compare_folder.clone();
        self.launch_native_dialog(
            dialogs::open_compare_manifest(dir),
            Message::CompareManifestResult,
        )
    }

    fn compare_archive_matches(
        &self,
        archive_index: usize,
        archive_name: &str,
        archive_path: Option<&PathBuf>,
        archive_generation: u64,
    ) -> bool {
        self.editor
            .archives()
            .get(archive_index)
            .is_some_and(|archive| {
                archive.file_name == archive_name
                    && archive.path.as_ref() == archive_path
                    && archive.generation() == archive_generation
            })
    }

    fn recompute_compare_report(&mut self) {
        let Some(state) = self.compare_state.as_mut() else {
            return;
        };
        let Some(manifest) = state.manifest.as_ref() else {
            state.report = None;
            return;
        };
        state.report = Some(crate::compare::compare_names(
            &state.target.archive_entries,
            manifest,
            crate::compare::CompareOptions {
                case_sensitive: state.case_sensitive,
            },
        ));
    }

    fn last_export_directory(&self) -> Option<PathBuf> {
        self.editor
            .selected_archive()
            .and_then(|index| self.editor.archives().get(index))
            .and_then(|archive| archive.last_export_folder.clone())
            .filter(|path| path.is_dir())
            .or_else(|| {
                self.config
                    .last_export_folder
                    .clone()
                    .filter(|path| path.is_dir())
            })
    }

    fn default_agr_directory(&self) -> Option<PathBuf> {
        let root = self
            .editor
            .selected_archive()
            .and_then(|index| self.editor.archives().get(index))
            .and_then(|archive| archive.path.as_deref())
            .and_then(|path| self.config.game_root_for(path))?;
        let anim_dir = root.join("Anim");
        if anim_dir.is_dir() {
            Some(anim_dir)
        } else {
            Some(root)
        }
    }

    pub(crate) fn progress_tick_active(&self) -> bool {
        self.has_active_progress()
            || self.toast.is_some()
            || self.toast_pulses_remaining > 0
            || self.animator.running_count() > 0
    }

    pub(crate) fn debounce_tick_active(&self) -> bool {
        self.filter_pending
    }

    /// Hide the native window before asking Iced to release its compositor.
    /// `set_mode` is an effect, so chaining the settle delay guarantees that
    /// the close action cannot race the visibility request.
    fn hide_window_then_close(&mut self, window: iced::window::Id) -> Task<Message> {
        self.quitting = Some(window);
        iced::window::set_mode::<Message>(window, iced::window::Mode::Hidden).chain(Task::perform(
            async {
                tokio::time::sleep(QUIT_HIDE_SETTLE).await;
            },
            |_| Message::QuitWindowHidden,
        ))
    }
}

impl App {
    pub fn subscription(&self) -> Subscription<Message> {
        // Track modifier keys from ALL keyboard events (press + release).
        let mod_tracker = iced::event::listen().map(|event| match event {
            iced::Event::Keyboard(ke) => match ke {
                KeyboardEvent::KeyPressed { modifiers, .. }
                | KeyboardEvent::KeyReleased { modifiers, .. }
                | KeyboardEvent::ModifiersChanged(modifiers) => {
                    Message::ModifiersChanged(modifiers)
                }
            },
            // Only UNCAPTURED presses reach this listener. Widgets that
            // own a press (text input, prediction buttons, entry rows)
            // capture it and handle it themselves, so an uncaptured
            // press is a click on inert space — the right moment to
            // dismiss the floating search dropdown.
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)) => {
                Message::UncapturedPress
            }
            _ => Message::Noop,
        });

        let key = iced::keyboard::listen().map(|event| match event {
            KeyboardEvent::KeyPressed {
                physical_key,
                modifiers,
                ..
            } => detect_pressed(physical_key, modifiers)
                .map(Message::ShortcutPressed)
                .unwrap_or(Message::Noop),
            _ => Message::Noop,
        });

        // Search-prediction keyboard navigation. These fire on every key
        // press regardless of focus; the update handlers no-op unless
        // the prediction dropdown is actually open.
        let search_keys = iced::event::listen_with(|event, _status, _window| match event {
            iced::Event::Keyboard(KeyboardEvent::KeyPressed { key, .. }) => match key {
                iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowUp) => {
                    Some(Message::SearchPredictMove(-1))
                }
                iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowDown) => {
                    Some(Message::SearchPredictMove(1))
                }
                iced::keyboard::Key::Named(iced::keyboard::key::Named::Enter) => {
                    Some(Message::SearchPredictCommit)
                }
                iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape) => {
                    Some(Message::SearchPredictDismiss)
                }
                _ => None,
            },
            _ => None,
        });

        // Only run background Tokio interval timers when state actually needs
        // them, so an idle archive consumes zero periodic timer wakeups.
        let tick = if self.progress_tick_active() {
            iced::time::every(Duration::from_millis(250)).map(|_| Message::TickProgress)
        } else {
            Subscription::none()
        };

        // Only run the animation ticker when something needs it. A constant
        // 60 Hz update forces a full view rebuild every frame, which makes
        // scrolling and typing feel sluggish on large archives. The
        // empty-archive idle screen is cheap to redraw, so the breathing
        // icon may keep the ticker alive there.
        let anim_tick = if self.animator.running_count() > 0
            || self.toast.is_some()
            || self.toast_reveal_text.is_some()
            || self.viewer_load.is_some()
            || self
                .agr_playback
                .as_ref()
                .is_some_and(|playback| playback.pending)
            || self
                .compare_state
                .as_ref()
                .is_some_and(|state| state.report.is_none())
            || self.has_active_progress()
            || self.autoscroll_momentum.is_active()
            || (self.editor.archives().is_empty() && self.config.motion_enabled)
        {
            iced::time::every(Duration::from_millis(16)).map(Message::AnimationTick)
        } else {
            Subscription::none()
        };

        let debounce = if self.debounce_tick_active() {
            iced::time::every(Duration::from_millis(150)).map(|_| Message::DebounceTick)
        } else {
            Subscription::none()
        };

        // `FileDropped` is observed directly by the root `file_drop_catcher`
        // widget so large multi-file drops bypass the bounded subscription
        // channel and arrive in a single synchronous batch.
        let window = iced::window::events().map(|(id, event)| match event {
            iced::window::Event::CloseRequested => Message::WindowCloseRequested(id),
            iced::window::Event::Resized(_) => Message::WindowChrome(ChromeMessage::Resized),
            _ => Message::Noop,
        });

        let autoscroll_start = iced::event::listen_with(|event, status, _window| match event {
            iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                Some(Message::PointerMoved(position))
            }
            // The native Scrollable captures a valid MMB autoscroll request.
            // Only then mirror its state and show the notice; an MMB click on
            // another control must not claim that table autoscroll started.
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Middle))
                if matches!(status, iced::event::Status::Captured) =>
            {
                Some(Message::AutoScrollStarted)
            }
            _ => None,
        });

        let autoscroll_stop = if self.autoscroll {
            iced::event::listen_with(|event, _status, _window| match event {
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(button))
                    if button != iced::mouse::Button::Middle =>
                {
                    Some(Message::AutoScrollEnded)
                }
                iced::Event::Keyboard(KeyboardEvent::KeyPressed {
                    key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                    ..
                }) => Some(Message::AutoScrollEscape),
                iced::Event::Mouse(iced::mouse::Event::WheelScrolled { .. })
                | iced::Event::Keyboard(_) => Some(Message::AutoScrollEnded),
                _ => None,
            })
        } else {
            Subscription::none()
        };

        // While the tab divider is grabbed, track the cursor globally so
        // the drag keeps working once the pointer leaves the narrow grip.
        let tab_resize = if self.tab_resize_drag.is_some() {
            iced::event::listen_with(|event, _status, _window| match event {
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                    Some(Message::TabResizeMoved(position.x))
                }
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                )) => Some(Message::TabResizeEnded),
                _ => None,
            })
        } else {
            Subscription::none()
        };

        let animation_frames = if self.animation_frames_active() {
            iced::window::frames().map(Message::AnimationFrame)
        } else {
            Subscription::none()
        };

        let animation_keys = if self.animation_keyboard_active() {
            iced::keyboard::listen().map(|event| match event {
                KeyboardEvent::KeyPressed { key, .. } => match key {
                    iced::keyboard::Key::Named(iced::keyboard::key::Named::Space) => {
                        Message::AnimationTogglePlay
                    }
                    iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowLeft) => {
                        Message::AnimationStep(-1)
                    }
                    iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowRight) => {
                        Message::AnimationStep(1)
                    }
                    iced::keyboard::Key::Named(iced::keyboard::key::Named::Home) => {
                        Message::AnimationJumpToStart
                    }
                    iced::keyboard::Key::Named(iced::keyboard::key::Named::End) => {
                        Message::AnimationJumpToEnd
                    }
                    _ => Message::Noop,
                },
                _ => Message::Noop,
            })
        } else {
            Subscription::none()
        };

        Subscription::batch([
            mod_tracker,
            key,
            search_keys,
            tick,
            anim_tick,
            debounce,
            window,
            autoscroll_start,
            autoscroll_stop,
            tab_resize,
            animation_frames,
            animation_keys,
        ])
    }
}

impl App {
    pub fn view(&self) -> Element<'_, Message> {
        crate::ui::view::build(self)
    }

    pub fn menubar(&self) -> Element<'_, Message> {
        // The Recent menu is built from `iter_existing` so
        // dead links vanish without mutating the stored MRU list.
        // An empty list renders a single disabled "No recent files"
        // item so the user can see why the menu is empty.
        let recent_menu_items: Vec<Item<'_, Message, _, _>> =
            if self.config.recent_files.iter_existing().next().is_none() {
                vec![Item::new(iced::Element::from(
                    iced::widget::text(t::menu_recent_empty()).size(13),
                ))]
            } else {
                self.config
                    .recent_files
                    .iter_existing()
                    .enumerate()
                    .map(|(position, (_, entry))| {
                        let label = entry.menu_label(position + 1, 60);
                        let path = entry.path.clone();
                        Item::new(menu_button(label, Message::OpenRecent(path)))
                    })
                    .collect()
            };
        let recent_menu = Menu::new(recent_menu_items).max_width(320.0);

        let file_menu = dropdown(vec![
            (
                t::menu_file_new(menu_shortcut(Shortcut::New)),
                Message::NewArchive,
            ),
            (
                t::menu_file_open(menu_shortcut(Shortcut::Open)),
                Message::OpenArchive,
            ),
            (
                t::menu_file_save(menu_shortcut(Shortcut::Save)),
                Message::SaveArchive,
            ),
            (
                t::menu_file_save_as(menu_shortcut(Shortcut::SaveAs)),
                Message::SaveArchiveAs,
            ),
            (t::menu_file_pack(), Message::PackArchive),
            (t::menu_file_set_game_folder(), Message::PickGameFolder),
            (t::menu_file_reset_game_folder(), Message::ResetGameFolder),
            (
                t::menu_file_close_tab(menu_shortcut(Shortcut::Close)),
                Message::CloseSelectedArchive,
            ),
            (t::menu_file_sort_by(), Message::OpenSortManager),
        ]);

        let edit_menu = dropdown(vec![
            (
                t::menu_edit_import(menu_shortcut(Shortcut::Import)),
                Message::ImportFiles,
            ),
            (
                t::menu_edit_import_replace(menu_shortcut(Shortcut::ImportReplace)),
                Message::ImportReplaceFiles,
            ),
            (t::menu_edit_import_folder(), Message::ImportFolder),
            (
                t::menu_edit_export_all(menu_shortcut(Shortcut::ExportAll)),
                Message::ExportAll,
            ),
            (
                t::menu_edit_export_selected(menu_shortcut(Shortcut::ExportSelected)),
                Message::ExportSelected,
            ),
            (
                t::menu_edit_export_list(menu_shortcut(Shortcut::ExportEntryList)),
                Message::ExportEntryList,
            ),
            (
                t::menu_edit_compare_list(menu_shortcut(Shortcut::CompareWithList)),
                Message::CompareWithList,
            ),
            (t::menu_edit_load_agr(), Message::PickAgrFile),
        ]);

        let selection_menu = dropdown(vec![
            (
                t::menu_selection_all(menu_shortcut(Shortcut::SelectAll)),
                Message::SelectAll,
            ),
            (
                t::menu_selection_invert(menu_shortcut(Shortcut::InvertSelection)),
                Message::InvertSelection,
            ),
            (
                t::menu_selection_clear(menu_shortcut(Shortcut::ClearSelection)),
                Message::ClearSelection,
            ),
            (
                t::menu_selection_delete(menu_shortcut(Shortcut::Delete)),
                Message::DeleteSelected,
            ),
        ]);

        let option_items: Vec<(String, Message)> = ThemeMode::ALL
            .iter()
            .map(|mode| {
                let marker = if *mode == self.config.theme {
                    "● "
                } else {
                    "○ "
                };
                let label = format!("{marker}{}", theme_display_name(*mode));
                (label, Message::SetTheme(*mode))
            })
            .collect();

        let option_menu = dropdown(option_items);

        // The View menu contains application-wide interaction preferences.
        let view_toggle = |on: bool| if on { "● " } else { "○ " };
        let mut view_items = vec![
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.always_on_top),
                    t::menu_view_always_on_top()
                ),
                Message::ToggleAlwaysOnTop(!self.config.always_on_top),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.show_navigation_gizmo),
                    t::menu_view_navigation_gizmo()
                ),
                Message::SetNavigationGizmoVisible(!self.config.show_navigation_gizmo),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.show_search_bar),
                    t::menu_view_search_bar()
                ),
                Message::ToggleSearchBar(!self.config.show_search_bar),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.search_selection_context),
                    t::menu_view_search_selection_context()
                ),
                Message::ToggleSearchSelectionContext(!self.config.search_selection_context),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.literal_file_types),
                    t::menu_view_literal_file_types()
                ),
                Message::ToggleLiteralFileTypes(!self.config.literal_file_types),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.compat_highlight_enabled),
                    t::menu_view_highlight_validator_rows()
                ),
                Message::SetCompatHighlight(!self.compat_highlight_enabled),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.context_selection_accumulates),
                    t::menu_view_context_accumulates()
                ),
                Message::ToggleContextAccumulate(!self.config.context_selection_accumulates),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.autoscroll_momentum_enabled),
                    t::menu_view_autoscroll_momentum()
                ),
                Message::ToggleAutoscrollMomentum(!self.config.autoscroll_momentum_enabled),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.motion_enabled),
                    t::menu_view_motion_effects()
                ),
                Message::ToggleMotionEffects(!self.config.motion_enabled),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.selection_pulse_enabled),
                    t::menu_view_selection_pulse()
                ),
                Message::ToggleSelectionPulse(!self.config.selection_pulse_enabled),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.click_ripple_enabled),
                    t::menu_view_click_ripples()
                ),
                Message::ToggleClickRipple(!self.config.click_ripple_enabled),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.config.icon_micro_motion_enabled),
                    t::menu_view_icon_micro_motion()
                ),
                Message::ToggleIconMicroMotion(!self.config.icon_micro_motion_enabled),
            ),
            (
                format!(
                    "{}{}",
                    view_toggle(self.animation_demo_active()),
                    t::menu_view_animation_demo()
                ),
                if self.animation_demo_active() {
                    Message::AnimationDemoExit
                } else {
                    Message::AnimationDemoStart
                },
            ),
        ];
        if self.file_association != AssociationState::Unsupported {
            let associated = self.file_association == AssociationState::Registered;
            view_items.push((
                format!(
                    "{}{}",
                    view_toggle(associated),
                    t::menu_view_explorer_association()
                ),
                Message::SetFileAssociation(!associated),
            ));
        }
        let view_menu = dropdown(view_items);

        let help_menu = dropdown(vec![
            (
                t::menu_help_check_updates(menu_shortcut(Shortcut::CheckUpdates)),
                Message::CheckUpdatesManual,
            ),
            (t::menu_help_repository(), Message::VisitRepository),
            (t::menu_help_about(), Message::ShowAbout),
        ]);

        // Languages are listed under their own names, so a user can find
        // theirs whatever the UI language is.
        let language = self.config.language;
        let language_marker = |setting| if language == setting { "● " } else { "○ " };
        let mut language_items = vec![(
            format!(
                "{}{}",
                language_marker(LanguageSetting::System),
                t::menu_language_system(crate::i18n::system_language().autonym())
            ),
            Message::SetLanguage(LanguageSetting::System),
        )];
        for choice in Language::SELECTABLE {
            let setting = LanguageSetting::Fixed(choice);
            language_items.push((
                format!("{}{}", language_marker(setting), choice.autonym()),
                Message::SetLanguage(setting),
            ));
        }
        if crate::i18n::pseudo_locale_enabled() {
            let setting = LanguageSetting::Fixed(Language::Pseudo);
            language_items.push((
                format!("{}{}", language_marker(setting), t::menu_language_pseudo()),
                Message::SetLanguage(setting),
            ));
        }
        let language_menu = dropdown(language_items);

        // Root labels fill the bar height so dropdowns open flush with its
        // bottom edge.
        fn menu_label(label: String) -> iced::Element<'static, Message> {
            container(fonts::header(label))
                .padding([0, 12])
                .height(iced::Length::Fill)
                .align_y(iced::Alignment::Center)
                .into()
        }
        // The Language menu keeps an icon so it stays recognizable after
        // switching to a language the user cannot read.
        let language_label: iced::Element<'static, Message> = container(
            iced::widget::row![
                icons::language().size(14),
                fonts::header(t::menu_language())
            ]
            .spacing(6)
            .align_y(iced::Alignment::Center),
        )
        .padding([0, 12])
        .height(iced::Length::Fill)
        .align_y(iced::Alignment::Center)
        .into();

        // Keep every menu one level deep: no `Item::with_menu` inside a
        // `Menu`. iced_aw 0.14.1's overlay `operate` indexes a submenu's state
        // tree even while that submenu is closed (the tree only exists while
        // it is open), so any widget operation that runs while its parent
        // menu is open panics. Every keyboard shortcut runs one (the focus
        // check in `begin_shortcut_focus_check`), as do `scroll_to` calls, so
        // a nested "Open Recent" crashed the app on Esc/Ctrl+O with File open.
        // That is why Recent is a root menu. Root menus are safe: their tree
        // exists whenever they are open. Before adding a submenu, check that
        // the iced_aw release in use fixed this (menu_bar_overlay.rs,
        // `operate`), then open the parent menu and press Esc to verify.
        let bar = MenuBar::new(vec![
            Item::with_menu(menu_label(t::menu_file()), file_menu),
            Item::with_menu(menu_label(t::menu_recent()), recent_menu),
            Item::with_menu(menu_label(t::menu_edit()), edit_menu),
            Item::with_menu(menu_label(t::menu_selection()), selection_menu),
            Item::with_menu(menu_label(t::menu_view()), view_menu),
            Item::with_menu(menu_label(t::menu_themes()), option_menu),
            Item::with_menu(menu_label(t::menu_help()), help_menu),
            Item::with_menu(language_label, language_menu),
        ])
        .height(iced::Length::Fill)
        // iced_aw keeps a menu open after an item is chosen unless told
        // otherwise; close it like a native menu bar does.
        .close_on_item_click_global(true)
        .close_on_background_click_global(true)
        // The bar sits on the title-bar gradient; iced_aw's default rounded
        // bar background would show as a pill under themes whose base color
        // differs from the gradient.
        .style(|theme, status| iced_aw::style::menu_bar::Style {
            bar_background: iced::Color::TRANSPARENT.into(),
            bar_border: iced::Border::default(),
            bar_shadow: iced::Shadow::default(),
            ..iced_aw::style::menu_bar::primary(theme, status)
        });

        let design = self.design();
        let (top, bottom) = design.menubar_gradient();
        let border = design.border();
        let bar_height = iced::Length::Fixed(title_bar::TITLE_BAR_HEIGHT);
        let chrome = iced::widget::row![
            title_bar::logo(),
            bar,
            title_bar::title_area(&design, self.window_title(), Message::WindowChrome),
            if self.modal_controls_visible() {
                // `title_bar::modal_controls` draws them above the modal.
                iced::widget::Space::new()
                    .width(iced::Length::Fixed(title_bar::CAPTION_BUTTONS_WIDTH))
                    .into()
            } else {
                title_bar::caption_buttons(&design, self.window_maximized, Message::WindowChrome)
            },
        ]
        .height(bar_height)
        .align_y(iced::Alignment::Center);
        iced::widget::Container::new(chrome)
            .width(iced::Length::Fill)
            .height(bar_height)
            .style(move |_| iced::widget::container::Style {
                background: Some(iced::Background::Gradient(iced::Gradient::Linear(
                    iced::gradient::Linear::new(0.0)
                        .add_stop(0.0, top)
                        .add_stop(1.0, bottom),
                ))),
                border: iced::Border {
                    color: border,
                    width: 0.0,
                    radius: 0.0.into(),
                },
                ..Default::default()
            })
            .into()
    }
}

/// Narrowest dropdown; menus grow past it to fit their longest label.
const MENU_WIDTH: f32 = 260.0;
/// Widest dropdown before labels wrap.
const MENU_MAX_WIDTH: f32 = 440.0;
/// Horizontal space around a label: menu padding (5 + 5), button padding
/// (10 + 10), the 16 px icon and its 6 px gap, plus slack for rounding.
const MENU_ITEM_CHROME: f32 = 60.0;

/// A dropdown sized to its longest label. Translations run up to half again
/// as long as English, so a fixed width either wraps them ("Экспортировать
/// выбранное (Ctrl + Shift + E)" broke onto two lines) or wastes space in
/// English. Labels are measured with the same shaper and font the menu
/// renders with.
fn dropdown<'a>(entries: Vec<(String, Message)>) -> Menu<'a, Message, iced::Theme, iced::Renderer> {
    let widest = entries
        .iter()
        .map(|(label, _)| menu_label_width(label))
        .fold(0.0, f32::max);
    let width = (widest + MENU_ITEM_CHROME).clamp(MENU_WIDTH, MENU_MAX_WIDTH);
    Menu::new(
        entries
            .into_iter()
            .map(|(label, message)| Item::new(menu_button(label, message)))
            .collect(),
    )
    .max_width(width)
}

/// Rendered width of a 14 px Inter label on one line.
pub(crate) fn menu_label_width(label: &str) -> f32 {
    use iced::advanced::text::Paragraph as _;
    iced::advanced::graphics::text::Paragraph::with_text(iced::advanced::Text {
        content: label,
        bounds: iced::Size::INFINITE,
        size: iced::Pixels(14.0),
        line_height: iced::widget::text::LineHeight::default(),
        font: fonts::INTER,
        align_x: iced::widget::text::Alignment::Default,
        align_y: iced::alignment::Vertical::Top,
        shaping: iced::widget::text::Shaping::Advanced,
        wrapping: iced::widget::text::Wrapping::None,
    })
    .min_width()
}

/// Shortcut text for a menu label. Non-breaking spaces keep a wrapped label
/// from splitting the shortcut itself ("(Ctrl +" / "D)").
fn menu_shortcut(shortcut: Shortcut) -> String {
    shortcut_display(shortcut).replace(' ', "\u{a0}")
}

/// Theme names for the menu. "Dark" and "Light" are translated; named
/// themes (Catppuccin Mocha, Tokyo Night...) are proper names. `as_str` stays
/// the settings.ini value.
fn theme_display_name(mode: ThemeMode) -> String {
    match mode {
        ThemeMode::System => t::theme_dark(),
        ThemeMode::Light => t::theme_light(),
        named => named.as_str().to_string(),
    }
}

fn open_export_folder(path: &std::path::Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

fn menu_button<'a>(label: String, message: Message) -> Element<'a, Message> {
    menu_button_with_icon(label, menu_icon(&message), message)
}

pub(crate) fn format_byte_count(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn format_folder_import_summary(summary: &FolderImportSummary) -> String {
    let (imported, skipped, failed) = (summary.imported, summary.skipped, summary.failed);
    let mut text = if summary.cancelled {
        t::toast_folder_import_cancelled(imported, skipped, failed)
    } else {
        t::toast_folder_import_done(imported, skipped, failed)
    };
    if summary.failed > 0 || !summary.details.is_empty() {
        text.push(' ');
        text.push_str(&t::toast_see_log());
    }
    text
}

fn menu_button_with_icon<'a>(
    label: String,
    icon: Element<'a, Message>,
    message: Message,
) -> Element<'a, Message> {
    iced::widget::button(w::icon_label(
        icon,
        fonts::body(label)
            .align_x(iced::alignment::Horizontal::Left)
            .width(iced::Length::Fill),
    ))
    .on_press(message)
    .width(iced::Length::Fill)
    .style(
        |theme: &iced::Theme, status: iced::widget::button::Status| {
            let palette = theme.extended_palette();
            let highlighted = matches!(
                status,
                iced::widget::button::Status::Hovered | iced::widget::button::Status::Pressed
            );
            let highlight = palette.background.strong.color;
            iced::widget::button::Style {
                background: if highlighted {
                    Some(highlight.into())
                } else {
                    None
                },
                text_color: if highlighted {
                    w::readable_text_color(highlight, palette.background.base.text)
                } else {
                    palette.background.base.text
                },
                ..iced::widget::button::Style::default()
            }
        },
    )
    .into()
}

fn menu_icon(message: &Message) -> Element<'static, Message> {
    let icon = match message {
        Message::NewArchive => icons::new_archive(),
        Message::OpenArchive | Message::OpenRecent(_) => icons::open_archive(),
        Message::SaveArchive | Message::SaveArchiveAsResult(_) | Message::SaveArchiveAs => {
            icons::save()
        }
        Message::PackArchive => icons::pack(),
        Message::CloseSelectedArchive => icons::close(),
        Message::OpenSortManager => icons::sort(),
        Message::ImportFiles | Message::ImportReplaceFiles => icons::import(),
        Message::ImportFolder | Message::PickGameFolder => icons::open_archive(),
        Message::ResetGameFolder => icons::refresh(),
        Message::ExportAll | Message::ExportSelected | Message::ExportEntryList => icons::export(),
        Message::CompareWithList => icons::search(),
        Message::SelectAll => icons::check(),
        Message::InvertSelection => icons::invert_selection(),
        Message::ClearSelection => icons::close(),
        Message::DeleteSelected => icons::delete(),
        Message::SetTheme(_) => icons::settings(),
        Message::SetLanguage(_) => icons::language(),
        Message::CheckUpdatesManual | Message::ShowAbout => icons::help(),
        Message::VisitRepository => icons::external_viewer(),
        _ => icons::generic_file(),
    };
    icon.size(16).into()
}

/// Runs the editor; `startup_file` (a path from the command line, e.g.
/// Explorer's "Open") is opened once the window is up.
pub fn run_app(config: Config, startup_file: Option<PathBuf>) -> iced::Result {
    let size: iced::Size = config.window.size.unwrap_or([1100.0, 720.0]).into();
    let level = if config.always_on_top {
        iced::window::Level::AlwaysOnTop
    } else {
        iced::window::Level::Normal
    };

    let boot_config = Arc::new(config);
    let boot_config_for_boot = Arc::clone(&boot_config);

    iced::application(
        move || {
            let cfg = (*boot_config_for_boot).clone();
            (
                App::new(cfg.clone()),
                App::startup_task(&cfg, startup_file.clone()),
            )
        },
        App::update,
        App::view,
    )
    .title(App::window_title)
    .theme(|state: &App| -> Option<Theme> { Some(state.theme()) })
    .subscription(App::subscription)
    .settings(iced::Settings {
        default_text_size: iced::Pixels(14.0),
        fonts: vec![
            crate::ui::fonts::INTER_FONT_BYTES.into(),
            crate::ui::fonts::BRICOLAGE_DISPLAY_FONT_BYTES.into(),
        ],
        ..iced::Settings::default()
    })
    .window(iced::window::Settings {
        icon: window_icon(),
        level,
        // The close button must not quit on its own: dirty archives get
        // an "unsaved changes" confirmation, and only then do we close
        // the window ourselves.
        exit_on_close_request: false,
        // The menu bar doubles as the title bar (see `ui::title_bar`).
        decorations: false,
        #[cfg(target_os = "windows")]
        platform_specific: iced::window::settings::PlatformSpecific {
            undecorated_shadow: true,
            ..Default::default()
        },
        ..iced::window::Settings::default()
    })
    .default_font(crate::ui::fonts::INTER)
    .window_size(size)
    .resizable(true)
    .centered()
    .run()
}

fn window_icon() -> Option<iced::window::Icon> {
    let bytes = include_bytes!("../../asset/logo/IMGEditorLogo.png");
    let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()?;
    let image = image.to_rgba8();
    let (width, height) = image.dimensions();
    iced::window::icon::from_rgba(image.into_raw(), width, height).ok()
}

#[allow(dead_code)]
fn _force_space_use(_: Space) {}

/// Encoder options for the interactive converter dialogs: the
/// high-quality DXT flag maps onto cluster fit (range fit is the default).
fn replace_encode_options(high_quality: bool) -> crate::compat::encode::EncodeOptions {
    crate::compat::encode::EncodeOptions {
        dxt_quality: if high_quality {
            crate::compat::encode::DxtQuality::High
        } else {
            crate::compat::encode::DxtQuality::Standard
        },
        dither: false,
        ..Default::default()
    }
}

/// One texture replacement: which texture of which entry, the image that
/// replaces it, and the target it is encoded for. Kept by the open dialog
/// so format and quality changes re-plan the same job.
#[derive(Clone)]
struct ReplaceJob {
    archive_index: usize,
    entry_index: usize,
    texture_index: usize,
    source_path: PathBuf,
    /// The entry's source (archive or loose file) for re-reading bytes.
    entry: crate::archive::EntryInfo,
    archive_path: Option<PathBuf>,
    target: &'static crate::compat::games::GameProfile,
    archive_name: String,
}

impl ReplaceJob {
    fn from_state(state: &ReplaceState) -> Self {
        Self {
            archive_index: state.archive_index,
            entry_index: state.entry_index,
            texture_index: state.texture_index,
            source_path: state.source_path.clone(),
            entry: state.entry.clone(),
            archive_path: state.archive_path.clone(),
            target: state.target,
            archive_name: state.archive_name.clone(),
        }
    }

    /// Plans on a blocking thread (decoding and encoding are CPU-bound) and
    /// reports the result through `done`. `source_mmap` is passed only for the
    /// duration of this short-lived task (never stored in `ReplaceState`) so
    /// an open dialog can never hold the file mapping across an in-place save.
    fn plan_task(
        self,
        source_mmap: Option<Arc<memmap2::Mmap>>,
        format: Option<crate::compat::encode::EncodeFormat>,
        options: crate::compat::encode::EncodeOptions,
        done: impl FnOnce(Box<Result<ReplacePlanReady, String>>) -> Message + Send + 'static,
    ) -> Task<Message> {
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    plan_replace(&self, source_mmap.as_deref(), format, options)
                })
                .await
                .unwrap_or_else(|error| Err(format!("task panicked: {error}")))
            },
            move |result| done(Box::new(result)),
        )
    }
}

/// Plan one texture replacement off the UI thread.
fn plan_replace(
    job: &ReplaceJob,
    source_mmap: Option<&memmap2::Mmap>,
    format: Option<crate::compat::encode::EncodeFormat>,
    options: crate::compat::encode::EncodeOptions,
) -> Result<ReplacePlanReady, String> {
    let path = &job.source_path;
    let bytes =
        std::fs::read(path).map_err(|error| format!("read {} failed: {error}", path.display()))?;
    let source_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("image")
        .to_string();
    let image = crate::compat::convert::decode_source_image_named(&bytes, &source_name)?;
    let entry_bytes = crate::parser::read_entry_bytes_with_source(
        &job.entry,
        job.archive_path.as_deref(),
        source_mmap,
    )
    .map_err(|error| error.to_string())?;
    let txd = crate::parser::txd::parse_txd(&entry_bytes)?;
    let old = txd
        .textures
        .get(job.texture_index)
        .ok_or_else(|| "this entry's texture list changed; reopen it".to_string())?;
    let before_rgba = old.decode_rgba().map_err(|error| error.to_string())?;
    let plan = crate::compat::convert::plan_import(
        &image,
        job.target,
        &job.archive_name,
        format,
        options,
    )?;
    Ok(ReplacePlanReady {
        archive_index: job.archive_index,
        entry_index: job.entry_index,
        texture_index: job.texture_index,
        source_path: job.source_path.clone(),
        source_name,
        texture_name: old.diffuse_name.to_string(),
        before: Some((old.width, old.height, Arc::new(before_rgba))),
        plan: CompactPlan(Arc::new(plan)),
        entry: job.entry.clone(),
        archive_path: job.archive_path.clone(),
        target: job.target,
        archive_name: job.archive_name.clone(),
    })
}

/// Plan a new single-texture TXD from an image, off the UI thread.
fn plan_txd_import(
    archive_index: usize,
    path: PathBuf,
    target: &'static crate::compat::games::GameProfile,
    archive_name: &str,
    format: Option<crate::compat::encode::EncodeFormat>,
    options: crate::compat::encode::EncodeOptions,
) -> Result<NewTxdPlanReady, String> {
    let bytes =
        std::fs::read(&path).map_err(|error| format!("read {} failed: {error}", path.display()))?;
    let source_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("image")
        .to_string();
    let image = crate::compat::convert::decode_source_image_named(&bytes, &source_name)?;
    let texture_name = std::path::Path::new(&source_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("texture")
        .to_string();
    let plan = crate::compat::convert::plan_import(&image, target, archive_name, format, options)?;
    Ok(NewTxdPlanReady {
        archive_index,
        source_path: path,
        source_name,
        texture_name,
        target,
        plan: CompactPlan(Arc::new(plan)),
    })
}

/// Plan converting every texture of the selected entries to the target
/// dialect, off the UI thread. Textures already native are skipped; selected
/// entries that aren't TXD containers are counted, not converted.
///
/// Receives only the selected entries (with their indices) plus the source
/// accessors, so the task never needs a full archive clone. Each entry's
/// TXD is parsed once — classification, planning, and apply all reuse it.
fn plan_bulk_entry(
    index: usize,
    entry: &EntryInfo,
    archive_path: Option<&std::path::Path>,
    source_mmap: Option<&memmap2::Mmap>,
    source_label: &str,
    target: &'static crate::compat::games::GameProfile,
    parallel_textures: bool,
) -> Option<BulkEntryPlan> {
    use crate::compat::games::{Verdict, classify_verdict};
    use crate::compat::raster::RasterProfile;

    let bytes =
        crate::parser::read_entry_bytes_with_source(entry, archive_path, source_mmap).ok()?;
    let txd = crate::parser::txd::parse_txd(&bytes).ok()?;

    let mut skipped_native = 0usize;
    let mut to_convert = Vec::new();
    for (texture_index, texture) in txd.textures.iter().enumerate() {
        let profile = RasterProfile::from_native(texture);
        if classify_verdict(target, &profile) == Verdict::Native {
            skipped_native += 1;
        } else {
            to_convert.push((texture_index, texture));
        }
    }
    if to_convert.is_empty() {
        return None;
    }

    let options = crate::compat::encode::EncodeOptions {
        // The bulk dialog lists counts, not pixels; skipping the
        // preview decode keeps big selections cheap.
        preview: false,
        ..Default::default()
    };
    let convert_one = |(texture_index, texture): &(usize, &crate::parser::txd::NativeTexture)| {
        crate::compat::convert::plan_conversion_for_texture(
            texture,
            target,
            source_label,
            None,
            options,
        )
        .map(|plan| {
            (
                *texture_index,
                texture.diffuse_name.to_string(),
                CompactPlan(Arc::new(plan)),
            )
        })
    };

    let outcomes: Vec<_> = if parallel_textures && to_convert.len() >= 2 {
        to_convert.par_iter().map(convert_one).collect()
    } else {
        to_convert.iter().map(convert_one).collect()
    };

    let mut textures = Vec::with_capacity(outcomes.len());
    let mut failed = 0usize;
    for outcome in outcomes {
        match outcome {
            Ok(planned) => textures.push(planned),
            Err(_) => failed += 1,
        }
    }
    if textures.is_empty() {
        return None;
    }
    Some(BulkEntryPlan {
        entry_index: index,
        file_name: entry.file_name.to_string(),
        entry: entry.clone(),
        textures,
        skipped_native,
        failed,
    })
}

struct FinishProgressOnDrop(crate::archive::ProgressInfo);

impl Drop for FinishProgressOnDrop {
    fn drop(&mut self) {
        if self.0.in_use() {
            self.0.finish();
        }
    }
}

fn plan_bulk_convert(
    archive_index: usize,
    archive_generation: u64,
    archive_path: Option<PathBuf>,
    source_mmap: Option<&memmap2::Mmap>,
    source_label: String,
    selected: &[(usize, EntryInfo)],
    target: &'static crate::compat::games::GameProfile,
) -> Result<BulkPlanReady, String> {
    let mut txd_selected: Vec<(usize, &EntryInfo)> = Vec::with_capacity(selected.len());
    let mut ignored_non_txd = 0usize;
    for (index, entry) in selected {
        if entry.file_name_lower.ends_with(".txd") {
            txd_selected.push((*index, entry));
        } else {
            ignored_non_txd += 1;
        }
    }

    let archive_path_ref = archive_path.as_deref();
    let entries: Vec<BulkEntryPlan> = if txd_selected.is_empty() {
        Vec::new()
    } else {
        // Fan out inside a bounded pool so peak transient memory stays capped
        // while still saturating multiple cores. Avoid a third nested par_iter
        // layer when outer TXD count already fills the 4-worker pool.
        let parallel_textures =
            txd_selected.len() < crate::compat::convert::BULK_CONVERT_MAX_WORKERS;
        crate::compat::convert::run_in_bounded_convert_pool(|| {
            if txd_selected.len() >= 2 {
                txd_selected
                    .par_iter()
                    .filter_map(|&(index, entry)| {
                        plan_bulk_entry(
                            index,
                            entry,
                            archive_path_ref,
                            source_mmap,
                            &source_label,
                            target,
                            parallel_textures,
                        )
                    })
                    .collect()
            } else {
                txd_selected
                    .iter()
                    .filter_map(|&(index, entry)| {
                        plan_bulk_entry(
                            index,
                            entry,
                            archive_path_ref,
                            source_mmap,
                            &source_label,
                            target,
                            true,
                        )
                    })
                    .collect()
            }
        })
    };

    Ok(BulkPlanReady {
        archive_index,
        archive_generation,
        source_label,
        source_path: archive_path,
        entries,
        selected_count: selected.len(),
        ignored_non_txd,
    })
}

/// Converted entry bytes, keyed by entry index.
type BulkPatches = Vec<(usize, Arc<Vec<u8>>)>;

/// Execute a bulk-conversion plan off the UI thread, reading each planned
/// entry from its snapshot instead of the live archive. All of an entry's
/// planned textures are spliced in one pass.
fn convert_bulk_entries(
    entries: &[BulkEntryPlan],
    archive_path: Option<&std::path::Path>,
    source_mmap: Option<&memmap2::Mmap>,
) -> Result<BulkPatches, String> {
    let splice_one = |entry_plan: &BulkEntryPlan| -> Result<(usize, Arc<Vec<u8>>), String> {
        let bytes = crate::parser::read_entry_bytes_with_source(
            &entry_plan.entry,
            archive_path,
            source_mmap,
        )
        .map_err(|error| error.to_string())?;
        let plans: Vec<(usize, &crate::compat::convert::ConversionPlan)> = entry_plan
            .textures
            .iter()
            .map(|(texture_index, _, plan)| (*texture_index, plan.0.as_ref()))
            .collect();
        let patched = crate::compat::convert::apply_replaces(&bytes, &plans)?;
        Ok((entry_plan.entry_index, Arc::new(patched)))
    };

    if entries.len() >= 4 {
        entries.par_iter().map(splice_one).collect()
    } else {
        entries.iter().map(splice_one).collect()
    }
}

/// Minimum raster count before a TXD preview catalog fans out over rayon.
/// Below this the fork/join overhead (~20-35 us) exceeds the serial decode,
/// unless the catalog has multiple large textures (>= 256k total pixels).
/// Retail catalogs with 18-44 rasters measured 3.3-3.8x faster in
/// `examples/benchmark_rayon_decode.rs`.
const TXD_PARALLEL_DECODE_MIN: usize = 8;
const TXD_PARALLEL_DECODE_MIN_PIXELS: u64 = 262_144;

/// Decode a TXD's rasters for the texture-preview catalog.
fn decode_txd_catalog(
    textures: &[crate::parser::txd::NativeTexture],
) -> Result<Vec<DecodedTexture>, String> {
    let fan_out = textures.len() >= TXD_PARALLEL_DECODE_MIN
        || (textures.len() >= 2
            && textures
                .iter()
                .map(|tex| u64::from(tex.width) * u64::from(tex.height))
                .sum::<u64>()
                >= TXD_PARALLEL_DECODE_MIN_PIXELS);
    if fan_out {
        textures.par_iter().map(decode_txd_texture).collect()
    } else {
        textures.iter().map(decode_txd_texture).collect()
    }
}

fn decode_txd_texture(tex: &crate::parser::txd::NativeTexture) -> Result<DecodedTexture, String> {
    let rgba = tex
        .decode_rgba()
        .map_err(|e| t::error_texture_decode(e.to_string()))?;
    Ok(DecodedTexture {
        name: tex.diffuse_name.to_string(),
        width: tex.width,
        height: tex.height,
        palette_colors: crate::parser::texture_decoder::palette_colors(&rgba),
        rgba,
        has_alpha: tex.has_alpha_channel(),
        format_name: tex.format_name().to_string(),
        mipmap_count: tex.num_mipmaps as u32,
        raster: Some(crate::compat::raster::RasterProfile::from_native(tex)),
        nif_format: None,
        handle: std::sync::OnceLock::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::EntryInfo;

    /// Every menu and context-menu label, in every language, fits on one line
    /// at the widest the dropdowns grow to. A translation that fails this
    /// wraps in the real menu; shorten it rather than raising the limit.
    #[test]
    fn menu_labels_fit_their_dropdowns_in_every_language() {
        iced::advanced::graphics::text::font_system()
            .write()
            .expect("font system")
            .load_font(std::borrow::Cow::Borrowed(fonts::INTER_FONT_BYTES));
        // The longest shortcut and autonym the menus ever show.
        let shortcut = menu_shortcut(Shortcut::ExportSelected);
        let args = [
            ("shortcut", shortcut.as_str()),
            ("language", "Português (Brasil)"),
        ];
        let mut too_wide = Vec::new();
        for language in Language::SELECTABLE {
            crate::i18n::set_language(language);
            for id in crate::i18n::t::MESSAGE_IDS {
                let (chrome, limit) = if id.starts_with("menu-")
                    && !matches!(
                        *id,
                        "menu-file"
                            | "menu-recent"
                            | "menu-edit"
                            | "menu-selection"
                            | "menu-view"
                            | "menu-themes"
                            | "menu-help"
                            | "menu-language"
                    ) {
                    // Toggle rows carry a "● " marker.
                    (MENU_ITEM_CHROME + menu_label_width("● "), MENU_MAX_WIDTH)
                } else if id.starts_with("context-") && *id != "context-more-selected" {
                    (
                        crate::ui::view::CONTEXT_MENU_CHROME,
                        crate::ui::view::CONTEXT_MENU_MAX_WIDTH,
                    )
                } else {
                    continue;
                };
                let label = crate::i18n::format_for_test(id, &args);
                let width = menu_label_width(&label) + chrome;
                if width > limit {
                    too_wide.push(format!("{language:?} {id}: {width:.0} > {limit}: {label}"));
                }
            }
        }
        crate::i18n::set_language(Language::English);
        assert!(
            too_wide.is_empty(),
            "labels would wrap:
{}",
            too_wide.join(
                "
"
            )
        );
    }

    fn test_app() -> App {
        let mut app = App::new(Config::default());
        // The first-run welcome modal gates shortcuts now; tests below
        // assume a normal workspace with no dialog open.
        app.show_welcome = false;
        // Never write the user's real settings.ini from a test.
        app.config_persist_enabled = false;
        app
    }

    fn first_target(app: &App) -> ArchiveTarget {
        ArchiveTarget::from_archive(0, &app.editor.archives()[0])
    }

    fn test_app_with_entries() -> App {
        let mut app = test_app();
        app.editor.new_archive();
        let archive = app.editor.archives_mut().first_mut().unwrap();
        archive.entries.push(EntryInfo::new("first.dff"));
        archive.entries.push(EntryInfo::new("second.txd"));
        archive.update_selected_list("", false);
        app
    }

    #[test]
    fn loose_agr_stem_pairs_with_archive_model() {
        let entries = vec![
            EntryInfo::new("first.dff"),
            EntryInfo::new("PLAYER.nif"),
            EntryInfo::new("Grappler.nif"),
        ];
        // C_Player.agr -> PLAYER.nif through the suffix rule.
        assert_eq!(find_agr_model_entry(&entries, "C_Player.agr"), Some(1));
        // Grap.agr -> Grappler.nif through the substring rule.
        assert_eq!(find_agr_model_entry(&entries, "Grap.agr"), Some(2));
    }

    #[test]
    fn texture_tab_follows_the_played_model_while_an_agr_replays() {
        let mut app = test_app_with_entries();
        let archive = &app.editor.archives()[0];
        app.agr_playback = Some(AgrPlayback {
            archive_index: 0,
            archive_name: archive.file_name.clone(),
            archive_generation: archive.generation(),
            agr_entry: Some(0),
            agr_path: None,
            hxd_record: None,
            hxd_source: String::new(),
            model_entry: 1,
            models: Vec::new(),
            last_clip_name: None,
            pending: false,
            pending_label: String::new(),
            available_ifps: Vec::new(),
        });

        // The played model stands in for the animation row ...
        assert_eq!(app.agr_texture_follow(0, 0), Some(1));
        // ... while any other selection keeps its own textures.
        assert_eq!(app.agr_texture_follow(0, 1), None);
        // A stale generation (entry list changed under the playback) voids
        // the follow instead of resolving a shifted entry index.
        app.editor.archives_mut()[0].invalidate_entry_caches_keeping_report();
        assert_eq!(app.agr_texture_follow(0, 0), None);
    }

    #[test]
    fn agr_cache_hit_installs_without_a_reparse() {
        let mut app = test_app_with_entries();
        let (model, library) = crate::inspector::animation::fixtures::parent_child_prop();
        let model = Arc::new(model);
        let library = Arc::new(library);
        let path = PathBuf::from("C:/Anim/test.agr");
        let archive = &app.editor.archives()[0];
        app.agr_cache.insert(
            (
                archive.file_name.clone(),
                archive.generation(),
                AgrCacheSource::Path(path.clone()),
                0,
            ),
            Arc::new(AgrCached {
                model: Arc::clone(&model),
                library: Arc::clone(&library),
                summary: "test.agr on first.dff (2 clips)".to_string(),
                models: Vec::new(),
            }),
        );
        app.agr_serial += 1;
        let serial = app.agr_serial;

        let messages = drain_task(app.update(Message::ViewerAgrLoadRequest {
            archive_index: 0,
            agr_entry: None,
            agr_path: Some(path),
            model_entry: 0,
            hxd_record: None,
            hxd_source: String::new(),
            serial,
        }));

        // The hit path answers synchronously with the cached pair.
        let Message::ViewerAgrLoadCompleted {
            serial: completed,
            result: Ok(outcome),
        } = &messages[0]
        else {
            panic!("expected a cached completion, got {:?}", messages.first());
        };
        assert_eq!(*completed, serial);
        assert!(Arc::ptr_eq(&outcome.model, &model));
        assert!(Arc::ptr_eq(&outcome.library, &library));

        for message in messages {
            let _ = app.update(message);
        }
        let playback = app.agr_playback.as_ref().expect("playback retained");
        assert!(!playback.pending);
        let installed = app
            .viewer3d_handle
            .animation_session(|session| Arc::ptr_eq(&session.asset, &model));
        assert_eq!(installed, Some(true));
    }

    #[test]
    fn agr_cache_miss_failure_clears_the_pending_playback() {
        let mut app = test_app_with_entries();
        app.agr_serial += 1;
        let serial = app.agr_serial;

        // No cache entry and no archive backing file: the spawned parse
        // fails, and the failed completion must drop the pending playback.
        let messages = drain_task(app.update(Message::ViewerAgrLoadRequest {
            archive_index: 0,
            agr_entry: Some(0),
            agr_path: None,
            model_entry: 0,
            hxd_record: None,
            hxd_source: String::new(),
            serial,
        }));

        assert!(matches!(
            messages.as_slice(),
            [Message::ViewerAgrLoadCompleted {
                serial: s,
                result: Err(_),
            }] if *s == serial
        ));
        for message in messages {
            let _ = app.update(message);
        }
        assert!(app.agr_playback.is_none());
    }

    #[test]
    fn bulk_convert_uses_the_user_selection_not_the_display_rows() {
        let mut app = test_app();
        app.editor.new_archive();
        // A real VC-target TXD carrying a DXT5 raster (not the VC dialect),
        // so the planner has something to convert when it is selected.
        let rgba = vec![128u8; 4 * 4 * 4];
        let encoded = crate::compat::encode::encode_texture(
            &rgba,
            4,
            4,
            crate::compat::encode::EncodeFormat::Dxt5,
            9,
            Default::default(),
        )
        .expect("encode fixture");
        let native = crate::parser::txd_writer::native_from_encoded(&encoded, 9, "tex", "");
        let txd = crate::parser::txd_writer::single_texture_txd(
            native,
            crate::compat::convert::target_rw_version(
                crate::compat::convert::writable_target("vc").unwrap(),
            ),
        );
        let archive = app.editor.archives_mut().first_mut().unwrap();
        archive.target_game = Some("vc");
        archive.entries.push(EntryInfo::new("first.dff"));
        let mut txd_entry = EntryInfo::new("converted.txd");
        txd_entry.override_bytes = Some(std::sync::Arc::new(txd));
        archive.entries.push(txd_entry);
        archive.update_selected_list("", false);

        // Nothing selected: the request must refuse instead of planning the
        // whole visible list (the old code read the display-row list here).
        let _ = app.update(Message::BulkConvertRequested);
        assert_eq!(
            app.toast.as_deref(),
            Some("Select the entries to convert first.")
        );

        // A DFF-only selection explains itself instead of claiming the
        // textures are "already native".
        app.editor.select_entry(0, false, false);
        let messages = drain_task(app.update(Message::BulkConvertRequested));
        let [Message::BulkConvertPlanned(planned)] = messages.as_slice() else {
            panic!("expected one planned message, got {messages:?}");
        };
        let Ok(ready) = &**planned else {
            panic!("planning failed: {:?}", planned.as_ref().as_ref().err());
        };
        assert!(ready.entries.is_empty());
        assert_eq!(ready.ignored_non_txd, 1);
        assert_eq!(ready.selected_count, 1);
        let _ = app.update(messages.into_iter().next().unwrap());
        assert_eq!(
            app.toast.as_deref(),
            Some(
                "Only TXD entries can be converted - none of the selected entries are TXD texture containers."
            )
        );
        assert!(app.pending_bulk.is_none());

        // A mixed selection converts the TXD and reports the ignored DFF.
        app.editor.select_entry(1, false, true);
        let messages = drain_task(app.update(Message::BulkConvertRequested));
        let [Message::BulkConvertPlanned(planned)] = messages.as_slice() else {
            panic!("expected one planned message, got {messages:?}");
        };
        let Ok(ready) = &**planned else {
            panic!("planning failed: {:?}", planned.as_ref().as_ref().err());
        };
        assert_eq!(ready.entries.len(), 1);
        assert_eq!(ready.entries[0].textures.len(), 1);
        assert_eq!(ready.ignored_non_txd, 1);
        let _ = app.update(messages.into_iter().next().unwrap());
        let state = app.pending_bulk.as_ref().expect("dialog opens");
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.ignored_non_txd, 1);
    }

    #[test]
    fn texture_fullscreen_closes_with_the_dialog() {
        let mut app = test_app();
        app.editor.new_archive();
        app.pending_new_txd = Some(NewTxdState {
            archive_index: 0,
            source_path: PathBuf::from("C:/tmp/x.dds"),
            source_name: "x.dds".to_string(),
            texture_name: "x".to_string(),
            target: &crate::compat::games::GTA3,
            chooser: crate::compat::encode::EncodeFormat::Rgb888,
            high_quality: false,
            plan: tiny_plan(&crate::compat::games::GTA3),
            preview_handle: iced::widget::image::Handle::from_rgba(1, 1, vec![0; 4]),
            after_handle: iced::widget::image::Handle::from_rgba(1, 1, vec![0; 4]),
            planning: false,
        });

        let _ = app.update(Message::OpenTextureFullscreen(TextureSnapshot {
            handle: app.pending_new_txd.as_ref().unwrap().after_handle.clone(),
            width: 4,
            height: 4,
            label: "x.dds (4x4)".to_string(),
        }));
        assert!(app.texture_fullscreen.is_some());

        let _ = app.update(Message::CloseTextureFullscreen);
        assert!(app.texture_fullscreen.is_none());

        // Closing the dialog closes a still-open fullscreen view too, so
        // the full-resolution pixels never outlive the dialog state.
        let _ = app.update(Message::OpenTextureFullscreen(TextureSnapshot {
            handle: app.pending_new_txd.as_ref().unwrap().after_handle.clone(),
            width: 4,
            height: 4,
            label: "x.dds (4x4)".to_string(),
        }));
        let _ = app.update(Message::NewTxdCancelled);
        assert!(app.pending_new_txd.is_none());
        assert!(app.texture_fullscreen.is_none());
    }

    /// Run a task's side effects and collect the follow-up messages it
    /// would feed back into the runtime (mirrors what the real event loop
    /// does with `Task::done` values).
    fn drain_task(task: iced::task::Task<Message>) -> Vec<Message> {
        use iced::futures::StreamExt;

        let Some(stream) = iced_runtime::task::into_stream(task) else {
            return Vec::new();
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async move {
            stream
                .filter_map(|action| async move {
                    match action {
                        iced_runtime::Action::Output(message) => Some(message),
                        _ => None,
                    }
                })
                .collect::<Vec<_>>()
                .await
        })
    }

    #[test]
    fn compare_manifest_completion_installs_report_and_preserves_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("entries.compare");
        std::fs::write(&path, "first.dff\r\nmissing.col\r\nextra.txd").unwrap();

        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0]
            .entries
            .push(EntryInfo::new("extra.txd"));
        app.editor.archives_mut()[0].update_selected_list("", false);

        let messages = drain_task(app.update(Message::CompareManifestResult(Some(path))));
        assert_eq!(messages.len(), 1);
        for message in messages {
            let _ = app.update(message);
        }

        let state = app.compare_state.as_ref().expect("comparison state");
        let report = state.report.as_ref().expect("comparison report");
        assert_eq!(report.missing, ["missing.col"]);
        assert_eq!(report.archive_only, ["second.txd"]);
        assert!(state.case_sensitive);
    }

    #[test]
    fn stale_compare_completion_is_discarded_after_archive_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("entries.compare");
        std::fs::write(&path, "first.dff").unwrap();

        let mut app = test_app_with_entries();
        let task = app.update(Message::CompareManifestResult(Some(path)));
        app.editor.archives_mut()[0].invalidate_entry_caches();
        for message in drain_task(task) {
            let _ = app.update(message);
        }

        assert!(app.compare_state.is_none());
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("archive changed"))
        );
    }

    #[test]
    fn canceled_compare_cannot_replace_a_new_request_for_the_same_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("entries.compare");
        std::fs::write(&path, "first.dff").unwrap();

        let mut app = test_app_with_entries();
        let first_messages =
            drain_task(app.update(Message::CompareManifestResult(Some(path.clone()))));
        let _ = app.update(Message::CloseCompare);

        let second_task = app.update(Message::CompareManifestResult(Some(path)));
        assert!(
            app.compare_state
                .as_ref()
                .is_some_and(|state| state.report.is_none()),
            "the replacement request should still be loading"
        );

        for message in first_messages {
            let _ = app.update(message);
        }
        assert!(
            app.compare_state
                .as_ref()
                .is_some_and(|state| state.report.is_none()),
            "a canceled request must not clear or complete its replacement"
        );

        for message in drain_task(second_task) {
            let _ = app.update(message);
        }
        assert!(
            app.compare_state
                .as_ref()
                .is_some_and(|state| state.report.is_some())
        );
    }

    #[test]
    fn search_changed_updates_text_immediately() {
        let mut app = test_app();
        let _ = app.update(Message::SearchChanged("player".to_string()));
        assert_eq!(app.search, "player");
        assert!(app.filter_pending);
    }

    #[test]
    fn search_changed_no_op_for_same_value() {
        let mut app = test_app();
        app.search = "player".to_string();
        app.filter_pending = false;
        let _ = app.update(Message::SearchChanged("player".to_string()));
        assert!(!app.filter_pending);
    }

    #[test]
    fn debounce_tick_applies_pending_filter() {
        let mut app = test_app();
        app.editor.new_archive();
        app.search = "player".to_string();
        app.filter_pending = true;

        let _ = app.update(Message::DebounceTick);

        assert!(!app.filter_pending);
    }

    #[test]
    fn rename_input_updates_buffer_without_committing() {
        let mut app = test_app();
        let _ = app.update(Message::RenameInputChanged("player".to_string()));
        assert_eq!(app.rename_buffer, "player");
    }

    #[test]
    fn commit_rename_uses_buffer_and_clears_it() {
        let mut app = test_app();
        app.rename_buffer = "renamed".to_string();

        let _ = app.update(Message::CommitRename);

        assert!(app.rename_buffer.is_empty());
    }

    #[test]
    fn commit_rename_refuses_names_the_games_cannot_read() {
        let mut app = test_app_with_entries();
        app.editor.set_selected_entry(Some(0));
        app.rename_buffer = "модель.dff".to_string();

        let _ = app.update(Message::CommitRename);

        assert_eq!(app.editor.archives()[0].entries[0].file_name, "first.dff");
        assert_eq!(app.rename_buffer, "модель.dff");
        assert!(app.toast.is_some());
    }

    #[test]
    fn context_delete_targets_right_clicked_entry() {
        let mut app = test_app_with_entries();

        let _ = app.update(Message::EntryRightClicked(1));
        assert!(app.editor.archives()[0].entries[1].selected);

        let _ = app.update(Message::EntryContextAction(EntryAction::Delete));

        assert_eq!(app.editor.archives()[0].entries.len(), 1);
        assert_eq!(app.editor.archives()[0].entries[0].file_name, "first.dff");
    }

    #[test]
    fn moving_entries_invalidates_both_preview_caches_and_repairs_indices() {
        use crate::inspector::scene3d::{BaseOrientation, Scene};

        let mut app = test_app();
        app.editor.new_archive();
        {
            let source = app.editor.archives_mut().first_mut().unwrap();
            source.entries.push(EntryInfo::new("a.nif"));
            source.entries.push(EntryInfo::new("b.nif"));
            source.entries.push(EntryInfo::new("c.nif"));
            for entry in &mut source.entries {
                entry.override_bytes = Some(Arc::new(vec![1, 2, 3]));
            }
            source.entries[2].selected = true;
            source.update_selected_list("", false);
            source.texture_cache.insert(2, Arc::new(Vec::new()));
        }

        app.editor.new_archive();
        {
            let target = app.editor.archives_mut().get_mut(1).unwrap();
            target.entries.push(EntryInfo::new("target.nif"));
            target.update_selected_list("", false);
            target.texture_cache.insert(0, Arc::new(Vec::new()));
        }

        let source_name = app.editor.archives()[0].file_name.clone();
        let source_generation = app.editor.archives()[0].generation();
        app.scene_cache.insert(
            (source_name, source_generation, 2),
            Arc::new(Scene::empty(BaseOrientation::Yup)),
        );

        app.editor.select_archive(0);
        app.editor.set_selected_entry(Some(2));
        app.active_viewer_entry = Some((0, 2));
        app.viewer3d_handle
            .set_scene(Arc::new(Scene::empty(BaseOrientation::Yup)));

        app.move_entries_between_archives(0, 1, &[0]);

        let source = &app.editor.archives()[0];
        let target = &app.editor.archives()[1];
        assert_eq!(source.entries[0].file_name, "b.nif");
        assert_eq!(source.entries[1].file_name, "c.nif");
        assert!(
            target
                .entries
                .iter()
                .any(|entry| entry.file_name == "a.nif")
        );
        assert!(
            target
                .entries
                .iter()
                .any(|entry| entry.file_name == "target.nif")
        );
        assert_eq!(source.selected_indices.as_slice(), &[0, 1]);
        assert_eq!(source.display_row_of(0), Some(0));
        assert_eq!(source.display_row_of(1), Some(1));
        assert_eq!(app.editor.selected_entry(), Some(1));
        assert_eq!(app.active_viewer_entry, Some((0, 1)));
        assert!(app.viewer3d_handle.with(|inner| inner.scene.is_some()));
        assert_eq!(source.generation(), 1);
        assert_eq!(target.generation(), 1);
        assert!(source.texture_cache.is_empty());
        assert!(target.texture_cache.is_empty());
        assert!(app.scene_cache.is_empty());
        assert!(source.dirty);
        assert!(target.dirty);
    }

    #[test]
    fn open_3d_action_selects_model_tab_and_clears_stale_scene_target() {
        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0]
            .entries
            .push(EntryInfo::new("model.nif"));
        app.editor.archives_mut()[0].update_selected_list("", false);
        app.editor.select_entry(2, false, false);
        app.active_viewer_entry = Some((0, 0));

        let _ = app.update(Message::EntryContextAction(EntryAction::Render));

        assert_eq!(app.selected_inspector_tab, InspectorTab::Model3D);
        assert_eq!(app.active_viewer_entry, None);
        assert!(app.viewer3d_handle.with(|inner| inner.scene.is_none()));
        assert_eq!(
            app.viewer_load.as_ref().map(|load| load.target),
            Some((0, 2))
        );
        assert_eq!(
            app.viewer_load
                .as_ref()
                .map(|load| load.entry_name.as_str()),
            Some("model.nif")
        );
    }

    #[test]
    fn open_col_action_selects_model_tab_and_starts_scene_load() {
        let mut app = test_app();
        app.editor.new_archive();
        app.editor.archives_mut()[0]
            .entries
            .push(EntryInfo::new("collision.col"));
        app.editor.archives_mut()[0].update_selected_list("", false);
        app.editor.select_entry(0, false, false);

        let _ = app.update(Message::EntryContextAction(EntryAction::Render));

        assert_eq!(app.selected_inspector_tab, InspectorTab::Model3D);
        assert_eq!(
            app.viewer_load
                .as_ref()
                .map(|load| load.entry_name.as_str()),
            Some("collision.col")
        );
    }

    #[test]
    fn open_texture_action_selects_texture_tab() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(1, false, false);

        let _ = app.update(Message::EntryContextAction(EntryAction::ViewTextures));

        assert_eq!(app.selected_inspector_tab, InspectorTab::Texture);
        assert_eq!(app.selected_texture, 0);
        assert!(!app.show_texture_uv);
    }

    #[test]
    fn alpha_blending_is_enabled_by_default_and_toggleable() {
        let mut app = test_app();
        assert!(app.viewer3d_handle.with(|inner| {
            inner
                .flags
                .contains(crate::inspector::scene3d::pipeline::RenderFlags::ALPHA_BLEND)
        }));

        let _ = app.update(Message::Viewer3dToggleAlphaBlend);
        assert!(!app.viewer3d_handle.with(|inner| {
            inner
                .flags
                .contains(crate::inspector::scene3d::pipeline::RenderFlags::ALPHA_BLEND)
        }));
    }

    #[test]
    fn sort_header_updates_chain_and_visible_order() {
        let mut app = test_app();
        app.editor.new_archive();
        let archive = app.editor.archives_mut().first_mut().unwrap();
        archive.entries.push(EntryInfo::new("small.dff"));
        archive.entries.push(EntryInfo::new("large.dff"));
        archive.entries.push(EntryInfo::new("middle.dff"));
        archive.entries[0].sector = 1;
        archive.entries[1].sector = 9;
        archive.entries[2].sector = 4;
        archive.update_selected_list("", false);

        let _ = app.update(Message::SortBy(SortColumn::Size));
        let archive = &app.editor.archives()[0];
        assert_eq!(archive.sort_chain.iter().next().unwrap().key, SortKey::Size);
        assert_eq!(archive.selected_indices.as_slice(), &[1, 2, 0]);

        let _ = app.update(Message::SortBy(SortColumn::Size));
        let archive = &app.editor.archives()[0];
        assert_eq!(
            archive.sort_chain.iter().next().unwrap().direction,
            SortDirection::Ascending
        );
        assert_eq!(archive.selected_indices.as_slice(), &[0, 2, 1]);

        let _ = app.update(Message::SortBy(SortColumn::Name));
        let archive = &app.editor.archives()[0];
        assert_eq!(archive.sort_chain.iter().next().unwrap().key, SortKey::Name);
        assert_eq!(archive.selected_indices.as_slice(), &[1, 2, 0]);
        assert_eq!(app.config.default_sort_chain, archive.sort_chain);
    }

    #[test]
    fn configured_sort_chain_is_inherited_by_new_archives() {
        let config = Config {
            default_sort_chain: SortChain::new(vec![SortPriority::new(
                SortKey::Size,
                SortDirection::Descending,
            )]),
            ..Config::default()
        };
        let mut app = App::new(config);

        app.editor.new_archive();

        let archive = &app.editor.archives()[0];
        assert_eq!(archive.sort_chain.iter().next().unwrap().key, SortKey::Size);
        assert_eq!(archive.sort.column, SortColumn::Size);
    }

    #[test]
    fn clicking_nif_while_viewing_3d_starts_the_selected_scene() {
        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0]
            .entries
            .push(EntryInfo::new("model.nif"));
        app.editor.archives_mut()[0].update_selected_list("", false);
        app.selected_inspector_tab = InspectorTab::Model3D;
        app.active_viewer_entry = Some((0, 0));
        let row = app.editor.archives()[0]
            .selected_indices
            .iter()
            .position(|&index| index == 2)
            .expect("model row");

        let _ = app.update(Message::EntryClicked(row));

        assert_eq!(app.editor.selected_entry(), Some(2));
        assert_eq!(app.selected_inspector_tab, InspectorTab::Model3D);
        assert_eq!(app.active_viewer_entry, None);
        assert_eq!(
            app.viewer_load.as_ref().map(|load| load.target),
            Some((0, 2))
        );
    }

    #[test]
    fn viewer_loading_phase_advances_only_while_the_selected_model_is_pending() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(0, false, false);
        assert_eq!(app.selected_entry_key(), Some((0, 0)));
        app.begin_viewer_load((0, 0), "first.dff".to_string());
        let start = std::time::Instant::now();

        let _ = app.update(Message::AnimationTick(start));
        let _ = app.update(Message::AnimationTick(start + Duration::from_millis(250)));

        assert!(
            app.viewer_load_phase > 0.0,
            "phase: {}, load state: {:?}",
            app.viewer_load_phase,
            app.viewer_load
        );
        assert!(app.viewer_load_phase < 1.0);
    }

    #[test]
    fn stale_viewer_completion_does_not_hide_the_newer_model_transition() {
        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0]
            .entries
            .push(EntryInfo::new("newer.nif"));
        app.editor.archives_mut()[0].update_selected_list("", false);
        app.editor.select_entry(2, false, false);
        app.begin_viewer_load((0, 2), "newer.nif".to_string());

        let _ = app.update(Message::Viewer3dLoadCompleted {
            archive_index: 0,
            entry_index: 0,
            generation: 0,
            result: Err("stale completion".to_string()),
            ide_map: None,
        });

        assert_eq!(
            app.viewer_load.as_ref().map(|load| load.target),
            Some((0, 2))
        );
    }

    #[test]
    fn matching_viewer_completion_clears_the_loading_transition() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(0, false, false);
        app.begin_viewer_load((0, 0), "first.dff".to_string());

        let _ = app.update(Message::Viewer3dLoadCompleted {
            archive_index: 0,
            entry_index: 0,
            generation: 0,
            result: Err("intentional failure".to_string()),
            ide_map: None,
        });

        assert!(app.viewer_load.is_none());
        assert_eq!(app.viewer_load_phase, 0.0);
    }

    #[test]
    fn stale_generation_completion_does_not_display_the_old_scene() {
        use crate::inspector::scene3d::{BaseOrientation, Scene};

        let mut app = test_app_with_entries();
        app.editor.select_entry(0, false, false);
        app.begin_viewer_load((0, 0), "first.dff".to_string());
        // Entries mutated while the load was in flight: generation 0 -> 1.
        app.editor.archives_mut()[0].invalidate_entry_caches();

        let _ = app.update(Message::Viewer3dLoadCompleted {
            archive_index: 0,
            entry_index: 0,
            generation: 0,
            result: Ok(Arc::new(Scene::empty(BaseOrientation::Yup))),
            ide_map: None,
        });

        // The stale scene must not resolve onto the entry index's new
        // data: no viewer scene, no cache backfill, and the loading
        // transition for this target is released.
        assert!(app.active_viewer_entry.is_none());
        assert_eq!(app.scene_cache.len(), 0);
        assert!(app.viewer_load.is_none());
    }

    #[test]
    fn closing_an_archive_drops_its_in_flight_placeholder() {
        let mut app = test_app_with_entries();
        let archive = &app.editor.archives()[0];
        let key = (archive.file_name.clone(), archive.generation(), 0);
        let scene_cache = Arc::clone(&app.scene_cache);
        let guard = match scene_cache.get_value_or_guard(&key, Some(Duration::ZERO)) {
            GuardResult::Guard(guard) => guard,
            _ => panic!("fresh cache must yield a guard"),
        };
        app.begin_viewer_load((0, 0), "first.dff".to_string());

        let _ = app.update(Message::CloseSelectedArchive);

        // `retain` skips placeholders; the close must remove the key
        // explicitly so the late decode is discarded, not published.
        drop(guard);
        assert!(matches!(
            app.scene_cache
                .get_value_or_guard(&key, Some(Duration::ZERO)),
            GuardResult::Guard(_)
        ));
    }

    #[test]
    fn closing_archive_by_tab_index_repairs_selection() {
        let mut app = test_app();
        app.editor.new_archive();
        app.editor.new_archive();
        app.editor.select_archive(1);

        let _ = app.update(Message::CloseArchiveTab(0));

        assert_eq!(app.editor.archives().len(), 1);
        assert_eq!(app.editor.selected_archive(), Some(0));
    }

    #[test]
    fn placeholder_guard_publishes_atomically_and_blocks_duplicate_claims() {
        let cache: quick_cache::sync::Cache<u32, Arc<String>, quick_cache::UnitWeighter> =
            quick_cache::sync::Cache::new(4);
        match cache.get_value_or_guard(&1, Some(Duration::ZERO)) {
            GuardResult::Guard(guard) => {
                // While the guard is alive, a concurrent requester sees
                // the load in flight instead of claiming a second decode.
                assert!(matches!(
                    cache.get_value_or_guard(&1, Some(Duration::ZERO)),
                    GuardResult::Timeout
                ));
                guard
                    .insert(Arc::new("decoded".to_string()))
                    .expect("placeholder still in the cache");
            }
            _ => panic!("fresh cache must yield a guard"),
        }
        let published = cache.get(&1).expect("value must be published");
        assert_eq!(published.as_str(), "decoded");
    }

    #[test]
    fn scene_load_single_flights_duplicate_requests() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(0, false, false);
        let archive = &app.editor.archives()[0];
        let key = (archive.file_name.clone(), archive.generation(), 0);
        // Clone the Arc so the guard borrows the local handle, not `app`.
        let scene_cache = Arc::clone(&app.scene_cache);
        let guard = match scene_cache.get_value_or_guard(&key, Some(Duration::ZERO)) {
            GuardResult::Guard(guard) => guard,
            _ => panic!("fresh cache must yield a guard"),
        };

        let task = app.update(Message::Viewer3dRequestLoad {
            archive_index: 0,
            entry_index: 0,
        });
        assert!(
            matches!(drain_task(task).as_slice(), [Message::Noop]),
            "a load already in flight must not be duplicated"
        );
        drop(guard);
    }

    #[test]
    fn scene_load_failure_releases_the_placeholder_for_retry() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(0, false, false);
        let archive = &app.editor.archives()[0];
        let key = (archive.file_name.clone(), archive.generation(), 0);

        // The synthetic entry cannot be parsed: the task must report the
        // failure and release its placeholder so a retry can claim it.
        let task = app.update(Message::Viewer3dRequestLoad {
            archive_index: 0,
            entry_index: 0,
        });
        let messages = drain_task(task);
        assert!(matches!(
            messages.as_slice(),
            [Message::Viewer3dLoadCompleted { result: Err(_), .. }]
        ));
        assert!(app.scene_cache.get(&key).is_none());
        assert!(matches!(
            app.scene_cache
                .get_value_or_guard(&key, Some(Duration::ZERO)),
            GuardResult::Guard(_)
        ));
    }

    #[test]
    fn texture_decode_single_flights_duplicate_requests() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(0, false, false);
        let texture_cache = Arc::clone(&app.editor.archives()[0].texture_cache);
        let guard = match texture_cache.get_value_or_guard(&0, Some(Duration::ZERO)) {
            GuardResult::Guard(guard) => guard,
            _ => panic!("fresh cache must yield a guard"),
        };

        let messages = drain_task(app.decode_texture_entry(0));
        assert!(
            matches!(messages.as_slice(), [Message::Noop]),
            "a decode already in flight must not be duplicated"
        );
        drop(guard);
    }

    #[test]
    fn compatibility_validation_stores_report_and_toasts_summary() {
        use crate::compat::raster::Severity;
        use crate::compat::scan::ScanReport;

        let mut app = test_app_with_entries();
        let mut report = ScanReport {
            archive_path: "fixture.img".into(),
            archive_kind: "IMG v1".into(),
            entry_count: 3,
            target: Some("gta3"),
            ..ScanReport::default()
        };
        report.txd_entries = 2;
        report.textures = 5;
        report.class_counts.insert("DXT1".to_string(), 4);
        report
            .class_counts
            .insert("888 (32bpp storage)".to_string(), 1);
        report
            .verdicts
            .entry("gta3")
            .or_default()
            .insert("convertible (lossless)", 5);
        report.verdicts.entry("sa").or_default().insert("native", 4);
        report
            .verdicts
            .entry("sa")
            .or_default()
            .insert("supported", 1);
        report.anomaly_counts.insert("DIMS_NOT_POT", 2);
        report
            .anomaly_severity
            .insert("DIMS_NOT_POT", Severity::Error);

        let _ = app.update(Message::CompatibilityValidated {
            target: first_target(&app),
            generation: app.editor.archives()[0].generation(),
            result: Ok(report),
        });

        let archive = &app.editor.archives()[0];
        assert!(archive.compat_report.is_some(), "report stored");
        let stored = archive.compat_report.as_ref().unwrap();
        assert_eq!(stored.textures, 5);
        assert_eq!(stored.error_count(), 2);
        let toast = app.toast.as_deref().unwrap_or_default();
        assert!(
            toast.contains("Validated 2 TXDs (5 textures)"),
            "toast should summarize: {toast}"
        );
        assert!(
            toast.contains("2 errors"),
            "toast should count errors: {toast}"
        );
        assert!(
            toast.contains("for GTA III"),
            "toast names the target: {toast}"
        );
        assert!(
            app.toast_extended_duration,
            "the long summary needs the extended 6.5 s toast"
        );

        // Mutating entries invalidates the stored report.
        app.editor.archives_mut()[0].invalidate_entry_caches();
        assert!(app.editor.archives()[0].compat_report.is_none());
    }

    #[test]
    fn progress_tick_does_not_rearm_the_bar_from_zero() {
        // Regression: TickProgress compared the animated visual against
        // animator.get(), which reads 0.0 once the finished animation is
        // reaped — every tick re-armed a 0 -> current fill and the bar
        // glitched from empty to full repeatedly while a task ran.
        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0].progress.start();
        app.editor.archives_mut()[0].progress.set_percentage(0.98);

        // A tick with no registered animation must not start one from
        // zero: the visual baseline is the current value when idle.
        // (Re-arms while an animation is running continue from its
        // interpolated value by construction of animate_from_current.)
        let _ = app.update(Message::TickProgress);
        assert!(
            !app.animator.is_running(crate::ui::app::ANIM_PROGRESS),
            "idle tick must not re-arm the progress animation"
        );

        app.editor.archives_mut()[0].progress.finish();
    }

    #[test]
    fn validate_button_without_archive_toasts_guidance() {
        let mut app = test_app();
        let _ = app.update(Message::OpenValidatorPopup);
        assert_eq!(
            app.toast.as_deref(),
            Some("Open an archive first to validate it.")
        );
        assert!(!app.validator_popup_open);
    }

    #[test]
    fn compat_highlight_toggle_flips_the_flag() {
        let mut app = test_app_with_entries();
        assert!(app.compat_highlight_enabled);
        let _ = app.update(Message::SetCompatHighlight(false));
        assert!(!app.compat_highlight_enabled);
        let _ = app.update(Message::SetCompatHighlight(true));
        assert!(app.compat_highlight_enabled);
    }

    #[test]
    fn tab_resize_drag_tracks_deltas_and_clamps() {
        let mut app = test_app_with_entries();
        let start = app.archive_tab_width;

        let _ = app.update(Message::TabResizeStarted);
        assert!(app.tab_resize_drag.is_some());
        // First movement only anchors the drag; it must not jump the width
        // to the absolute cursor position.
        let _ = app.update(Message::TabResizeMoved(900.0));
        assert_eq!(app.archive_tab_width, start);

        // Deltas widen and compress the tabs, clamped at the bounds.
        let _ = app.update(Message::TabResizeMoved(940.0));
        assert_eq!(app.archive_tab_width, start + 40.0);
        let _ = app.update(Message::TabResizeMoved(0.0));
        assert_eq!(
            app.archive_tab_width,
            crate::config::ARCHIVE_TAB_WIDTH_MIN,
            "compression stops at the minimum"
        );
        let _ = app.update(Message::TabResizeMoved(10_000.0));
        assert_eq!(
            app.archive_tab_width,
            crate::config::ARCHIVE_TAB_WIDTH_MAX,
            "widening stops at the maximum"
        );

        // Releasing persists the width and ends the drag.
        let _ = app.update(Message::TabResizeEnded);
        assert!(app.tab_resize_drag.is_none());
        assert_eq!(
            app.config.archive_tab_width,
            crate::config::ARCHIVE_TAB_WIDTH_MAX
        );
        // Stray moves after release must not resize anything.
        let _ = app.update(Message::TabResizeMoved(0.0));
        assert_eq!(app.archive_tab_width, crate::config::ARCHIVE_TAB_WIDTH_MAX);
    }

    /// A tiny planned conversion for dialog-state tests.
    fn tiny_plan(target: &'static crate::compat::games::GameProfile) -> CompactPlan {
        let mut rgba = Vec::new();
        for i in 0..4u32 * 4 {
            rgba.extend([i as u8, 0, 0, 255]);
        }
        let image = crate::compat::convert::SourceImage {
            width: 4,
            height: 4,
            rgba,
            has_alpha: false,
            format_label: "test".to_string(),
            encoded_bytes: 64,
        };
        let plan = crate::compat::convert::plan_import(
            &image,
            target,
            "txd.img",
            None,
            crate::compat::encode::EncodeOptions::default(),
        )
        .expect("plan");
        CompactPlan(Arc::new(plan))
    }

    #[test]
    fn replace_applied_sets_the_override_and_dirties() {
        let mut app = test_app_with_entries();
        let task = app.update(Message::ReplaceApplied {
            target: first_target(&app),
            generation: app.editor.archives()[0].generation(),
            entry_index: 1,
            result: Ok(AppliedBytes(Arc::new(vec![1, 2, 3]))),
        });
        let archive = &app.editor.archives()[0];
        assert!(
            archive.entries[1].override_bytes.is_some(),
            "the converted bytes must become the entry override"
        );
        assert!(archive.dirty);
        assert_eq!(
            app.toast.as_deref(),
            Some("Texture replaced - save the archive to write it.")
        );
        let _ = drain_task(task);
    }

    #[test]
    fn new_txd_confirmed_adds_a_unique_entry() {
        let mut app = test_app_with_entries();
        let plan = tiny_plan(&crate::compat::games::GTA3);
        let state = |texture_name: &str| NewTxdState {
            archive_index: 0,
            source_path: PathBuf::from("x.png"),
            source_name: "x.png".to_string(),
            texture_name: texture_name.to_string(),
            target: &crate::compat::games::GTA3,
            chooser: plan.0.format,
            high_quality: false,
            plan: plan.clone(),
            preview_handle: iced::widget::image::Handle::from_rgba(4, 4, vec![0, 0, 0, 0]),
            after_handle: iced::widget::image::Handle::from_rgba(4, 4, vec![0, 0, 0, 0]),
            planning: false,
        };

        app.pending_new_txd = Some(state("MyTex"));
        let _ = app.update(Message::NewTxdConfirmed);
        assert!(
            app.editor.archives()[0]
                .entries
                .iter()
                .any(|entry| entry.file_name == "MyTex.txd" && entry.override_bytes.is_some()),
            "the new TXD entry must carry its bytes as an override"
        );
        let added = app.editor.archives()[0]
            .entries
            .iter()
            .find(|entry| entry.file_name == "MyTex.txd")
            .unwrap();
        assert!(
            added.sector > 0,
            "generated entries must carry a sector count or the size column shows 0 KB"
        );
        assert!(app.editor.archives()[0].dirty);

        let before = app.editor.archives()[0].entries.len();
        app.pending_new_txd = Some(state("MyTex"));
        let _ = app.update(Message::NewTxdConfirmed);
        assert_eq!(
            app.editor.archives()[0].entries.len(),
            before,
            "duplicate names must be rejected"
        );
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("already exists")),
            "{:?}",
            app.toast
        );
        assert!(
            app.pending_new_txd.is_some(),
            "a rejected name must keep the dialog open for a fix"
        );
    }

    #[test]
    fn converter_actions_without_a_usable_target_open_the_validator() {
        let mut app = test_app_with_entries();

        // No target: the import action explains and opens the picker.
        let _ = app.update(Message::ImportImageAsTxdRequested);
        assert!(app.validator_popup_open);
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("No target")),
            "{:?}",
            app.toast
        );

        // A stale/wrong target (Bully: no RenderWare writing) must not
        // dead-end either.
        app.validator_popup_open = false;
        app.editor.archives_mut()[0].target_game = Some("bully");
        let _ = app.update(Message::ImportImageAsTxdRequested);
        assert!(app.validator_popup_open);
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("Bully") && toast.contains("Validate")),
            "{:?}",
            app.toast
        );

        // The replace action routes the same way once a TXD is selected.
        app.validator_popup_open = false;
        app.editor.archives_mut()[0].target_game = None;
        app.editor.select_entry(1, false, false);
        let _ = app.update(Message::TextureReplaceRequested);
        assert!(app.validator_popup_open);
    }

    #[test]
    fn duplicate_converter_requests_are_ignored_while_planning() {
        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0].target_game = Some("sa");

        // Import: a second request while a plan runs would bump the
        // attempt and silently drop the running plan.
        app.new_txd_plan_in_flight = true;
        let attempt = app.new_txd_attempt;
        let _ = app.update(Message::ImportImageAsTxdRequested);
        assert_eq!(app.new_txd_attempt, attempt, "no new attempt may start");
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("already being prepared")),
            "{:?}",
            app.toast
        );

        // Replace: same guard.
        app.editor.select_entry(1, false, false);
        app.replace_plan_in_flight = true;
        let attempt = app.replace_attempt;
        let _ = app.update(Message::TextureReplaceRequested);
        assert_eq!(app.replace_attempt, attempt);
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("already being prepared")),
            "{:?}",
            app.toast
        );
    }

    #[test]
    fn plan_completion_releases_the_in_flight_guard() {
        let mut app = test_app_with_entries();

        app.new_txd_plan_in_flight = true;
        app.new_txd_attempt = 2;
        let _ = app.update(Message::NewTxdPlanned {
            attempt: 2,
            result: Box::new(Err("nope".to_string())),
        });
        assert!(!app.new_txd_plan_in_flight);

        app.replace_plan_in_flight = true;
        app.replace_attempt = 2;
        let _ = app.update(Message::ReplacePlanned {
            attempt: 2,
            result: Box::new(Err("nope".to_string())),
        });
        assert!(!app.replace_plan_in_flight);
    }

    #[test]
    fn stale_new_txd_plans_never_reopen_the_dialog() {
        let mut app = test_app_with_entries();
        let ready = || NewTxdPlanReady {
            archive_index: 0,
            source_path: PathBuf::from("x.png"),
            source_name: "x.png".to_string(),
            texture_name: "x".to_string(),
            target: &crate::compat::games::GTA3,
            plan: tiny_plan(&crate::compat::games::GTA3),
        };

        // After a confirm (or cancel) the attempt was bumped and no
        // dialog is open: a completion from the superseded attempt must
        // be dropped instead of re-instating it.
        app.new_txd_attempt = 7;
        assert!(app.pending_new_txd.is_none());
        let _ = app.update(Message::NewTxdPlanned {
            attempt: 6,
            result: Box::new(Ok(ready())),
        });
        assert!(
            app.pending_new_txd.is_none(),
            "a stale plan must not re-open the dialog"
        );

        // The live attempt still opens it.
        let _ = app.update(Message::NewTxdPlanned {
            attempt: 7,
            result: Box::new(Ok(ready())),
        });
        assert!(app.pending_new_txd.is_some());
    }

    #[test]
    fn cancelling_new_txd_invalidates_in_flight_plans() {
        let mut app = test_app_with_entries();
        app.new_txd_attempt = 3;
        app.pending_new_txd = Some(NewTxdState {
            archive_index: 0,
            source_path: PathBuf::from("x.png"),
            source_name: "x.png".to_string(),
            texture_name: "x".to_string(),
            target: &crate::compat::games::GTA3,
            chooser: crate::compat::encode::EncodeFormat::Rgb888,
            high_quality: false,
            plan: tiny_plan(&crate::compat::games::GTA3),
            preview_handle: iced::widget::image::Handle::from_rgba(4, 4, vec![0, 0, 0, 0]),
            after_handle: iced::widget::image::Handle::from_rgba(4, 4, vec![0, 0, 0, 0]),
            planning: true,
        });

        let _ = app.update(Message::NewTxdCancelled);
        assert!(app.pending_new_txd.is_none());
        assert_eq!(app.new_txd_attempt, 4);

        let ready = NewTxdPlanReady {
            archive_index: 0,
            source_path: PathBuf::from("x.png"),
            source_name: "x.png".to_string(),
            texture_name: "x".to_string(),
            target: &crate::compat::games::GTA3,
            plan: tiny_plan(&crate::compat::games::GTA3),
        };
        let _ = app.update(Message::NewTxdPlanned {
            attempt: 3,
            result: Box::new(Ok(ready)),
        });
        assert!(
            app.pending_new_txd.is_none(),
            "cancel must invalidate plans still in flight"
        );
    }

    #[test]
    fn stale_replace_refresh_does_not_reopen_after_cancel() {
        let mut app = test_app_with_entries();
        app.replace_attempt = 4;
        assert!(app.pending_replace.is_none());
        let _ = app.update(Message::ReplacePlanRefreshed {
            attempt: 3,
            result: Box::new(Err("stale".to_string())),
        });
        assert!(app.pending_replace.is_none());
        assert!(
            app.toast.is_none(),
            "a superseded failure must not toast either: {:?}",
            app.toast
        );
    }

    #[test]
    fn cancelled_pickers_release_their_flow_state() {
        let mut app = test_app_with_entries();

        // Cancelling the replace picker must not leave the request
        // armed, or every later replacement would be refused.
        app.replace_attempt = 1;
        app.replace_request = Some((0, 1));
        let _ = app.update(Message::ReplaceImagePicked {
            attempt: 1,
            path: None,
        });
        assert!(app.replace_request.is_none());

        // Cancelling the new-TXD picker releases the double-open guard.
        app.new_txd_attempt = 1;
        app.new_txd_picker_open = true;
        let _ = app.update(Message::NewTxdImagePicked {
            attempt: 1,
            path: None,
        });
        assert!(!app.new_txd_picker_open);
    }

    #[test]
    fn bulk_planned_opens_the_dialog_and_cancel_clears_it() {
        let mut app = test_app_with_entries();
        let archive = &app.editor.archives()[0];
        let ready = BulkPlanReady {
            archive_index: 0,
            archive_generation: archive.generation(),
            source_label: archive.file_name.clone(),
            source_path: archive.path.clone(),
            entries: vec![BulkEntryPlan {
                entry_index: 1,
                file_name: "second.txd".to_string(),
                entry: EntryInfo::new("second.txd"),
                textures: vec![(0, "tex".to_string(), tiny_plan(&crate::compat::games::GTA3))],
                skipped_native: 2,
                failed: 0,
            }],
            selected_count: 1,
            ignored_non_txd: 0,
        };
        let _ = app.update(Message::BulkConvertPlanned(Box::new(Ok(ready))));
        assert!(app.pending_bulk.is_some(), "the dialog must open");
        let _ = app.update(Message::BulkConvertCancelled);
        assert!(app.pending_bulk.is_none());
    }

    #[test]
    fn stale_bulk_plan_never_opens_the_dialog() {
        let mut app = test_app_with_entries();
        let archive = &app.editor.archives()[0];
        let ready = BulkPlanReady {
            archive_index: 0,
            archive_generation: archive.generation(),
            source_label: archive.file_name.clone(),
            source_path: archive.path.clone(),
            entries: Vec::new(),
            selected_count: 1,
            ignored_non_txd: 0,
        };
        app.editor.archives_mut()[0].invalidate_entry_caches();

        let _ = app.update(Message::BulkConvertPlanned(Box::new(Ok(ready))));

        assert!(app.pending_bulk.is_none());
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("archive changed"))
        );
    }

    #[test]
    fn bulk_convert_applied_sets_overrides_and_dirties() {
        let mut app = test_app_with_entries();
        let archive = &app.editor.archives()[0];
        let archive_generation = archive.generation();
        let source_label = archive.file_name.clone();
        let source_path = archive.path.clone();
        let _ = app.update(Message::BulkConvertApplied {
            target: first_target(&app),
            archive_index: 0,
            archive_generation,
            source_label,
            source_path,
            result: Ok(SavePatches(vec![(1, Arc::new(vec![7, 7, 7]))])),
        });
        assert!(app.editor.archives()[0].entries[1].override_bytes.is_some());
        assert!(app.editor.archives()[0].dirty);
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("Converted 1 entry -")),
            "{:?}",
            app.toast
        );
    }

    #[test]
    fn bulk_convert_discards_results_after_archive_mutation() {
        let mut app = test_app_with_entries();
        let archive = &app.editor.archives()[0];
        let archive_generation = archive.generation();
        let source_label = archive.file_name.clone();
        let source_path = archive.path.clone();
        app.editor.archives_mut()[0].invalidate_entry_caches();

        let _ = app.update(Message::BulkConvertApplied {
            target: first_target(&app),
            archive_index: 0,
            archive_generation,
            source_label,
            source_path,
            result: Ok(SavePatches(vec![(1, Arc::new(vec![7, 7, 7]))])),
        });

        assert!(app.editor.archives()[0].entries[1].override_bytes.is_none());
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("stale results were discarded"))
        );
    }

    #[test]
    fn save_gates_on_issues_and_confirm_clears_the_dialog() {
        use crate::compat::scan::ScanReport;

        let mut app = test_app_with_entries();
        {
            let archive = &mut app.editor.archives_mut()[0];
            archive.target_game = Some("gta3");
            let mut report = ScanReport::default();
            report
                .verdicts
                .entry("gta3")
                .or_default()
                .insert("unsupported", 3);
            report.textures = 3;
            archive.compat_report = Some(report);
        }

        // Issues present: the save pauses on the report dialog.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.img");
        let _ = app.begin_save(
            0,
            app.editor.archives()[0].clone(),
            path.clone(),
            crate::parser::ImgVersion::One,
            true,
        );
        assert!(app.pending_save.is_some(), "issues must gate the save");
        assert!(app.modal_open(), "the report gates shortcuts");

        // Confirming writes (the task completes with an outcome) and
        // clears the state.
        let messages = drain_task(app.update(Message::SaveCheckConfirmed));
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::SaveCompleted { .. })),
            "confirming must start the save: {messages:?}"
        );
        assert!(app.pending_save.is_none());
        assert!(
            !app.editor.archives()[0].progress.in_use(),
            "a finished save must release the progress slot (else the shield refuses later scans)"
        );

        // Cancelling keeps the archive untouched.
        app.pending_save = Some(PendingSave {
            target: first_target(&app),
            path,
            version: crate::parser::ImgVersion::One,
            remove_existing: true,
            issue: Some(crate::compat::save::SaveIssue::default()),
            fix: false,
        });
        let _ = app.update(Message::SaveCheckCancelled);
        assert!(app.pending_save.is_none());
        assert_eq!(app.toast.as_deref(), Some("Save cancelled."));
    }

    #[test]
    fn save_check_repair_toggle_plans_in_background_then_applies() {
        use crate::compat::raster::Severity;
        use crate::compat::scan::ScanReport;

        let mut app = test_app_with_entries();
        {
            let archive = &mut app.editor.archives_mut()[0];
            archive.target_game = Some("gta3");
            let mut report = ScanReport {
                textures: 1,
                ..ScanReport::default()
            };
            report.anomaly_counts.insert("CONTRADICTORY_DXT_HEADER", 1);
            report
                .anomaly_severity
                .insert("CONTRADICTORY_DXT_HEADER", Severity::Error);
            archive.compat_report = Some(report);
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.img");
        let _ = app.begin_save(
            0,
            app.editor.archives()[0].clone(),
            path.clone(),
            crate::parser::ImgVersion::One,
            true,
        );
        assert!(app.pending_save.is_some(), "a broken header must gate");
        assert!(
            app.pending_save.as_ref().unwrap().fix,
            "the repair default follows the fixable reports"
        );

        let _ = app.update(Message::SaveCheckFixToggled(false));
        assert!(!app.pending_save.as_ref().unwrap().fix);
        let _ = app.update(Message::SaveCheckFixToggled(true));
        assert!(app.pending_save.as_ref().unwrap().fix);

        // Confirming with repair returns a planning task first, and the plan
        // holds the archive so no other task can start underneath it.
        let planning = app.update(Message::SaveCheckConfirmed);
        assert!(app.archive_task_running(0));
        let _ = app.update(Message::PackArchive);
        assert_eq!(
            app.toast.as_deref(),
            Some(t::toast_operation_running().as_str())
        );
        let messages = drain_task(planning);
        let ready = messages
            .iter()
            .find(|message| matches!(message, Message::SaveFixesReady { .. }))
            .cloned()
            .expect("confirming with repair must plan before saving");
        assert!(app.pending_save.is_none());

        // Feeding the plan back starts the save; a synthetic entry has no
        // readable bytes, so the plan is empty and nothing is patched.
        let messages = drain_task(app.update(ready));
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::SaveCompleted { .. })),
            "the save must run after planning: {messages:?}"
        );
        for message in messages {
            let _ = app.update(message);
        }

        // A non-empty plan applies the overrides and dirties the archive.
        let patch = SavePatches(vec![(1, Arc::new(vec![9, 9, 9, 9]))]);
        let task = app.update(Message::SaveFixesReady {
            target: first_target(&app),
            generation: app.editor.archives()[0].generation(),
            patches: patch,
            path,
            version: crate::parser::ImgVersion::One,
            remove_existing: true,
        });
        assert!(app.editor.archives()[0].entries[1].override_bytes.is_some());
        assert!(
            app.editor.archives()[0].dirty,
            "a patch changes the archive"
        );
        let messages = drain_task(task);
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::SaveCompleted { .. })),
            "the patched archive must still save: {messages:?}"
        );
    }

    #[test]
    fn save_with_a_clean_report_skips_the_dialog() {
        use crate::compat::scan::ScanReport;

        let mut app = test_app_with_entries();
        {
            let archive = &mut app.editor.archives_mut()[0];
            archive.target_game = Some("gta3");
            let mut report = ScanReport::default();
            report
                .verdicts
                .entry("gta3")
                .or_default()
                .insert("native", 10);
            report.textures = 10;
            archive.compat_report = Some(report);
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.img");
        let task = app.begin_save(
            0,
            app.editor.archives()[0].clone(),
            path,
            crate::parser::ImgVersion::One,
            true,
        );
        assert!(
            app.pending_save.is_none(),
            "a clean save must not interrupt the user"
        );
        // The save still runs; the synthetic archive fails to write, but
        // the outcome must come back without any dialog.
        let messages = drain_task(task);
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::SaveCompleted { .. })),
            "clean save must proceed: {messages:?}"
        );
        assert!(
            !app.editor.archives()[0].progress.in_use(),
            "the progress slot must be released after a save"
        );
    }

    #[test]
    fn closing_a_dirty_archive_asks_before_discarding() {
        let mut app = test_app_with_entries();

        // Dirty: guarded.
        app.editor.archives_mut()[0].dirty = true;
        let _ = app.update(Message::CloseArchiveTab(0));
        assert!(matches!(app.pending_close, Some(PendingClose::Archive(0))));
        assert!(app.modal_open());
        assert_eq!(app.editor.archives().len(), 1, "still open while asking");

        // Cancel keeps it open.
        let _ = app.update(Message::CloseGuardCancel);
        assert!(app.pending_close.is_none());
        assert_eq!(app.editor.archives().len(), 1);

        // Discard closes it.
        let _ = app.update(Message::CloseArchiveTab(0));
        let _ = app.update(Message::CloseGuardDiscard);
        assert!(app.pending_close.is_none());
        assert!(app.editor.archives().is_empty());

        // Clean tabs close without asking.
        let mut app = test_app_with_entries();
        let _ = app.update(Message::CloseSelectedArchive);
        assert!(app.pending_close.is_none());
        assert!(app.editor.archives().is_empty());
    }

    #[test]
    fn quitting_with_dirty_archives_asks_before_closing_the_window() {
        let mut app = test_app_with_entries();
        let window = iced::window::Id::unique();

        // Clean: the close request passes straight through.
        let _ = app.update(Message::WindowCloseRequested(window));
        assert!(app.pending_close.is_none());

        // Dirty: guarded, and cancelling keeps the window.
        app.editor.archives_mut()[0].dirty = true;
        let _ = app.update(Message::WindowCloseRequested(window));
        assert!(matches!(app.pending_close, Some(PendingClose::Window(_))));
        let _ = app.update(Message::CloseGuardCancel);
        assert!(app.pending_close.is_none());
        assert_eq!(app.editor.archives().len(), 1);
    }

    /// A VER2 archive on disk with one 1-sector entry per name.
    fn write_v2_archive(path: &std::path::Path, names: &[&str]) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"VER2");
        bytes.extend_from_slice(&(names.len() as u32).to_le_bytes());
        for (index, name) in names.iter().enumerate() {
            bytes.extend_from_slice(&(index as u32 + 1).to_le_bytes());
            bytes.extend_from_slice(&1_u16.to_le_bytes());
            bytes.extend_from_slice(&0_u16.to_le_bytes());
            bytes.extend_from_slice(&crate::parser::encode_entry_name(name));
        }
        bytes.resize(2048, 0);
        for index in 0..names.len() {
            bytes.extend_from_slice(&[b'A' + index as u8; 2048]);
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn app_with_archives(dir: &std::path::Path, names: &[&str]) -> App {
        let mut app = test_app();
        for name in names {
            let path = dir.join(format!("{name}.img"));
            write_v2_archive(&path, &["entry.dff"]);
            assert!(
                app.editor
                    .add_opened_archive(ArchiveInfo::open(&path).unwrap())
            );
        }
        app
    }

    #[test]
    fn an_import_during_a_save_waits_and_lands_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_archives(dir.path(), &["mods"]);
        app.editor.archives_mut()[0].dirty = true;
        let loose = dir.path().join("loose");
        std::fs::create_dir(&loose).unwrap();
        let dropped = write_import_files(&loose, &["late.txd"]);

        let save = app.update(Message::SaveArchive);
        assert!(app.editor.archives()[0].progress.in_use());
        run_message_waves(
            &mut app,
            dropped.into_iter().map(Message::FilesDropped).collect(),
        );

        assert_eq!(entry_names(&app), ["entry.dff"], "nothing lands mid-save");
        assert_eq!(app.deferred_imports.len(), 1);
        assert_eq!(
            app.toast.as_deref(),
            Some(t::toast_import_waiting().as_str())
        );

        for message in drain_task(save) {
            let _ = app.update(message);
        }

        assert!(app.deferred_imports.is_empty());
        assert_eq!(entry_names(&app), ["entry.dff", "late.txd"]);
        assert!(
            app.editor.archives()[0].dirty,
            "the import after the save is unsaved"
        );
    }

    #[test]
    fn renaming_onto_another_entrys_name_is_refused() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(0, false, false);

        let _ = app.update(Message::StartRename);
        let _ = app.update(Message::RenameInputChanged("SECOND.txd".to_string()));
        let _ = app.update(Message::CommitRename);
        assert_eq!(entry_names(&app), ["first.dff", "second.txd"]);
        assert_eq!(
            app.toast.as_deref(),
            Some("Cannot rename: an entry with this name already exists")
        );

        // Changing only the case of the entry's own name is fine.
        let _ = app.update(Message::RenameInputChanged("FIRST.dff".to_string()));
        let _ = app.update(Message::CommitRename);
        assert_eq!(entry_names(&app), ["FIRST.dff", "second.txd"]);
    }

    #[test]
    fn edits_wait_for_rewriting_tasks_but_not_for_read_only_ones() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(0, false, false);
        let save = app.claim_archive_task(0, TaskKind::Rewrites).unwrap();

        let _ = app.update(Message::DeleteSelected);
        let _ = app.update(Message::EntryContextAction(EntryAction::Delete));
        let _ = app.update(Message::StartRename);
        assert_eq!(entry_names(&app), ["first.dff", "second.txd"]);
        assert!(!app.editor.archives()[0].entries[0].rename);
        assert_eq!(
            app.toast.as_deref(),
            Some(t::toast_operation_running().as_str())
        );

        // Releasing the claim (what handling the result does) frees edits;
        // an export or validation only reads, so it never blocks them.
        app.tasks_in_flight
            .retain(|task| Some(task.id) != save.task);
        app.editor.archives()[0].progress.finish();
        let _ = app.claim_archive_task(0, TaskKind::Reads).unwrap();
        let _ = app.update(Message::DeleteSelected);
        assert_eq!(entry_names(&app), ["second.txd"]);
    }

    #[test]
    fn the_claim_outlives_the_worker_until_its_result_is_handled() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_archives(dir.path(), &["mods"]);
        app.editor.archives_mut()[0].dirty = true;
        app.editor.select_entry(0, false, false);

        let messages = drain_task(app.update(Message::SaveArchive));
        // The worker is done and released `progress`, but the saved archive
        // has not been swapped in yet: an edit now would be overwritten.
        assert!(!app.editor.archives()[0].progress.in_use());
        let _ = app.update(Message::DeleteSelected);
        assert_eq!(entry_names(&app), ["entry.dff"]);

        for message in messages {
            let _ = app.update(message);
        }
        assert!(app.tasks_in_flight.is_empty());
        let _ = app.update(Message::DeleteSelected);
        assert!(app.editor.archives()[0].entries.is_empty());
    }

    #[test]
    fn an_import_issued_before_a_save_as_follows_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_archives(dir.path(), &["mods"]);
        let before = first_target(&app);
        let loose = dir.path().join("loose");
        std::fs::create_dir(&loose).unwrap();
        let loose = write_import_files(&loose, &["late.txd"]);
        let batch = crate::parser::prepare_import_batch(&loose, ImgVersion::Two);

        run_message_waves(
            &mut app,
            vec![Message::SaveArchiveAsResult(Some(
                crate::ui::dialogs::SaveArchiveChoice {
                    path: dir.path().join("renamed.img"),
                    version: ImgVersion::Two,
                },
            ))],
        );
        assert_eq!(
            app.editor.archives()[0].file_name,
            "renamed",
            "{:?}",
            app.toast
        );

        let _ = app.update(Message::ImportCompleted {
            target: before,
            checked: false,
            on_duplicate: None,
            result: Ok(batch),
        });
        assert!(
            entry_names(&app).iter().any(|name| name == "late.txd"),
            "the import must land on the renamed archive: {:?} / {:?}",
            entry_names(&app),
            app.toast
        );
    }

    #[test]
    fn an_import_for_a_closed_tab_never_lands_on_a_tab_reusing_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app();
        app.editor.new_archive();
        let closed = first_target(&app);
        let _ = app.close_archive_at(0);
        app.editor.new_archive();
        assert_eq!(
            app.editor.archives()[0].file_name,
            "Untitled",
            "the name is free again"
        );
        let loose = write_import_files(dir.path(), &["late.txd"]);

        let _ = app.update(Message::ImportCompleted {
            target: closed,
            checked: false,
            on_duplicate: None,
            result: Ok(crate::parser::prepare_import_batch(&loose, ImgVersion::One)),
        });

        assert!(app.editor.archives()[0].entries.is_empty());
        assert!(!app.editor.archives()[0].dirty);
        assert_eq!(
            app.toast.as_deref(),
            Some(t::toast_target_archive_closed().as_str())
        );
    }

    #[test]
    fn a_drop_during_the_pre_save_check_waits_instead_of_cancelling_the_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_archives(dir.path(), &["mods"]);
        app.editor.archives_mut()[0].target_game = Some("sa");
        app.editor.archives_mut()[0].dirty = true;
        let loose = dir.path().join("loose");
        std::fs::create_dir(&loose).unwrap();
        let dropped = write_import_files(&loose, &["late.txd"]);

        // No report yet: the save validates first.
        let validation = app.update(Message::SaveArchive);
        run_message_waves(
            &mut app,
            dropped.into_iter().map(Message::FilesDropped).collect(),
        );
        assert_eq!(entry_names(&app), ["entry.dff"], "the drop waits");
        let follow_up: Vec<Message> = drain_task(validation);
        run_message_waves(&mut app, follow_up);

        assert!(app.pending_save.is_none());
        let saved = ArchiveInfo::open(dir.path().join("mods.img")).unwrap();
        assert_eq!(saved.entries.len(), 1, "the save ran before the import");
        assert_eq!(entry_names(&app), ["entry.dff", "late.txd"]);
        assert!(
            app.editor.archives()[0].dirty,
            "the import after the save is unsaved"
        );
    }

    #[test]
    fn a_folder_import_lands_after_a_tab_to_its_left_closes() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_archives(dir.path(), &["left", "mods"]);
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let _ = write_import_files(&folder, &["new.txd"]);

        run_message_waves(&mut app, vec![Message::ImportFolderResult(Some(folder))]);
        assert!(app.pending_folder_import.is_some());
        let import = app.update(Message::ConfirmFolderImport(DuplicatePolicy::Skip));
        let _ = app.close_archive_at(0);
        for message in drain_task(import) {
            let _ = app.update(message);
        }

        assert_eq!(app.editor.archives()[0].file_name, "mods");
        assert_eq!(entry_names(&app), ["entry.dff", "new.txd"]);
    }

    #[test]
    fn a_new_archive_with_a_target_game_can_be_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app();
        app.editor.new_archive();
        app.editor.archives_mut()[0].target_game = Some("sa");
        let loose = write_import_files(dir.path(), &["skin.dff"]);
        run_message_waves(&mut app, vec![Message::ImportFilesResult(loose)]);

        run_message_waves(
            &mut app,
            vec![Message::SaveArchiveAsResult(Some(
                crate::ui::dialogs::SaveArchiveChoice {
                    path: dir.path().join("fresh.img"),
                    version: ImgVersion::One,
                },
            ))],
        );

        assert!(app.pending_save.is_none(), "{:?}", app.toast);
        assert_eq!(app.editor.archives()[0].file_name, "fresh");
        assert!(!app.editor.archives()[0].dirty);
        let saved = ArchiveInfo::open(dir.path().join("fresh.img")).unwrap();
        assert_eq!(saved.entries.len(), 1);
    }

    #[test]
    fn a_failed_pre_save_check_drops_the_waiting_save() {
        let mut app = test_app_with_entries();
        let target = first_target(&app);
        app.close_after_save = Some(target.clone());
        app.pending_save = Some(PendingSave {
            target: target.clone(),
            path: std::path::PathBuf::from("x.img"),
            version: ImgVersion::One,
            remove_existing: false,
            issue: None,
            fix: false,
        });
        assert!(app.modal_open());

        let _ = app.update(Message::CompatibilityValidated {
            target,
            generation: app.editor.archives()[0].generation(),
            result: Err("scan cancelled".to_string()),
        });

        assert!(app.pending_save.is_none());
        assert!(app.close_after_save.is_none());
        assert!(!app.modal_open(), "shortcuts must work again");
    }

    #[test]
    fn a_waiting_save_keeps_its_archive_when_another_tab_closes() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_archives(dir.path(), &["first", "second"]);
        app.editor.archives_mut()[1].target_game = Some("sa");
        app.editor.archives_mut()[1].dirty = true;

        // No report yet: the save validates first, then resumes.
        let validation = app.update(Message::SaveArchive);
        assert!(app.pending_save.is_some());
        let _ = app.close_archive_at(0);
        let follow_up: Vec<Message> = drain_task(validation);
        run_message_waves(&mut app, follow_up);

        assert!(app.pending_save.is_none());
        assert_eq!(app.editor.archives().len(), 1);
        assert_eq!(app.editor.archives()[0].file_name, "second");
        assert!(
            !app.editor.archives()[0].dirty,
            "the save must run for the tab it was started on: {:?}",
            app.toast
        );
    }

    #[test]
    fn a_closed_tabs_save_never_lands_on_the_reopened_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_archives(dir.path(), &["mods"]);
        app.editor.archives_mut()[0].dirty = true;
        let save = app.update(Message::SaveArchive);

        let _ = app.close_archive_at(0);
        let reopened = ArchiveInfo::open(dir.path().join("mods.img")).unwrap();
        assert!(app.editor.add_opened_archive(reopened));
        assert!(
            !app.archive_task_running(0),
            "the reopened tab is not busy with the closed tab's save"
        );
        app.editor.archives_mut()[0].entries[0].rename_for_version("kept.dff", ImgVersion::Two);

        for message in drain_task(save) {
            let _ = app.update(message);
        }
        assert_eq!(
            entry_names(&app),
            ["kept.dff"],
            "the reopened tab's own edit must survive the old save's result"
        );
        assert_eq!(app.toast.as_deref(), Some("The archive is no longer open."));
    }

    #[test]
    fn entries_moved_between_tabs_keep_their_bytes_and_get_free_names() {
        let dir = tempfile::tempdir().unwrap();
        let source_path = dir.path().join("source.img");
        let target_path = dir.path().join("target.img");
        write_v2_archive(&source_path, &["ENTRY.dff", "skin.dff"]);
        write_v2_archive(&target_path, &["entry.dff"]);
        let mut app = test_app();
        for path in [&source_path, &target_path] {
            assert!(
                app.editor
                    .add_opened_archive(ArchiveInfo::open(path).unwrap())
            );
        }

        app.move_entries_between_archives(0, 1, &[0, 1]);

        assert!(app.editor.archives()[0].entries.is_empty());
        assert_eq!(
            app.editor.archives()[1]
                .entries
                .iter()
                .map(|entry| entry.file_name.as_str())
                .collect::<Vec<_>>(),
            ["entry.dff", "ENTRY.dff.bak", "skin.dff"],
            "a name the target already uses (ignoring case) becomes a backup"
        );
        app.editor.select_archive(1);
        run_message_waves(&mut app, vec![Message::SaveArchive]);

        let reopened = ArchiveInfo::open(&target_path).unwrap();
        let data = |name: &str| {
            let entry = reopened
                .entries
                .iter()
                .find(|entry| entry.file_name == name)
                .unwrap();
            crate::parser::read_entry_data(&reopened, entry).unwrap()
        };
        assert!(data("entry.dff").iter().all(|&byte| byte == b'A'));
        assert!(
            data("ENTRY.dff.bak").iter().all(|&byte| byte == b'A'),
            "the source's first entry"
        );
        assert!(
            data("skin.dff").iter().all(|&byte| byte == b'B'),
            "moved entries must keep their own bytes, not read the target file at their old offset"
        );
    }

    #[test]
    fn save_as_refuses_a_file_open_in_another_tab() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_archives(dir.path(), &["first", "second"]);
        app.editor.select_archive(0);
        let before = std::fs::read(dir.path().join("second.img")).unwrap();

        let task = app.update(Message::SaveArchiveAsResult(Some(
            crate::ui::dialogs::SaveArchiveChoice {
                path: dir.path().join("SECOND.img"),
                version: ImgVersion::Two,
            },
        )));

        assert!(drain_task(task).is_empty(), "no save may start");
        assert_eq!(
            app.toast.as_deref(),
            Some("'second' is open in another tab. Close it before saving over that file.")
        );
        assert_eq!(
            std::fs::read(dir.path().join("second.img")).unwrap(),
            before
        );
    }

    #[test]
    fn backup_names_stay_unique_and_fit_the_name_field() {
        let taken: crate::collections::HashSet<compact_str::CompactString> =
            ["skin.dff", "skin.dff.bak"]
                .into_iter()
                .map(Into::into)
                .collect();
        assert_eq!(
            backup_entry_name("skin.dff", &taken, ImgVersion::Two),
            "skin.dff~2.bak"
        );
        let long = "a_very_long_name_123.dff";
        let backup = backup_entry_name(long, &Default::default(), ImgVersion::Two);
        assert!(backup.ends_with(".bak"));
        assert!(crate::parser::entry_name_problem(&backup, ImgVersion::Two).is_none());
    }

    #[test]
    fn a_save_lands_on_its_own_tab_when_another_tab_closes_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_archives(dir.path(), &["first", "second"]);
        app.editor.archives_mut()[1].dirty = true;

        let task = app.update(Message::SaveArchive);
        let _ = app.close_archive_at(0);
        for message in drain_task(task) {
            let _ = app.update(message);
        }

        assert_eq!(app.editor.archives().len(), 1);
        assert_eq!(app.editor.archives()[0].file_name, "second");
        assert!(!app.editor.archives()[0].dirty);
    }

    #[test]
    fn closing_the_saving_tab_never_hands_its_save_to_another_tab() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_archives(dir.path(), &["first", "second"]);
        app.editor.select_archive(0);
        app.editor.archives_mut()[0].dirty = true;

        let task = app.update(Message::SaveArchive);
        let _ = app.close_archive_at(0);
        for message in drain_task(task) {
            let _ = app.update(message);
        }

        assert_eq!(app.editor.archives().len(), 1);
        assert_eq!(
            app.editor.archives()[0].file_name,
            "second",
            "the tab that slid into slot 0 must not be replaced by the closed tab's save"
        );
        assert_eq!(app.toast.as_deref(), Some("The archive is no longer open."));
    }

    #[test]
    fn results_for_entries_that_changed_meanwhile_are_discarded() {
        let mut app = test_app_with_entries();
        let target = first_target(&app);
        let stale = app.editor.archives()[0].generation();
        app.editor.archives_mut()[0].invalidate_entry_caches_keeping_report();

        let _ = app.update(Message::ReplaceApplied {
            target: target.clone(),
            generation: stale,
            entry_index: 1,
            result: Ok(AppliedBytes(Arc::new(vec![1, 2, 3]))),
        });
        assert!(app.editor.archives()[0].entries[1].override_bytes.is_none());

        let _ = app.update(Message::CompatibilityValidated {
            target,
            generation: stale,
            result: Ok(crate::compat::scan::ScanReport::default()),
        });
        assert!(app.editor.archives()[0].compat_report.is_none());
        assert_eq!(
            app.toast.as_deref(),
            Some(t::toast_archive_changed_discarded().as_str())
        );
    }

    #[test]
    fn saving_or_packing_clears_the_unsaved_changes_guard() {
        // Issue #1 follow-up: replace > save (or pack) > close still asked
        // to save, because the saved archive came back marked dirty.
        for finish in [Message::SaveArchive, Message::PackArchive] {
            let dir = tempfile::tempdir().unwrap();
            let img = dir.path().join("mods.img");
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"VER2");
            bytes.extend_from_slice(&1_u32.to_le_bytes());
            bytes.extend_from_slice(&1_u32.to_le_bytes());
            bytes.extend_from_slice(&1_u16.to_le_bytes());
            bytes.extend_from_slice(&0_u16.to_le_bytes());
            bytes.extend_from_slice(&crate::parser::encode_entry_name("skin.dff"));
            bytes.resize(2048, 0);
            bytes.extend_from_slice(&[b'A'; 2048]);
            std::fs::write(&img, &bytes).unwrap();
            let loose = dir.path().join("loose");
            std::fs::create_dir(&loose).unwrap();
            let replacement = write_import_files(&loose, &["skin.dff"]);

            let mut app = test_app();
            assert!(
                app.editor
                    .add_opened_archive(ArchiveInfo::open(&img).unwrap())
            );
            run_message_waves(
                &mut app,
                vec![Message::ImportReplaceFilesResult(replacement)],
            );
            assert!(app.editor.archives()[0].dirty, "the replace is unsaved");

            run_message_waves(&mut app, vec![finish.clone()]);

            let archive = &app.editor.archives()[0];
            assert!(!archive.dirty, "{finish:?} must leave the archive clean");
            std::fs::remove_dir_all(&loose).unwrap();
            let saved = crate::parser::read_entry_data(archive, &archive.entries[0]).unwrap();
            assert!(
                saved.starts_with(b"skin.dff"),
                "{finish:?} must read the replacement from the archive, not the loose file"
            );
            let _ = app.update(Message::WindowCloseRequested(iced::window::Id::unique()));
            assert!(
                app.pending_close.is_none(),
                "closing after {finish:?} must not ask to save"
            );
        }
    }

    #[test]
    fn guard_save_closes_the_archive_after_a_successful_save() {
        use crate::compat::scan::ScanReport;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("guard.img");
        let mut img: Vec<u8> = Vec::new();
        img.extend_from_slice(b"VER2");
        img.extend_from_slice(&0_u32.to_le_bytes());
        img.resize(2048, 0);
        std::fs::write(&path, &img).unwrap();

        let mut app = test_app();
        let _ = app
            .editor
            .add_opened_archive(ArchiveInfo::open(&path).unwrap());
        {
            let archive = &mut app.editor.archives_mut()[0];
            archive.dirty = true;
            archive.target_game = Some("sa");
            let mut report = ScanReport::default();
            report.verdicts.entry("sa").or_default().insert("native", 1);
            report.textures = 1;
            archive.compat_report = Some(report);
        }

        let _ = app.update(Message::CloseArchiveTab(0));
        let task = app.update(Message::CloseGuardSave);
        assert_eq!(app.close_after_save, Some(first_target(&app)));
        let messages = drain_task(task);
        let saved = messages
            .iter()
            .find(|message| matches!(message, Message::SaveCompleted { .. }))
            .cloned()
            .expect("save must complete");
        // `Save` on a clean report saves silently and then closes.
        let _ = app.update(saved);
        assert!(app.close_after_save.is_none());
        assert!(
            app.editor.archives().is_empty(),
            "the archive must close after the guard's save"
        );
    }

    #[test]
    fn confirmed_quit_fades_out_before_closing_the_window() {
        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0].dirty = true;
        let window = iced::window::Id::unique();

        let _ = app.update(Message::WindowCloseRequested(window));
        assert!(matches!(app.pending_close, Some(PendingClose::Window(_))));

        // Discard does not close immediately: it starts the fade and
        // schedules the deadline that finally closes the window.
        let task = app.update(Message::CloseGuardDiscard);
        assert!(app.pending_close.is_none());
        assert_eq!(app.quitting, Some(window), "fade started");
        assert!(
            app.animator.is_running(crate::ui::app::ANIM_QUIT_FADE),
            "the fade animation must drive the overlay"
        );
        let messages = drain_task(task);
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::QuitFadeDone)),
            "the close deadline must fire: {messages:?}"
        );
        // The fade deadline only starts the native hide. The quit state must
        // remain active until that hide has had time to reach the window.
        let hide_task = app.update(Message::QuitFadeDone);
        assert_eq!(
            app.quitting,
            Some(window),
            "fade remains active while hiding"
        );
        let hidden_messages = drain_task(hide_task);
        let hidden = hidden_messages
            .into_iter()
            .find(|message| matches!(message, Message::QuitWindowHidden))
            .expect("the hide settle deadline must fire");
        let _ = app.update(hidden);
        assert!(app.quitting.is_none(), "the window is closed once hidden");
    }

    #[test]
    fn escape_dismisses_pending_dialogs() {
        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0].dirty = true;

        // Close guard: Escape cancels the close request.
        let _ = app.update(Message::CloseArchiveTab(0));
        assert!(app.pending_close.is_some());
        let _ = app.update(Message::ClearSelection);
        assert!(app.pending_close.is_none());
        assert_eq!(app.editor.archives().len(), 1, "archive stays open");

        // Pre-save report: Escape cancels the save and any guard chain.
        app.close_after_save = Some(first_target(&app));
        app.pending_save = Some(PendingSave {
            target: first_target(&app),
            path: std::path::PathBuf::from("x.img"),
            version: crate::parser::ImgVersion::One,
            remove_existing: false,
            issue: Some(crate::compat::save::SaveIssue::default()),
            fix: false,
        });
        let _ = app.update(Message::ClearSelection);
        assert!(app.pending_save.is_none());
        assert!(app.close_after_save.is_none());

        // Folder import: Escape cancels before anything is imported.
        app.pending_folder_import = Some((
            first_target(&app),
            FolderImportPlan {
                folder: std::path::PathBuf::from("mods"),
                files: vec![std::path::PathBuf::from("mods/a.dff")],
                scan_skipped: Vec::new(),
                duplicate_count: 0,
                total_bytes: 1,
            },
        ));
        assert!(app.modal_open());
        let _ = app.update(Message::ClearSelection);
        assert!(app.pending_folder_import.is_none());
        assert_eq!(app.editor.archives()[0].entries.len(), 2);
    }

    #[test]
    fn validator_popup_opens_closes_and_runs_for_a_target() {
        let mut app = test_app_with_entries();
        assert!(!app.modal_open());

        let _ = app.update(Message::OpenValidatorPopup);
        assert!(app.validator_popup_open);
        assert!(app.modal_open(), "keyboard shortcuts must be gated");

        let _ = app.update(Message::CloseValidatorPopup);
        assert!(!app.validator_popup_open);

        // Running closes the picker (the worker drives the progress bar).
        // The synthetic test archive has no source path; the scan still
        // reports back, the popup must close and the progress slot must be
        // released (regression: start() before the path check left it
        // stuck in use).
        let _ = app.update(Message::OpenValidatorPopup);
        assert!(app.validator_popup_open);
        let messages = drain_task(app.update(Message::ValidateArchiveFor("sa")));
        assert!(
            matches!(
                messages.as_slice(),
                [Message::CompatibilityValidated { target, .. }]
                    if target.index == 0
            ),
            "validation must report back: {messages:?}"
        );
        assert!(
            !app.validator_popup_open,
            "running closes the picker so the highlighted rows are visible"
        );
        assert!(
            !app.editor.archives()[0].progress.in_use(),
            "a failed scan must release the progress slot"
        );
    }

    #[test]
    fn import_preflight_flags_incompatible_files_and_opens_the_dialog() {
        let dir = tempfile::tempdir().unwrap();
        // A Gamebryo NFT with a DXT1 raster: harmless for Bully,
        // incompatible for a GTA III target.
        let nft = dir.path().join("skin.nft");
        std::fs::write(
            &nft,
            crate::inspector::nif::tests::build_nif(&[("NiPixelData", &{
                let mut block = Vec::new();
                block.extend_from_slice(&4_u32.to_le_bytes());
                block.push(0);
                block.extend_from_slice(&(-1_i32).to_le_bytes());
                block.extend_from_slice(&0_u32.to_le_bytes());
                block.push(1);
                block.extend_from_slice(&0_u32.to_le_bytes());
                block.push(0);
                block.extend_from_slice(&[4, 0, 0, 0]);
                block.extend_from_slice(&(-1_i32).to_le_bytes());
                block.extend_from_slice(&1_u32.to_le_bytes());
                block.extend_from_slice(&0_u32.to_le_bytes());
                block.extend_from_slice(&8_u32.to_le_bytes());
                block.extend_from_slice(&8_u32.to_le_bytes());
                block.extend_from_slice(&0_u32.to_le_bytes());
                block.extend_from_slice(&32_u32.to_le_bytes());
                block.extend_from_slice(&1_u32.to_le_bytes());
                block.extend(std::iter::repeat_n(0x8A_u8, 32));
                block
            })]),
        )
        .unwrap();

        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0].target_game = Some("gta3");

        // Not blocked while the check runs.
        let task = app.begin_import(0, vec![nft.clone()], None, None);
        let messages = drain_task(task);
        assert!(matches!(
            messages.as_slice(),
            [Message::ImportPreflightCompleted { .. }]
        ));
        for message in messages {
            let _ = app.update(message);
        }
        assert!(app.pending_import.is_some(), "flagged import must pause");
        assert!(app.modal_open(), "the dialog must gate shortcuts");
        assert_eq!(app.pending_import.as_ref().unwrap().flagged().len(), 1);

        // Cancelling drops the pending import.
        let _ = app.update(Message::ImportCheckCancelled);
        assert!(app.pending_import.is_none());
        assert_eq!(app.toast.as_deref(), Some("Import cancelled."));
    }

    #[test]
    fn import_without_a_target_skips_the_preflight() {
        let dir = tempfile::tempdir().unwrap();
        let nft = dir.path().join("skin.nft");
        std::fs::write(&nft, b"Gamebryo File Format, Version 20.3.0.9\n").unwrap();

        let mut app = test_app_with_entries();
        assert!(app.editor.archives()[0].target_game.is_none());
        let task = app.begin_import(0, vec![nft], None, None);
        // No pre-flight task is scheduled: the import goes straight in.
        let messages = drain_task(task);
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::ImportCompleted { checked: false, .. })),
            "unchecked import must report itself as unchecked: {messages:?}"
        );
    }

    #[test]
    fn imported_entries_get_their_verdicts_merged_into_the_kept_report() {
        let dir = tempfile::tempdir().unwrap();
        let nft = dir.path().join("skin.nft");
        std::fs::write(
            &nft,
            crate::inspector::nif::tests::build_nif(&[("NiPixelData", &{
                let mut block = Vec::new();
                block.extend_from_slice(&4_u32.to_le_bytes()); // DXT1
                block.push(0);
                block.extend_from_slice(&(-1_i32).to_le_bytes());
                block.extend_from_slice(&0_u32.to_le_bytes());
                block.push(1);
                block.extend_from_slice(&0_u32.to_le_bytes());
                block.push(0);
                block.extend_from_slice(&[4, 0, 0, 0]);
                block.extend_from_slice(&(-1_i32).to_le_bytes());
                block.extend_from_slice(&1_u32.to_le_bytes());
                block.extend_from_slice(&0_u32.to_le_bytes());
                for value in [8_u32, 8, 0, 32, 1] {
                    block.extend_from_slice(&value.to_le_bytes());
                }
                block.extend(std::iter::repeat_n(0x8A_u8, 32));
                block
            })]),
        )
        .unwrap();

        let mut app = test_app_with_entries();
        {
            let archive = &mut app.editor.archives_mut()[0];
            archive.target_game = Some("bully");
            // A report from a previous validation (row verdicts stay).
            archive.compat_report = Some(crate::compat::scan::ScanReport::default());
            // An imported entry backed by the NFT on disk.
            let mut entry = EntryInfo::new("skin.nft");
            entry.imported = true;
            entry.source_path = Some(nft);
            archive.entries.push(entry);
            archive.invalidate_entry_caches_keeping_report();
        }

        assert!(app.editor.archives()[0].compat_report.is_some());
        app.refresh_imported_verdicts(0);

        let report = app.editor.archives()[0].compat_report.as_ref().unwrap();
        let merged = report
            .entry_verdicts
            .iter()
            .find(|verdict| verdict.file_name == "skin.nft")
            .expect("imported entry must gain a verdict");
        assert_eq!(merged.textures, 1);
        assert_eq!(merged.worst, crate::compat::games::Verdict::Native);
    }

    #[test]
    fn choosing_a_language_switches_the_ui_and_persists_the_choice() {
        let mut app = test_app();
        let spanish = LanguageSetting::Fixed(Language::Spanish);
        let _ = app.update(Message::SetLanguage(spanish));
        assert_eq!(app.config.language, spanish);
        assert_eq!(crate::i18n::current(), Language::Spanish);
        assert_eq!(theme_display_name(ThemeMode::System), "Oscuro");
        assert_eq!(
            theme_display_name(ThemeMode::DarkCatppuccin),
            "Catppuccin Mocha"
        );
        // The menu bar builds in every language.
        let _ = app.menubar();

        let _ = app.update(Message::SetLanguage(LanguageSetting::System));
        assert_eq!(crate::i18n::current(), Language::English);
    }

    #[test]
    fn dialogs_build_in_every_language() {
        for language in Language::SELECTABLE.into_iter().chain([Language::Pseudo]) {
            let mut app = test_app_with_entries();
            let _ = app.update(Message::SetLanguage(LanguageSetting::Fixed(language)));
            app.show_about = true;
            app.show_welcome = true;
            app.show_unsupported = Some(PathBuf::from("mystery.img"));
            app.show_update_status = Some(t::update_latest());
            app.pending_close = Some(PendingClose::Archive(0));
            app.validator_popup_open = true;
            app.show_sort_manager = true;
            app.sort_draft = Some(crate::sort::SortChain::default());
            let _ = app.view();
        }
        crate::i18n::set_language(Language::English);
    }

    #[test]
    fn a_missing_command_line_file_reports_instead_of_opening() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone.img");
        let mut app = test_app();
        let _ = app.update(Message::OpenFromCommandLine(missing));
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.starts_with("File not found"))
        );
        assert!(app.editor.archives().is_empty());
    }

    #[test]
    fn choosing_a_game_folder_overrides_and_resetting_restores_the_guess() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("SA").join("models");
        std::fs::create_dir_all(&models).unwrap();
        let path = models.join("gta3.img");
        let mut img: Vec<u8> = Vec::new();
        img.extend_from_slice(b"VER2");
        img.extend_from_slice(&0_u32.to_le_bytes());
        img.resize(2048, 0);
        std::fs::write(&path, &img).unwrap();
        let chosen = dir.path().join("elsewhere");

        let mut app = test_app();
        let _ = app
            .editor
            .add_opened_archive(ArchiveInfo::open(&path).unwrap());

        let _ = app.update(Message::GameFolderPicked(Some(chosen.clone())));
        assert_eq!(app.config.game_root_for(&path), Some(chosen));
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("elsewhere"))
        );

        let _ = app.update(Message::ResetGameFolder);
        assert_eq!(app.config.game_root_for(&path), Some(dir.path().join("SA")));
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.ends_with("(automatic)"))
        );
    }

    #[test]
    fn picking_a_target_persists_it_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gta3.img");
        // A minimal VER2 archive so the real open path is exercised.
        let mut img: Vec<u8> = Vec::new();
        img.extend_from_slice(b"VER2");
        img.extend_from_slice(&0_u32.to_le_bytes());
        img.resize(2048, 0);
        std::fs::write(&path, &img).unwrap();

        let mut app = test_app();
        let archive = ArchiveInfo::open(&path).unwrap();
        let _ = app.editor.add_opened_archive(archive);

        let _ = app.update(Message::ValidateArchiveFor("sa"));
        assert_eq!(app.editor.archives()[0].target_game, Some("sa"));
        assert_eq!(app.config.archive_target(&path), Some("sa"));

        // A fresh session (same config) re-applies the saved target.
        let reopened = ArchiveInfo::open(&path).unwrap();
        let mut fresh = App::new(app.config.clone());
        fresh.config_persist_enabled = false;
        let _ = fresh.editor.add_opened_archive(reopened);
        if let Some(archive) = fresh.editor.archives_mut().last_mut() {
            App::adopt_target(&fresh.config, archive);
        }
        assert_eq!(fresh.editor.archives()[0].target_game, Some("sa"));
    }

    #[test]
    fn texture_decode_failure_releases_the_placeholder_for_retry() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(0, false, false);
        let texture_cache = Arc::clone(&app.editor.archives()[0].texture_cache);

        // The synthetic entry is not a TXD/NFT container: the decode fails,
        // which must release the placeholder instead of wedging the entry.
        let messages = drain_task(app.decode_texture_entry(0));
        assert!(matches!(
            messages.as_slice(),
            [Message::TextureDecoded { result: Err(_), .. }]
        ));
        assert!(texture_cache.get(&0).is_none());
        assert!(matches!(
            texture_cache.get_value_or_guard(&0, Some(Duration::ZERO)),
            GuardResult::Guard(_)
        ));
    }

    #[test]
    fn oversized_bully_nft_preview_is_retained_and_reports_success_when_present() {
        let Some(stream) = crate::test_paths::bully_stream() else {
            return;
        };
        let archive_path = stream.join("World.img");
        if !archive_path.is_file() {
            return;
        }

        let mut app = test_app();
        let archive = ArchiveInfo::open(&archive_path).expect("World.img should open");
        assert!(app.editor.add_opened_archive(archive));
        let Some(entry_index) = app.editor.archives()[0]
            .entries
            .iter()
            .position(|entry| entry.file_name.eq_ignore_ascii_case("ShopCars.nft"))
        else {
            return;
        };

        app.editor.select_entry(entry_index, false, false);
        app.selected_inspector_tab = InspectorTab::Texture;
        let texture_cache = Arc::clone(&app.editor.archives()[0].texture_cache);
        let messages = drain_task(app.decode_texture_entry(entry_index));
        assert!(matches!(
            messages.as_slice(),
            [Message::TextureDecoded { result: Ok(_), .. }]
        ));

        for message in messages {
            let _ = app.update(message);
        }

        let previews = texture_cache
            .get(&entry_index)
            .expect("the oversized NFT preview set should remain cached");
        assert!(
            previews.len() > 1,
            "ShopCars should contain multiple textures"
        );
        let toast = app.toast.as_deref().unwrap_or_default();
        assert!(toast.starts_with("Decoded "), "unexpected toast: {toast}");
        assert!(
            !toast.contains("could not be retained"),
            "a retained preview must not report a cache failure: {toast}"
        );
    }

    #[test]
    fn clicking_entry_starts_feedback_at_last_pointer_position() {
        let mut app = test_app_with_entries();
        let pointer = Point::new(120.0, 240.0);
        let _ = app.update(Message::PointerMoved(pointer));

        let _ = app.update(Message::EntryClicked(0));

        assert_eq!(app.editor.selected_entry(), Some(0));
        assert!(app.animator.is_running(ANIM_ENTRY_FEEDBACK));
        assert!(app.animator.is_running(ANIM_CLICK_RIPPLE));
        let visual = app
            .ripple_visual(RippleTarget::Entry {
                archive_index: 0,
                entry_index: 0,
            })
            .expect("entry click should create a ripple");
        assert_eq!(visual.origin, Some(pointer));
    }

    #[test]
    fn clicking_another_entry_after_idle_restarts_visible_feedback() {
        let mut app = test_app_with_entries();
        let first_tick = std::time::Instant::now();

        let _ = app.update(Message::EntryClicked(0));
        let _ = app.update(Message::AnimationTick(first_tick));
        for step in 1..=7 {
            let _ = app.update(Message::AnimationTick(
                first_tick + Duration::from_millis(50 * step),
            ));
        }
        assert!(!app.animator.is_running(ANIM_ENTRY_FEEDBACK));
        assert!(!app.animator.is_running(ANIM_CLICK_RIPPLE));

        let _ = app.update(Message::EntryClicked(1));
        let second_tick = first_tick + Duration::from_secs(5);
        let _ = app.update(Message::AnimationTick(second_tick));
        let _ = app.update(Message::AnimationTick(
            second_tick + Duration::from_millis(50),
        ));

        assert!(app.animator.is_running(ANIM_ENTRY_FEEDBACK));
        assert!(app.animator.is_running(ANIM_CLICK_RIPPLE));
        assert!(app.entry_selection_pulse((0, 1)) > 0.0);
        assert!(
            app.ripple_visual(RippleTarget::Entry {
                archive_index: 0,
                entry_index: 1,
            })
            .is_some()
        );
    }

    #[test]
    fn disabling_motion_prevents_new_interaction_tracks() {
        let mut app = test_app_with_entries();
        app.config.motion_enabled = false;

        let _ = app.update(Message::EntryClicked(0));

        assert!(!app.animator.is_running(ANIM_ENTRY_FEEDBACK));
        assert!(!app.animator.is_running(ANIM_CLICK_RIPPLE));
        assert!(
            app.ripple_visual(RippleTarget::Entry {
                archive_index: 0,
                entry_index: 0,
            })
            .is_none()
        );
    }

    #[test]
    fn clear_selection_shortcut_clears_selection_and_preview_target() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(1, false, false);
        app.active_viewer_entry = Some((0, 1));
        app.selected_texture = 3;
        app.show_texture_uv = true;

        let _ = app.handle_shortcut(Shortcut::ClearSelection);
        let _ = app.update(Message::ClearSelection);

        assert_eq!(app.editor.selected_entry(), None);
        assert!(
            app.editor.archives()[0]
                .entries
                .iter()
                .all(|entry| !entry.selected)
        );
        assert_eq!(app.active_viewer_entry, None);
        assert_eq!(app.selected_texture, 0);
        assert!(!app.show_texture_uv);
    }

    #[test]
    fn shortcuts_are_ignored_while_text_input_is_focused() {
        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0].entries[0].selected = true;

        let _ = app.update(Message::ShortcutPressed(Shortcut::Delete));
        let _ = app.update(Message::SearchFocusChanged(true));
        let _ = app.update(Message::RenameFocusChanged(false));
        assert_eq!(app.editor.archives()[0].entries.len(), 2);

        let _ = app.update(Message::ShortcutPressed(Shortcut::Delete));
        let _ = app.update(Message::SearchFocusChanged(false));
        let _ = app.update(Message::RenameFocusChanged(false));
        let _ = app.update(Message::DeleteSelected);
        assert_eq!(app.editor.archives()[0].entries.len(), 1);
    }

    #[test]
    fn focus_search_shortcut_marks_search_focused() {
        let mut app = test_app();
        let _ = app.handle_shortcut(Shortcut::FocusSearch);
        assert!(app.search_focused);
    }

    #[test]
    fn shortcut_pipeline_switches_inspector_tab_when_no_input_focused() {
        // End-to-end check for the digit chords, including the focus
        // handshake: no text inputs exist in this state, which used to
        // deadlock the check and swallow every shortcut.
        let mut app = test_app();
        assert_eq!(app.selected_inspector_tab, InspectorTab::Export);

        let _ = app.update(Message::ShortcutPressed(Shortcut::SwitchTab(
            InspectorTab::Model3D,
        )));
        let _ = app.update(Message::SearchFocusChanged(false));
        let follow_up = drain_task(app.update(Message::RenameFocusChanged(false)));
        assert_eq!(follow_up.len(), 1);
        assert!(matches!(
            follow_up[0],
            Message::Viewer3dSelectTab(InspectorTab::Model3D)
        ));
        let _ = app.update(Message::Viewer3dSelectTab(InspectorTab::Model3D));
        assert_eq!(app.selected_inspector_tab, InspectorTab::Model3D);

        let _ = app.update(Message::ShortcutPressed(Shortcut::SwitchTab(
            InspectorTab::Texture,
        )));
        let _ = app.update(Message::SearchFocusChanged(false));
        let follow_up = drain_task(app.update(Message::RenameFocusChanged(false)));
        assert_eq!(follow_up.len(), 1);
        assert!(matches!(
            follow_up[0],
            Message::Viewer3dSelectTab(InspectorTab::Texture)
        ));
        let _ = app.update(Message::Viewer3dSelectTab(InspectorTab::Texture));
        assert_eq!(app.selected_inspector_tab, InspectorTab::Texture);
    }

    #[test]
    fn ctrl_d_deselects_entries() {
        let mut app = test_app_with_entries();
        app.editor.select_entry(1, false, false);
        assert!(app.editor.selected_entry().is_some());

        let _ = app.update(Message::ShortcutPressed(Shortcut::ClearSelection));
        let _ = app.update(Message::SearchFocusChanged(false));
        let follow_up = drain_task(app.update(Message::RenameFocusChanged(false)));
        assert_eq!(follow_up.len(), 1);
        assert!(matches!(follow_up[0], Message::ClearSelection));
        let _ = app.update(Message::ClearSelection);
        assert_eq!(app.editor.selected_entry(), None);
    }

    #[test]
    fn toggling_literal_file_types_updates_mode_and_cache() {
        let mut app = test_app_with_entries();
        // Warm the curated type cache first.
        let _ = app.update(Message::DebounceTick);

        let _ = app.update(Message::ToggleLiteralFileTypes(true));
        assert!(app.config.literal_file_types);
        assert!(app.editor.file_type_literal);
        // The per-archive cache was invalidated: the next read sees
        // literal extensions, not the stale curated labels.
        let types = app.editor.archives_mut()[0]
            .unique_file_types(true)
            .to_vec();
        assert_eq!(types, ["DFF", "TXD"].as_slice());

        let _ = app.update(Message::ToggleLiteralFileTypes(false));
        assert!(!app.config.literal_file_types);
        assert!(!app.editor.file_type_literal);
    }

    #[test]
    fn type_header_cycles_literal_extensions_after_archive_open() {
        let mut app = test_app();
        app.config.literal_file_types = true;
        app.editor.file_type_literal = true;
        app.editor.new_archive();
        let archive = app.editor.archives_mut().first_mut().unwrap();
        archive.entries.push(EntryInfo::new("collision.col"));
        archive.entries.push(EntryInfo::new("model.dff"));
        archive.entries.push(EntryInfo::new("texture.txd"));

        // ArchiveInfo::open warms its cache in curated mode before the
        // editor applies the user's literal-type preference. Reproduce that
        // transition, then use the same header-click path as the GUI.
        archive.update_selected_list("", false);

        let _ = app.update(Message::SortBy(SortColumn::Type));
        let _ = app.update(Message::SortBy(SortColumn::Type));

        let archive = &app.editor.archives()[0];
        assert_eq!(archive.sort.type_header_label, "Type ↑ DFF");
        assert_eq!(
            archive.entries[archive.selected_indices[0]].file_name,
            "model.dff"
        );
    }

    #[test]
    fn toggling_context_accumulate_switches_right_click_selection_mode() {
        let mut app = test_app_with_entries();
        assert!(app.config.context_selection_accumulates);
        assert!(app.editor.context_selection_accumulates);

        let _ = app.update(Message::ToggleContextAccumulate(false));
        assert!(!app.config.context_selection_accumulates);
        assert!(!app.editor.context_selection_accumulates);

        // Right-clicking a second entry replaces the selection.
        app.editor.archives_mut()[0].entries[0].selected = true;
        let _ = app.update(Message::EntryRightClicked(1));
        let selected: Vec<bool> = app.editor.archives()[0]
            .entries
            .iter()
            .map(|e| e.selected)
            .collect();
        assert_eq!(selected, vec![false, true]);
        assert!(app.context_menu.is_some());

        // Right-clicking an already-selected member of a multi-selection
        // (select-all + right-click) keeps the group intact.
        let _ = app.update(Message::SelectAll);
        let _ = app.update(Message::EntryRightClicked(0));
        let selected: Vec<bool> = app.editor.archives()[0]
            .entries
            .iter()
            .map(|e| e.selected)
            .collect();
        assert_eq!(selected, vec![true, true]);

        let _ = app.update(Message::ToggleContextAccumulate(true));
        let _ = app.update(Message::EntryRightClicked(0));
        let selected: Vec<bool> = app.editor.archives()[0]
            .entries
            .iter()
            .map(|e| e.selected)
            .collect();
        assert_eq!(selected, vec![true, true]);
    }

    #[test]
    fn clear_search_resets_query_and_refocuses() {
        let mut app = test_app_with_entries();
        let _ = app.update(Message::SearchChanged("first".to_string()));
        let _ = app.update(Message::DebounceTick);
        assert_eq!(app.editor.archives()[0].selected_indices.len(), 1);

        let _ = app.update(Message::ClearSearch);
        assert!(app.search.is_empty());
        assert!(app.search_focused);
        let _ = app.update(Message::DebounceTick);
        assert_eq!(
            app.editor.archives()[0].selected_indices.len(),
            2,
            "clearing must reveal every entry again"
        );
    }

    #[test]
    fn hiding_search_bar_clears_the_active_filter() {
        let mut app = test_app_with_entries();
        let _ = app.update(Message::SearchChanged("first".to_string()));
        let _ = app.update(Message::DebounceTick);
        assert_eq!(
            app.editor.archives()[0].selected_indices.len(),
            1,
            "filter should match exactly one entry"
        );

        let _ = app.update(Message::ToggleSearchBar(false));
        let _ = app.update(Message::DebounceTick);
        assert!(!app.config.show_search_bar);
        assert!(app.search.is_empty());
        assert_eq!(
            app.editor.archives()[0].selected_indices.len(),
            2,
            "hiding the bar must reveal every entry again"
        );

        let _ = app.update(Message::ToggleSearchBar(true));
        assert!(app.config.show_search_bar);
    }

    #[test]
    fn focus_search_shortcut_reveals_a_hidden_search_bar() {
        let mut app = test_app_with_entries();
        let _ = app.update(Message::ToggleSearchBar(false));
        assert!(!app.config.show_search_bar);

        let _ = app.handle_shortcut(Shortcut::FocusSearch);
        assert!(app.config.show_search_bar);
        assert!(app.search_focused);
    }

    #[test]
    fn typing_computes_fuzzy_predictions() {
        let mut app = test_app_with_entries();
        let _ = app.update(Message::SearchChanged("firs".to_string()));
        let _ = app.update(Message::DebounceTick);

        assert!(app.predictions_open());
        assert_eq!(app.search_predictions, vec![(0, "first.dff".to_string())]);
        assert!(app.did_you_mean.is_none());
    }

    #[test]
    fn no_matches_surface_did_you_mean() {
        let mut app = test_app_with_entries();
        let _ = app.update(Message::SearchChanged("fistr".to_string()));
        let _ = app.update(Message::DebounceTick);

        assert!(app.search_predictions.is_empty());
        assert_eq!(app.did_you_mean, Some((0, "first.dff".to_string())));
        assert!(app.predictions_open());
    }

    #[test]
    fn keyboard_navigates_and_commits_predictions() {
        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0]
            .entries
            .push(EntryInfo::new("firstaid.dff"));

        let _ = app.update(Message::SearchChanged("firs".to_string()));
        let _ = app.update(Message::DebounceTick);
        assert_eq!(app.search_predictions.len(), 2);

        // Down twice: clamps at the last row.
        let _ = app.update(Message::SearchPredictMove(1));
        assert_eq!(app.prediction_index, Some(0));
        let _ = app.update(Message::SearchPredictMove(1));
        assert_eq!(app.prediction_index, Some(1));
        let _ = app.update(Message::SearchPredictMove(1));
        assert_eq!(app.prediction_index, Some(1));

        // Enter commits the highlighted prediction.
        let _ = app.update(Message::SearchPredictCommit);
        assert!(
            app.search.is_empty(),
            "navigation picks clear the temporary filter"
        );
        assert_eq!(app.editor.selected_entry(), Some(2));
        let archive = &app.editor.archives()[0];
        assert_eq!(
            archive.selected_indices.len(),
            3,
            "surrounding rows remain visible"
        );
        let display_row = archive.display_row_of(2).expect("picked entry is visible");
        assert_eq!(
            app.scroll_y,
            display_row as f32 * crate::ui::view::ROW_HEIGHT
        );
        assert!(!app.predictions_open(), "dropdown closes after commit");
    }

    #[test]
    fn prediction_reveal_centers_the_row_in_the_viewport() {
        let mut app = test_app_with_entries();
        {
            let archive = app.editor.archives_mut().first_mut().unwrap();
            for index in 0..40 {
                archive
                    .entries
                    .push(EntryInfo::new(format!("entry{index:03}.dff")));
            }
            archive.update_selected_list("", false);
        }
        let viewport_height = 320.0;
        let _ = app.update(Message::ScrollOffsetChanged {
            y: 0.0,
            max_y: 2000.0,
            viewport_height,
        });

        let commit = |app: &mut App, query: &str, prediction: usize| {
            let _ = app.update(Message::SearchChanged(query.to_string()));
            let _ = app.update(Message::DebounceTick);
            let _ = app.update(Message::SearchPredictPick(prediction));
            let archive = &app.editor.archives()[0];
            archive
                .display_row_of(app.editor.selected_entry().unwrap())
                .unwrap()
        };

        // A row deep enough to center: the reveal offset pulls the target
        // row (viewport - row) / 2 below the top of the viewport.
        let row = commit(&mut app, "entry020", 0);
        let requested = row as f32 * crate::ui::view::ROW_HEIGHT;
        let expected = requested - (viewport_height - crate::ui::view::ROW_HEIGHT) / 2.0;
        assert_eq!(app.scroll_y, expected);
        assert!(app.scroll_y < requested, "reveal scrolls past the row");

        // Near the list start the reveal clamps to the top.
        let row = commit(&mut app, "entry000", 0);
        assert_eq!(row, 0);
        assert_eq!(app.scroll_y, 0.0);

        // Near the list end the reveal clamps to the bottom of the list.
        let row = commit(&mut app, "entry039", 0);
        let content_height =
            app.editor.archives()[0].selected_indices.len() as f32 * crate::ui::view::ROW_HEIGHT;
        let max_y = (content_height - viewport_height).max(0.0);
        assert!(
            row as f32 * crate::ui::view::ROW_HEIGHT > max_y,
            "clamp engages"
        );
        assert_eq!(app.scroll_y, max_y);
    }

    #[test]
    fn disabling_search_selection_context_keeps_isolated_prediction_mode() {
        let mut app = test_app_with_entries();
        let _ = app.update(Message::ToggleSearchSelectionContext(false));
        assert!(!app.config.search_selection_context);
        app.editor.archives_mut()[0]
            .entries
            .push(EntryInfo::new("firstaid.dff"));

        let _ = app.update(Message::SearchChanged("firs".to_string()));
        let _ = app.update(Message::DebounceTick);
        let _ = app.update(Message::SearchPredictPick(1));

        assert_eq!(app.search, "firstaid.dff");
        assert_eq!(app.editor.selected_entry(), Some(2));
        assert_eq!(app.editor.archives()[0].selected_indices.len(), 1);
        assert_eq!(app.scroll_y, 0.0);
    }

    #[test]
    fn escape_dismisses_predictions_until_query_changes() {
        let mut app = test_app_with_entries();
        let _ = app.update(Message::SearchChanged("firs".to_string()));
        let _ = app.update(Message::DebounceTick);
        assert!(app.predictions_open());

        let _ = app.update(Message::SearchPredictDismiss);
        assert!(!app.predictions_open());

        // Typing again re-opens the dropdown.
        let _ = app.update(Message::SearchChanged("first".to_string()));
        let _ = app.update(Message::DebounceTick);
        assert!(app.predictions_open());
    }

    #[test]
    fn prediction_keys_noop_without_dropdown() {
        let mut app = test_app_with_entries();
        // No query, no focus: all prediction messages must be inert.
        let _ = app.update(Message::SearchPredictMove(1));
        let _ = app.update(Message::SearchPredictCommit);
        let _ = app.update(Message::SearchPickDidYouMean);
        assert_eq!(app.prediction_index, None);
        assert_eq!(app.editor.selected_entry(), None);
    }

    #[test]
    fn shortcuts_are_ignored_while_a_modal_is_open() {
        let mut app = test_app();
        app.show_about = true;

        let _ = app.update(Message::ShortcutPressed(Shortcut::SwitchTab(
            InspectorTab::Model3D,
        )));
        let _ = app.update(Message::SearchFocusChanged(false));
        let follow_up = drain_task(app.update(Message::RenameFocusChanged(false)));
        assert!(follow_up.is_empty(), "modal must swallow the shortcut");
        assert_eq!(app.selected_inspector_tab, InspectorTab::Export);

        app.show_about = false;
        let _ = app.update(Message::ShortcutPressed(Shortcut::SwitchTab(
            InspectorTab::Model3D,
        )));
        let _ = app.update(Message::SearchFocusChanged(false));
        let follow_up = drain_task(app.update(Message::RenameFocusChanged(false)));
        assert_eq!(follow_up.len(), 1);
        assert!(matches!(
            follow_up[0],
            Message::Viewer3dSelectTab(InspectorTab::Model3D)
        ));
    }

    #[test]
    fn middle_click_starts_native_autoscroll_only_over_the_entry_table() {
        let mut app = test_app_with_entries();

        let _ = app.update(Message::AutoScrollStarted);
        assert!(
            !app.autoscroll,
            "other panels must not enter table autoscroll"
        );

        let _ = app.update(Message::EntryTableHoverChanged(true));
        let _ = app.update(Message::AutoScrollStarted);
        assert!(app.autoscroll);
        assert!(app.autoscroll_notice_shown);
        assert!(app.toast_extended_duration);
    }

    #[test]
    fn entry_table_keeps_its_scrollable_tree_slot_when_autoscroll_starts() {
        let mut app = test_app_with_entries();
        let mut tree = {
            let table = app.build_entry_table();
            iced::advanced::widget::Tree::new(&table)
        };
        let scrollable_tag = tree.children[2].children[0].children[0].tag;

        app.autoscroll = true;
        let table = app.build_entry_table();
        tree.diff(&table);

        assert_eq!(tree.children.len(), 3);
        assert_eq!(tree.children[2].children.len(), 1);
        assert_eq!(tree.children[2].children[0].children.len(), 1);
        assert_eq!(tree.children[2].children[0].children[0].tag, scrollable_tag);
    }

    #[test]
    fn transient_notifications_do_not_recreate_the_workspace_tree() {
        let mut app = test_app_with_entries();
        let mut tree = {
            let view = app.view();
            iced::advanced::widget::Tree::new(&view)
        };
        let root_tag = tree.tag;
        let stack_tag = tree.children[0].tag;
        let base_tag = tree.children[0].children[0].tag;

        // A toast is rendered as a temporary layer. Its appearance must not
        // replace the base workspace, because that would discard native
        // Scrollable state (including an active middle-click autoscroll).
        app.toast = Some("Saved".to_string());
        app.toast_reveal_text = Some("Saved".to_string());
        {
            let view = app.view();
            tree.diff(&view);
        }

        assert_eq!(tree.tag, root_tag);
        assert_eq!(tree.children[0].tag, stack_tag);
        assert_eq!(tree.children[0].children[0].tag, base_tag);
        assert!(tree.children[0].children.len() > 1);

        // Dismissing the toast must preserve the same root, stack, and base
        // slots as well; otherwise the scroll position would jump when the
        // fade ends.
        app.toast = None;
        app.toast_reveal_text = None;
        {
            let view = app.view();
            tree.diff(&view);
        }

        assert_eq!(tree.tag, root_tag);
        assert_eq!(tree.children[0].tag, stack_tag);
        assert_eq!(tree.children[0].children[0].tag, base_tag);
    }

    #[test]
    fn middle_click_again_stops_native_autoscroll_without_rewinding() {
        let mut app = test_app_with_entries();
        app.scroll_y = 500.0;
        let _ = app.update(Message::EntryTableHoverChanged(true));
        let _ = app.update(Message::AutoScrollStarted);
        assert!(app.autoscroll);

        let _ = app.update(Message::AutoScrollStarted);
        assert!(!app.autoscroll);
        assert_eq!(app.scroll_y, 500.0);
    }

    #[test]
    fn native_autoscroll_scroll_updates_preserve_the_active_indicator_state() {
        let mut app = test_app_with_entries();
        let _ = app.update(Message::EntryTableHoverChanged(true));
        let _ = app.update(Message::AutoScrollStarted);

        let _ = app.update(Message::ScrollOffsetChanged {
            y: 200.0,
            max_y: 1_000.0,
            viewport_height: 500.0,
        });
        assert!(
            app.autoscroll,
            "native scrolling must not hide its indicator"
        );
        assert_eq!(app.scroll_y, 200.0);
    }

    #[test]
    fn autoscroll_momentum_samples_once_instead_of_accumulating_at_speed() {
        let origin = Point::new(50.0, 100.0);
        let mut momentum = AutoScrollMomentum::default();
        momentum.begin(Some(origin));

        // Holding the cursor far away only refreshes the one live sample.
        // It must not compound a multiplier every animation frame.
        for _ in 0..120 {
            assert!(!momentum.update_pointer(Point::new(50.0, 700.0), true));
        }
        assert!(momentum.tail.is_none());
        assert_eq!(
            momentum.last_live_velocity,
            Some(AutoScrollMomentum::MAX_SOURCE_SPEED)
        );

        assert!(momentum.update_pointer(origin, true));
        let tail = momentum.tail.expect("fast source motion arms one tail");
        assert_eq!(tail.velocity.abs(), AutoScrollMomentum::MAX_INITIAL_SPEED);
        assert!(tail.remaining_distance <= AutoScrollMomentum::MAX_TAIL_DISTANCE);
    }

    #[test]
    fn autoscroll_momentum_tail_is_bounded_and_reaches_rest() {
        let mut app = test_app_with_entries();
        let origin = Point::new(50.0, 100.0);
        let start_offset = 400.0;
        let _ = app.update(Message::ScrollOffsetChanged {
            y: start_offset,
            max_y: 10_000.0,
            viewport_height: 500.0,
        });
        let _ = app.update(Message::PointerMoved(origin));
        let _ = app.update(Message::EntryTableHoverChanged(true));
        let _ = app.update(Message::AutoScrollStarted);
        let _ = app.update(Message::PointerMoved(Point::new(50.0, 700.0)));
        let _ = app.update(Message::PointerMoved(origin));
        assert!(app.autoscroll_momentum.is_active());

        let start = std::time::Instant::now();
        let _ = app.update(Message::AnimationTick(start));
        for step in 1..=20 {
            let _ = app.update(Message::AnimationTick(
                start + Duration::from_millis(50 * step),
            ));
        }

        assert!(app.scroll_y > start_offset);
        assert!(
            app.scroll_y <= start_offset + AutoScrollMomentum::MAX_TAIL_DISTANCE + 0.1,
            "tail traveled too far: {}",
            app.scroll_y - start_offset
        );
        assert!(!app.autoscroll_momentum.is_active());
    }

    #[test]
    fn autoscroll_momentum_waits_for_the_native_viewport_range() {
        let mut app = test_app_with_entries();
        let origin = Point::new(50.0, 100.0);
        let _ = app.update(Message::PointerMoved(origin));
        let _ = app.update(Message::EntryTableHoverChanged(true));
        let _ = app.update(Message::AutoScrollStarted);
        let _ = app.update(Message::PointerMoved(Point::new(50.0, 700.0)));
        let _ = app.update(Message::PointerMoved(origin));
        let initial_velocity = app
            .autoscroll_momentum
            .tail
            .expect("fast source motion arms one tail")
            .velocity;

        let start = std::time::Instant::now();
        let _ = app.update(Message::AnimationTick(start));
        let _ = app.update(Message::AnimationTick(start + Duration::from_millis(50)));
        assert_eq!(app.scroll_y, 0.0);
        assert_eq!(
            app.autoscroll_momentum
                .tail
                .expect("tail waits for native bounds")
                .velocity,
            initial_velocity
        );

        let _ = app.update(Message::ScrollOffsetChanged {
            y: 0.0,
            max_y: 10_000.0,
            viewport_height: 500.0,
        });
        let _ = app.update(Message::AnimationTick(start + Duration::from_millis(100)));
        assert!(app.scroll_y > 0.0);
    }

    #[test]
    fn autoscroll_momentum_cancels_immediately_on_fresh_input_or_toggle() {
        let mut app = test_app_with_entries();
        let origin = Point::new(50.0, 100.0);
        let _ = app.update(Message::ScrollOffsetChanged {
            y: 400.0,
            max_y: 10_000.0,
            viewport_height: 500.0,
        });
        let _ = app.update(Message::PointerMoved(origin));
        let _ = app.update(Message::EntryTableHoverChanged(true));
        let _ = app.update(Message::AutoScrollStarted);
        let _ = app.update(Message::PointerMoved(Point::new(50.0, 700.0)));
        let _ = app.update(Message::PointerMoved(origin));
        assert!(app.autoscroll_momentum.is_active());

        // Moving out of the neutral zone hands control back to Iced's native
        // autoscroll and discards the residual tail before it can add speed.
        let _ = app.update(Message::PointerMoved(Point::new(50.0, 700.0)));
        assert!(!app.autoscroll_momentum.is_active());

        let _ = app.update(Message::PointerMoved(origin));
        assert!(app.autoscroll_momentum.is_active());
        let _ = app.update(Message::ToggleAutoscrollMomentum(false));
        assert!(!app.config.autoscroll_momentum_enabled);
        assert!(!app.autoscroll_momentum.is_active());
    }

    #[test]
    fn autoscroll_stop_keeps_the_current_scroll_position() {
        let mut app = test_app_with_entries();
        app.scroll_y = 500.0;
        let _ = app.update(Message::EntryTableHoverChanged(true));
        let _ = app.update(Message::AutoScrollStarted);

        let _ = app.update(Message::AutoScrollEnded);
        assert!(!app.autoscroll);
        assert_eq!(app.scroll_y, 500.0);
    }

    #[test]
    fn autoscroll_notice_toast_reads_longer_than_regular_toasts() {
        let mut app = test_app_with_entries();
        let _ = app.update(Message::EntryTableHoverChanged(true));
        let _ = app.update(Message::AutoScrollStarted);
        assert!(app.toast_extended_duration);

        let start = std::time::Instant::now();
        let _ = app.update(Message::AnimationTick(start));
        assert_eq!(app.toast_dismiss_after, Duration::from_millis(6500));

        let _ = app.update(Message::AnimationTick(start + Duration::from_millis(3000)));
        assert!(app.toast.is_some(), "notice must outlive 2.5 s");
        let _ = app.update(Message::AnimationTick(start + Duration::from_millis(7000)));
        assert!(app.toast.is_none(), "notice dismisses after 6.5 s");

        app.toast = Some("quick".to_string());
        let _ = app.update(Message::AnimationTick(start + Duration::from_millis(7100)));
        assert_eq!(app.toast_dismiss_after, Duration::from_millis(2500));
    }

    /// Advance the animation clock in 50 ms steps — the real tick handler
    /// caps `dt` at 50 ms, so single large jumps would under-advance.
    fn tick_n(app: &mut App, start: std::time::Instant, steps: u64) -> std::time::Instant {
        let mut now = start;
        for _ in 0..steps {
            now += Duration::from_millis(50);
            let _ = app.update(Message::AnimationTick(now));
        }
        now
    }

    #[test]
    fn toast_overlay_slides_in_and_fades_out() {
        let mut app = test_app();
        assert!(app.toast_overlay().is_none());

        app.toast = Some("Saved.".to_string());
        let start = std::time::Instant::now();
        let _ = app.update(Message::AnimationTick(start));

        // 50 ms in: mid-reveal.
        let mut now = tick_n(&mut app, start, 1);
        let (text, reveal) = app.toast_overlay().expect("toast should be visible");
        assert_eq!(text, "Saved.");
        assert!(reveal > 0.0 && reveal < 1.0, "mid-reveal: {reveal}");

        // 300 ms in: reveal has completed, snackbar fully shown.
        now = tick_n(&mut app, now, 5);
        let (_, reveal) = app.toast_overlay().expect("toast should still be visible");
        assert!((reveal - 1.0).abs() < 0.01);

        // Dismiss: the text survives until the fade-out finishes.
        app.toast = None;
        now = tick_n(&mut app, now, 1); // fade-out starts
        let (text, _) = app.toast_overlay().expect("fade-out keeps the text");
        assert_eq!(text, "Saved.");
        now = tick_n(&mut app, now, 2); // mid-fade
        let (_, reveal) = app.toast_overlay().expect("mid-fade still visible");
        assert!(reveal < 1.0, "mid-fade: {reveal}");
        let _ = tick_n(&mut app, now, 3); // fade completes and clears
        assert!(app.toast_overlay().is_none());
    }

    #[test]
    fn toast_overlay_is_static_when_motion_is_disabled() {
        let mut app = test_app();
        app.config.motion_enabled = false;

        app.toast = Some("Copied".to_string());
        let now = std::time::Instant::now();
        let _ = app.update(Message::AnimationTick(now));

        let (_, reveal) = app.toast_overlay().expect("toast should be visible");
        assert!((reveal - 1.0).abs() < f32::EPSILON);

        app.toast = None;
        let _ = app.update(Message::AnimationTick(now + Duration::from_millis(50)));
        assert!(app.toast_overlay().is_none());
    }

    #[test]
    fn shimmer_phase_advances_only_while_progress_is_active() {
        let mut app = test_app_with_entries();
        let start = std::time::Instant::now();
        let mut now = tick_n(&mut app, start, 2);
        assert_eq!(app.shimmer_phase, 0.0);

        app.editor.archives()[0].progress.start();
        now = tick_n(&mut app, now, 2);
        assert!(app.shimmer_phase > 0.0, "phase: {}", app.shimmer_phase);

        app.editor.archives()[0].progress.finish();
        let held = app.shimmer_phase;
        let _ = tick_n(&mut app, now, 2);
        assert_eq!(app.shimmer_phase, held);
    }

    #[test]
    fn empty_state_breathes_only_with_no_archives_and_motion() {
        let mut app = test_app();
        let start = std::time::Instant::now();
        let now = tick_n(&mut app, start, 2);
        assert!(app.empty_state_phase > 0.0);

        app.editor.new_archive();
        let held = app.empty_state_phase;
        let _ = tick_n(&mut app, now, 2);
        assert_eq!(app.empty_state_phase, held);

        // Motion disabled: no breathing on the empty state either.
        let mut app = test_app();
        app.config.motion_enabled = false;
        let _ = tick_n(&mut app, start, 2);
        assert_eq!(app.empty_state_phase, 0.0);
    }

    /// Drive an initial wave of messages through `App::update` and drain
    /// each wave's follow-up tasks in waves, matching how Iced processes all
    /// currently queued messages before handling their spawned actions.
    fn run_message_waves(app: &mut App, mut wave: Vec<Message>) {
        let mut guard = 0;
        while !wave.is_empty() {
            guard += 1;
            assert!(guard <= 16, "message wave loop did not settle");
            let tasks: Vec<_> = wave.into_iter().map(|msg| app.update(msg)).collect();
            wave = tasks.into_iter().flat_map(drain_task).collect();
        }
    }

    fn build_flagged_nft_bytes() -> Vec<u8> {
        crate::inspector::nif::tests::build_nif(&[("NiPixelData", &{
            let mut block = Vec::new();
            block.extend_from_slice(&4_u32.to_le_bytes()); // DXT1
            block.push(0);
            block.extend_from_slice(&(-1_i32).to_le_bytes());
            block.extend_from_slice(&0_u32.to_le_bytes());
            block.push(1);
            block.extend_from_slice(&0_u32.to_le_bytes());
            block.push(0);
            block.extend_from_slice(&[4, 0, 0, 0]);
            block.extend_from_slice(&(-1_i32).to_le_bytes());
            block.extend_from_slice(&1_u32.to_le_bytes());
            block.extend_from_slice(&0_u32.to_le_bytes());
            block.extend_from_slice(&8_u32.to_le_bytes());
            block.extend_from_slice(&8_u32.to_le_bytes());
            block.extend_from_slice(&0_u32.to_le_bytes());
            block.extend_from_slice(&32_u32.to_le_bytes());
            block.extend_from_slice(&1_u32.to_le_bytes());
            block.extend(std::iter::repeat_n(0x8A_u8, 32));
            block
        })])
    }

    #[test]
    fn dropping_multiple_files_imports_every_file_in_one_batch() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["alpha.dff", "beta.txd", "gamma.col"];
        let paths: Vec<PathBuf> = files
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, b"payload").unwrap();
                path
            })
            .collect();

        let mut app = test_app_with_entries();
        let before = app.editor.archives()[0].entries.len();

        run_message_waves(
            &mut app,
            paths.into_iter().map(Message::FilesDropped).collect(),
        );

        let archive = &app.editor.archives()[0];
        assert_eq!(archive.entries.len(), before + files.len());
        for name in files {
            assert!(
                archive
                    .entries
                    .iter()
                    .any(|entry| entry.file_name == name && entry.imported),
                "missing dropped entry {name}"
            );
        }
        assert!(archive.dirty);
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("Imported 3 files")),
            "expected multi-file toast, got {:?}",
            app.toast
        );
    }

    #[test]
    fn dropping_multiple_flagged_files_batches_one_preflight_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let bad1 = dir.path().join("skin_a.nft");
        let bad2 = dir.path().join("skin_b.nft");
        let ok = dir.path().join("readme.dff");
        let nft_bytes = build_flagged_nft_bytes();
        std::fs::write(&bad1, &nft_bytes).unwrap();
        std::fs::write(&bad2, &nft_bytes).unwrap();
        std::fs::write(&ok, b"not a texture").unwrap();

        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0].target_game = Some("gta3");
        let before = app.editor.archives()[0].entries.len();

        run_message_waves(
            &mut app,
            vec![
                Message::FilesDropped(bad1),
                Message::FilesDropped(bad2),
                Message::FilesDropped(ok),
            ],
        );

        assert_eq!(
            app.editor.archives()[0].entries.len(),
            before,
            "unflagged files in the same drop must wait for the preflight confirmation"
        );
        let pending = app
            .pending_import
            .as_ref()
            .expect("multi-file drop with flagged files must open preflight dialog");
        assert_eq!(pending.paths.len(), 3);
        assert_eq!(pending.flagged().len(), 2);

        run_message_waves(&mut app, vec![Message::ImportCheckConfirmed]);
        assert!(app.pending_import.is_none());
        assert_eq!(app.editor.archives()[0].entries.len(), before + 3);
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("Imported 3 files")),
            "expected confirmed multi-file toast, got {:?}",
            app.toast
        );
    }

    #[test]
    fn concurrent_imports_append_without_clobbering_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first_drop.dff");
        let second = dir.path().join("second_drop.txd");
        std::fs::write(&first, b"one").unwrap();
        std::fs::write(&second, b"two").unwrap();

        let mut app = test_app_with_entries();
        let before = app.editor.archives()[0].entries.len();

        let task_one = app.update(Message::ImportFilesResult(vec![first]));
        let task_two = app.update(Message::ImportFilesResult(vec![second]));

        for msg in drain_task(task_one) {
            let _ = app.update(msg);
        }
        for msg in drain_task(task_two) {
            let _ = app.update(msg);
        }

        let entries = &app.editor.archives()[0].entries;
        assert_eq!(entries.len(), before + 2);
        assert!(entries.iter().any(|e| e.file_name == "first_drop.dff"));
        assert!(entries.iter().any(|e| e.file_name == "second_drop.txd"));
    }

    #[test]
    fn dropping_paired_dir_and_img_opens_archive_once() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("pair.img");
        let dir_path = dir.path().join("pair.dir");
        // Minimal valid IMG v1 pair with one 1-sector entry.
        let mut dir_bytes = [0u8; 32];
        dir_bytes[0..4].copy_from_slice(&0u32.to_le_bytes());
        dir_bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        dir_bytes[8..17].copy_from_slice(b"test.dff\0");
        std::fs::write(&dir_path, dir_bytes).unwrap();
        std::fs::write(&img_path, vec![0u8; 2048]).unwrap();

        let mut app = test_app();
        run_message_waves(
            &mut app,
            vec![
                Message::FilesDropped(dir_path),
                Message::FilesDropped(img_path),
            ],
        );

        assert_eq!(app.editor.archives().len(), 1);
        assert!(
            app.toast.is_none(),
            "paired .dir/.img drop should not warn Already open: {:?}",
            app.toast
        );
    }

    #[test]
    fn dropping_mixed_archive_and_assets_opens_archive_and_imports_assets() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("extra.img");
        let dir_path = dir.path().join("extra.dir");
        let mut dir_bytes = [0u8; 32];
        dir_bytes[0..4].copy_from_slice(&0u32.to_le_bytes());
        dir_bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        dir_bytes[8..17].copy_from_slice(b"base.dff\0");
        std::fs::write(&dir_path, dir_bytes).unwrap();
        std::fs::write(&img_path, vec![0u8; 2048]).unwrap();

        let asset_a = dir.path().join("mod_a.dff");
        let asset_b = dir.path().join("mod_b.txd");
        std::fs::write(&asset_a, b"aaa").unwrap();
        std::fs::write(&asset_b, b"bbb").unwrap();

        let mut app = test_app_with_entries();
        let before = app.editor.archives()[0].entries.len();

        run_message_waves(
            &mut app,
            vec![
                Message::FilesDropped(img_path),
                Message::FilesDropped(asset_a),
                Message::FilesDropped(asset_b),
            ],
        );

        assert_eq!(app.editor.archives().len(), 2);
        let original = &app.editor.archives()[0];
        assert_eq!(original.entries.len(), before + 2);
        assert!(original.entries.iter().any(|e| e.file_name == "mod_a.dff"));
        assert!(original.entries.iter().any(|e| e.file_name == "mod_b.txd"));
    }

    #[test]
    fn dropping_assets_without_open_archive_warns_once() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.dff");
        let b = dir.path().join("b.txd");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        let mut app = test_app();
        run_message_waves(
            &mut app,
            vec![Message::FilesDropped(a), Message::FilesDropped(b)],
        );

        assert!(app.editor.archives().is_empty());
        assert_eq!(
            app.toast.as_deref(),
            Some(t::toast_drop_needs_archive().as_str())
        );
    }

    #[test]
    fn dropping_directory_named_img_is_skipped_and_does_not_dirty_archive() {
        let dir = tempfile::tempdir().unwrap();
        let fake_img_dir = dir.path().join("folder.img");
        std::fs::create_dir(&fake_img_dir).unwrap();

        let mut app = test_app_with_entries();
        let before = app.editor.archives()[0].entries.len();

        run_message_waves(&mut app, vec![Message::FilesDropped(fake_img_dir)]);

        assert_eq!(app.editor.archives().len(), 1);
        assert_eq!(app.editor.archives()[0].entries.len(), before);
        assert!(!app.editor.archives()[0].dirty);
        assert!(
            app.toast.as_deref().is_some_and(
                |toast| toast.contains("No files imported") && toast.contains("1 skipped")
            ),
            "expected skipped-only toast, got {:?}",
            app.toast
        );
    }

    #[test]
    fn dropping_mixed_archives_and_non_img_with_no_archive_open_explains_both() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("first.img");
        let dir_path = dir.path().join("first.dir");
        let mut dir_bytes = [0u8; 32];
        dir_bytes[0..4].copy_from_slice(&0u32.to_le_bytes());
        dir_bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        dir_bytes[8..17].copy_from_slice(b"base.dff\0");
        std::fs::write(&dir_path, dir_bytes).unwrap();
        std::fs::write(&img_path, vec![0u8; 2048]).unwrap();

        let extra_a = dir.path().join("hud.txd");
        let extra_b = dir.path().join("effects.fxp");
        std::fs::write(&extra_a, b"a").unwrap();
        std::fs::write(&extra_b, b"b").unwrap();

        let mut app = test_app();
        run_message_waves(
            &mut app,
            vec![
                Message::FilesDropped(img_path),
                Message::FilesDropped(extra_a),
                Message::FilesDropped(extra_b),
            ],
        );

        assert_eq!(app.editor.archives().len(), 1);
        assert!(app.toast_extended_duration);
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("Opening 1 archive")
                    && toast.contains("2 non-IMG items skipped")),
            "expected mixed-drop summary toast, got {:?}",
            app.toast
        );
    }

    #[test]
    fn dropping_valid_and_skipped_files_reports_both_counts() {
        let dir = tempfile::tempdir().unwrap();
        let valid = dir.path().join("car.dff");
        let skipped = dir.path().join("no_extension");
        std::fs::write(&valid, b"car").unwrap();
        std::fs::write(&skipped, b"skip").unwrap();

        let mut app = test_app_with_entries();
        let before = app.editor.archives()[0].entries.len();

        run_message_waves(
            &mut app,
            vec![Message::FilesDropped(valid), Message::FilesDropped(skipped)],
        );

        assert_eq!(app.editor.archives()[0].entries.len(), before + 1);
        assert!(app.toast_extended_duration);
        assert!(
            app.toast.as_deref().is_some_and(
                |toast| toast.contains("Imported 1 file") && toast.contains("1 skipped")
            ),
            "expected imported+skipped toast, got {:?}",
            app.toast
        );
    }

    #[test]
    fn toggle_always_on_top_updates_config_and_schedules_window_level() {
        let mut app = test_app();
        assert!(!app.config.always_on_top);

        let on_task = app.update(Message::ToggleAlwaysOnTop(true));
        assert!(app.config.always_on_top);
        assert!(
            iced_runtime::task::into_stream(on_task).is_some(),
            "enabling always-on-top must schedule a window level task"
        );

        let off_task = app.update(Message::ToggleAlwaysOnTop(false));
        assert!(!app.config.always_on_top);
        assert!(
            iced_runtime::task::into_stream(off_task).is_some(),
            "disabling always-on-top must schedule a window level task"
        );
    }

    #[test]
    fn import_completion_tracks_target_archive_across_tab_index_shift() {
        let dir = tempfile::tempdir().unwrap();
        let asset = dir.path().join("shifted.dff");
        std::fs::write(&asset, b"data").unwrap();

        let mut app = test_app_with_entries();
        app.editor.new_archive();
        assert_eq!(app.editor.archives().len(), 2);
        assert_eq!(app.editor.selected_archive(), Some(1));
        let target_name = app.editor.archives()[1].file_name.clone();

        let task = app.update(Message::ImportFilesResult(vec![asset]));
        // Close tab 0 while the import into tab 1 is still in flight.
        let _ = app.close_archive_at(0);
        assert_eq!(app.editor.archives().len(), 1);
        assert_eq!(app.editor.archives()[0].file_name, target_name);

        for msg in drain_task(task) {
            let _ = app.update(msg);
        }

        assert!(
            app.editor.archives()[0]
                .entries
                .iter()
                .any(|entry| entry.file_name == "shifted.dff" && entry.imported)
        );
    }

    #[test]
    fn second_flagged_drop_merges_into_open_preflight_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let bad1 = dir.path().join("batch1.nft");
        let bad2 = dir.path().join("batch2.nft");
        let nft_bytes = build_flagged_nft_bytes();
        std::fs::write(&bad1, &nft_bytes).unwrap();
        std::fs::write(&bad2, &nft_bytes).unwrap();

        let mut app = test_app_with_entries();
        app.editor.archives_mut()[0].target_game = Some("gta3");

        run_message_waves(&mut app, vec![Message::FilesDropped(bad1)]);
        run_message_waves(&mut app, vec![Message::FilesDropped(bad2)]);

        let pending = app
            .pending_import
            .as_ref()
            .expect("preflight dialog should stay open");
        assert_eq!(pending.paths.len(), 2);
        assert_eq!(pending.flagged().len(), 2);
    }

    fn write_import_files(dir: &std::path::Path, names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|name| {
                let path = dir.join(name);
                std::fs::write(&path, name.as_bytes()).unwrap();
                path
            })
            .collect()
    }

    fn conflict_names(app: &App) -> Vec<&str> {
        app.pending_duplicates[0]
            .conflicts
            .iter()
            .map(|conflict| conflict.name.as_str())
            .collect()
    }

    fn entry_names(app: &App) -> Vec<String> {
        app.editor.archives()[0]
            .entries
            .iter()
            .map(|entry| entry.file_name.to_string())
            .collect()
    }

    #[test]
    fn dropping_a_file_named_like_an_entry_asks_then_replaces_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let paths = write_import_files(dir.path(), &["first.dff", "new.txd"]);
        let mut app = test_app_with_entries();
        app.editor.select_entry(0, false, false);

        run_message_waves(
            &mut app,
            paths.into_iter().map(Message::FilesDropped).collect(),
        );

        assert_eq!(
            entry_names(&app),
            ["first.dff", "second.txd"],
            "nothing is imported before the user decides"
        );
        let pending = app
            .pending_duplicates
            .front()
            .expect("a name clash must open the dialog");
        assert_eq!(conflict_names(&app), ["first.dff"]);
        let conflict = &pending.conflicts[0];
        assert!(conflict.replace, "files start ticked for replacement");
        assert_eq!(
            (conflict.existing_bytes, conflict.incoming_bytes),
            (0, 2048)
        );
        assert!(app.modal_open());

        run_message_waves(&mut app, vec![Message::ResolveImportDuplicates]);

        assert!(app.pending_duplicates.is_empty());
        assert_eq!(entry_names(&app), ["first.dff", "second.txd", "new.txd"]);
        let replaced = &app.editor.archives()[0].entries[0];
        assert!(replaced.imported && replaced.selected);
        assert_eq!(
            replaced.source_path.as_deref(),
            Some(dir.path().join("first.dff").as_path())
        );
        assert_eq!(app.editor.selected_entry(), Some(0));
        let toast = app.toast.as_deref().unwrap_or_default();
        assert!(
            toast.contains("Imported 2 files") && toast.contains("1 existing entry was replaced."),
            "unexpected toast: {toast}"
        );
    }

    #[test]
    fn skipping_duplicates_keeps_the_existing_entries() {
        let dir = tempfile::tempdir().unwrap();
        let paths = write_import_files(dir.path(), &["first.dff", "new.txd"]);
        let mut app = test_app_with_entries();

        run_message_waves(
            &mut app,
            paths.into_iter().map(Message::FilesDropped).collect(),
        );
        run_message_waves(
            &mut app,
            vec![
                Message::ToggleAllImportDuplicates(false),
                Message::ResolveImportDuplicates,
            ],
        );

        assert_eq!(entry_names(&app), ["first.dff", "second.txd", "new.txd"]);
        assert!(!app.editor.archives()[0].entries[0].imported);
        let toast = app.toast.as_deref().unwrap_or_default();
        assert!(
            toast.contains("Imported 1 file") && toast.contains("1 skipped"),
            "unexpected toast: {toast}"
        );
    }

    #[test]
    fn unticked_files_are_skipped_and_ticks_survive_a_merged_batch() {
        let dir = tempfile::tempdir().unwrap();
        let paths = write_import_files(dir.path(), &["first.dff", "second.txd"]);
        let mut app = test_app_with_entries();

        run_message_waves(&mut app, vec![Message::FilesDropped(paths[0].clone())]);
        let _ = app.update(Message::ToggleImportDuplicate {
            index: 0,
            replace: false,
        });
        run_message_waves(&mut app, vec![Message::FilesDropped(paths[1].clone())]);

        assert_eq!(app.pending_duplicates.len(), 1);
        let ticks: Vec<_> = app.pending_duplicates[0]
            .conflicts
            .iter()
            .map(|conflict| (conflict.name.as_str(), conflict.replace))
            .collect();
        assert_eq!(ticks, [("first.dff", false), ("second.txd", true)]);

        run_message_waves(&mut app, vec![Message::ResolveImportDuplicates]);

        let entries = &app.editor.archives()[0].entries;
        assert!(!entries[0].imported, "the unticked file was skipped");
        assert!(entries[1].imported, "the ticked file replaced its entry");
        let toast = app.toast.as_deref().unwrap_or_default();
        assert!(
            toast.contains("Imported 1 file")
                && toast.contains("1 skipped")
                && toast.contains("1 existing entry was replaced."),
            "unexpected toast: {toast}"
        );
    }

    #[test]
    fn cancelling_or_escaping_the_duplicate_dialog_imports_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = write_import_files(dir.path(), &["first.dff", "new.txd"]);
        let mut app = test_app_with_entries();

        for dismiss in [Message::CancelImportDuplicates, Message::ClearSelection] {
            run_message_waves(
                &mut app,
                paths.iter().cloned().map(Message::FilesDropped).collect(),
            );
            assert_eq!(app.pending_duplicates.len(), 1);
            run_message_waves(&mut app, vec![dismiss]);
            assert!(app.pending_duplicates.is_empty());
            assert_eq!(entry_names(&app), ["first.dff", "second.txd"]);
            assert!(!app.editor.archives()[0].dirty);
            assert_eq!(app.toast.as_deref(), Some("Import cancelled."));
        }
    }

    #[test]
    fn concurrent_menu_imports_with_clashes_share_one_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let paths = write_import_files(dir.path(), &["first.dff", "second.txd"]);
        let mut app = test_app_with_entries();

        let task_one = app.update(Message::ImportFilesResult(vec![paths[0].clone()]));
        let task_two = app.update(Message::ImportFilesResult(vec![paths[1].clone()]));
        for message in drain_task(task_one).into_iter().chain(drain_task(task_two)) {
            let _ = app.update(message);
        }

        assert_eq!(app.pending_duplicates.len(), 1);
        assert_eq!(conflict_names(&app), ["first.dff", "second.txd"]);
        run_message_waves(&mut app, vec![Message::ResolveImportDuplicates]);
        assert_eq!(entry_names(&app), ["first.dff", "second.txd"]);
        assert!(
            app.editor.archives()[0]
                .entries
                .iter()
                .all(|entry| entry.imported)
        );
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("2 existing entries were replaced.")),
            "unexpected toast: {:?}",
            app.toast
        );
    }

    #[test]
    fn files_sharing_a_name_in_one_drop_never_leave_two_rows() {
        let dir = tempfile::tempdir().unwrap();
        let older = dir.path().join("older");
        let newer = dir.path().join("newer");
        std::fs::create_dir(&older).unwrap();
        std::fs::create_dir(&newer).unwrap();
        let mut paths = write_import_files(&older, &["skin.dff"]);
        paths.extend(write_import_files(&newer, &["SKIN.dff"]));
        let mut app = test_app_with_entries();

        run_message_waves(
            &mut app,
            paths.into_iter().map(Message::FilesDropped).collect(),
        );
        assert_eq!(conflict_names(&app), ["SKIN.dff"]);
        run_message_waves(&mut app, vec![Message::ResolveImportDuplicates]);

        assert_eq!(entry_names(&app), ["first.dff", "second.txd", "SKIN.dff"]);
        assert_eq!(
            app.editor.archives()[0].entries[2].source_path.as_deref(),
            Some(newer.join("SKIN.dff").as_path()),
            "the later file wins"
        );
    }

    #[test]
    fn import_and_replace_overwrites_same_named_entries_without_asking() {
        let mut app = test_app_with_entries();
        let messages = drain_task(app.handle_shortcut(Shortcut::ImportReplace));
        assert!(
            matches!(messages.as_slice(), [Message::ImportReplaceFiles]),
            "Ctrl+Shift+I must start Import & replace, got {messages:?}"
        );

        let dir = tempfile::tempdir().unwrap();
        let paths = write_import_files(dir.path(), &["first.dff", "new.txd"]);
        run_message_waves(&mut app, vec![Message::ImportReplaceFilesResult(paths)]);

        assert!(
            app.pending_duplicates.is_empty(),
            "no dialog for an explicit replace"
        );
        assert_eq!(entry_names(&app), ["first.dff", "second.txd", "new.txd"]);
        assert!(app.editor.archives()[0].entries[0].imported);
        assert!(
            app.toast
                .as_deref()
                .is_some_and(|toast| toast.contains("1 existing entry was replaced.")),
            "unexpected toast: {:?}",
            app.toast
        );
    }

    #[test]
    fn closing_the_target_archive_drops_its_duplicate_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let paths = write_import_files(dir.path(), &["first.dff"]);
        let mut app = test_app_with_entries();

        run_message_waves(
            &mut app,
            paths.into_iter().map(Message::FilesDropped).collect(),
        );
        assert_eq!(app.pending_duplicates.len(), 1);
        let _ = app.close_archive_at(0);
        assert!(app.pending_duplicates.is_empty());
        assert!(!app.modal_open());
    }

    #[test]
    fn idle_tokio_timers_stay_dormant_until_state_needs_them() {
        let mut app = test_app_with_entries();
        assert!(!app.progress_tick_active());
        assert!(!app.debounce_tick_active());

        let _ = app.update(Message::SearchChanged("player".to_string()));
        assert!(app.debounce_tick_active());
        let _ = app.update(Message::DebounceTick);
        assert!(!app.debounce_tick_active());

        app.editor.archives_mut()[0].progress.start();
        assert!(app.progress_tick_active());
        app.editor.archives_mut()[0].progress.finish();
        assert!(!app.progress_tick_active());

        app.toast = Some("Saved".to_string());
        assert!(app.progress_tick_active());
        app.toast = None;
        assert!(!app.progress_tick_active());
    }

    #[test]
    fn external_viewer_finished_routes_logs_to_origin_tab_and_memoizes_ide_map() {
        let mut app = test_app_with_entries();
        let origin_name = app.editor.archives()[0].file_name.clone();
        let initial_logs_0 = app.editor.archives()[0].logs.len();

        // Open a second tab and switch active selection to tab 1 before the
        // background external-viewer export finishes for tab 0.
        let _ = app.update(Message::NewArchive);
        assert_eq!(app.editor.selected_archive(), Some(1));
        let initial_logs_1 = app.editor.archives()[1].logs.len();

        let fake_root = PathBuf::from("fake_game_root");
        let built_map = std::sync::Arc::new(crate::inspector::texture::IdeMap::default());
        let _ = app.update(Message::ExternalViewerFinished {
            archive_index: 0,
            archive_name: origin_name.clone(),
            event: ViewerEvent::Opened {
                name: "box.dff".to_string(),
            },
            built_ide_map: Some((fake_root.clone(), built_map)),
        });
        assert_eq!(app.editor.archives()[0].logs.len(), initial_logs_0 + 1);
        assert_eq!(app.editor.archives()[1].logs.len(), initial_logs_1);
        assert!(app.ide_maps.contains_key(&fake_root));
        assert!(app.toast.is_none());

        let _ = app.update(Message::ExternalViewerFinished {
            archive_index: 0,
            archive_name: origin_name,
            event: ViewerEvent::Failed {
                reason: "parse failed".to_string(),
            },
            built_ide_map: None,
        });
        assert_eq!(app.toast.as_deref(), Some("parse failed"));
        assert_eq!(app.editor.archives()[0].logs.len(), initial_logs_0 + 2);
        assert_eq!(app.editor.archives()[1].logs.len(), initial_logs_1);
    }

    #[test]
    fn progress_launchers_arm_progress_tick_synchronously_and_release_mmap_for_save() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("sample.img");
        let mut archive = ArchiveInfo::new("sample", true, ImgVersion::Two);
        let payload = dir.path().join("hello.dat");
        std::fs::write(&payload, b"hello world").unwrap();
        let mut entry = EntryInfo::new("hello.dat");
        entry.imported = true;
        entry.source_path = Some(payload);
        archive.entries.push(entry);
        crate::tasks::SaveTask::new(archive, img_path.clone(), ImgVersion::Two)
            .run_blocking()
            .unwrap();

        let opened = ArchiveInfo::open(&img_path).unwrap();
        assert!(opened.source_mmap.is_some());

        let mut app = test_app_with_entries();
        app.editor.replace_archive(0, opened);
        assert!(!app.progress_tick_active());

        // Launching SaveArchive synchronously claims progress (waking Iced's
        // progress ticker) and drops the UI copy's mmap so the worker holds
        // the sole Arc<Mmap> before rename.
        let save_task = app.update(Message::SaveArchive);
        assert!(app.progress_tick_active());
        assert!(app.editor.archives()[0].progress.in_use());
        assert!(app.editor.archives()[0].source_mmap.is_none());

        // A concurrent SaveArchive must be refused while the slot is claimed.
        let _ = app.update(Message::SaveArchive);
        assert!(app.toast.is_some());

        // Drain the save task and confirm completion restores the mmap and
        // releases the progress slot.
        let messages = drain_task(save_task);
        let completed = messages
            .into_iter()
            .find(|m| matches!(m, Message::SaveCompleted { .. }))
            .expect("SaveCompleted should be emitted");
        let _ = app.update(completed);
        assert!(!app.editor.archives()[0].progress.in_use());
        assert!(app.editor.archives()[0].source_mmap.is_some());

        // Launching ValidateArchiveFor also arms progress_tick_active immediately.
        let val_task = app.update(Message::ValidateArchiveFor("sa"));
        assert!(app.progress_tick_active());
        assert!(app.editor.archives()[0].progress.in_use());
        let val_msgs = drain_task(val_task);
        for msg in val_msgs {
            let _ = app.update(msg);
        }
        assert!(!app.editor.archives()[0].progress.in_use());
    }

    #[test]
    fn native_dialog_guard_blocks_window_close_and_duplicate_launch() {
        let mut app = test_app_with_entries();
        let window = iced::window::Id::unique();
        assert!(!app.native_dialog_open);

        let _ = app.update(Message::OpenArchive);
        assert!(app.native_dialog_open);

        // Window close while a parented native dialog is open must be deferred.
        let _ = app.update(Message::WindowCloseRequested(window));
        assert!(app.quitting.is_none());
        assert!(app.pending_close.is_none());

        // Duplicate picker launch while one is open does not arm flow guards.
        let _ = app.update(Message::ExportEntryList);
        assert!(!app.manifest_export_picker_open);

        // Completing the dialog clears the guard and allows closing again.
        let _ = app.update(Message::NativeDialogFinished(Box::new(
            Message::OpenArchiveResult(None),
        )));
        assert!(!app.native_dialog_open);

        let _ = app.update(Message::WindowCloseRequested(window));
        assert_eq!(app.quitting, Some(window));
    }
}
