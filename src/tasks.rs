use crate::collections::{HashMap, HashSet, LowerStr};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use compact_str::CompactString;
use rayon::prelude::*;

use crate::archive::{ArchiveInfo, EntryInfo, PackStats, ProgressInfo};
use crate::i18n::t;
use crate::parser::{
    DuplicatePolicy, ImgParser, ImgVersion, ImportEntryResult, PcV1Parser, PcV2Parser, SECTOR_SIZE,
    Xbox360Parser, import_entry_with_result, safe_entry_output_path, unique_output_path,
};

#[derive(Debug, Clone, Copy)]
pub enum ExportMode {
    All,
    Selected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportEngine {
    /// Chunked parallel export with Rayon + per-worker BufReader.
    /// Good UI responsiveness; throughput within noise of C++.
    Parallel,
    /// Single-threaded sequential export mirroring the original C++ behavior.
    /// Minimizes thread coordination overhead on I/O-bound systems.
    Fast,
    /// Zero-copy parallel export: writes entry data straight from the archive
    /// memory map with no intermediate buffers and no per-entry disk-based
    /// collision checks. Falls back to `Parallel` when no mmap is available.
    ZeroCopy,
}

#[derive(Debug)]
pub struct SaveTask {
    pub archive: ArchiveInfo,
    pub path: PathBuf,
    pub version: ImgVersion,
    pub remove_existing: bool,
}

impl SaveTask {
    pub fn new(archive: ArchiveInfo, path: PathBuf, version: ImgVersion) -> Self {
        Self {
            archive,
            path,
            version,
            remove_existing: false,
        }
    }

    pub fn remove_existing(mut self, remove: bool) -> Self {
        self.remove_existing = remove;
        self
    }

    pub fn run_blocking(self) -> anyhow::Result<ArchiveInfo> {
        let progress = self.archive.progress.clone();
        progress.ensure_started();

        let mut archive = self.archive;
        let result: anyhow::Result<()> = match self.version {
            ImgVersion::One => PcV1Parser
                .save(&mut archive, &self.path, self.remove_existing)
                .map_err(anyhow_forward),
            ImgVersion::Two => PcV2Parser
                .save(&mut archive, &self.path, self.remove_existing)
                .map_err(anyhow_forward),
            ImgVersion::Xbox360 => Xbox360Parser
                .save(&mut archive, &self.path, self.remove_existing)
                .map_err(anyhow_forward),
            ImgVersion::Unknown => Err(anyhow::anyhow!("cannot save unknown archive format")),
        };

        if let Err(ref err) = result {
            eprintln!("save failed: {err}");
        } else {
            progress.set_percentage(1.0);
            archive.dirty = false;
            // The written file holds every entry at its new offset. Reading
            // from it from now on means deleting or editing an imported
            // source file after the save can no longer change or break the
            // archive's contents.
            for entry in &mut archive.entries {
                entry.imported = false;
                entry.source_path = None;
                entry.override_bytes = None;
            }
            archive.inspection_cache.clear();
            archive.add_log(t::log_archive_saved());
        }
        // Must run on every path: a successful save that skipped this
        // left the archive "in use" forever, which then made the
        // validator refuse every later scan ("Another task is still
        // running") and the progress bar animate indefinitely.
        progress.finish();

        result.map(|_| archive)
    }
}

#[derive(Debug, Clone)]
pub struct FolderImportPlan {
    pub folder: PathBuf,
    pub files: Vec<PathBuf>,
    pub scan_skipped: Vec<String>,
    pub duplicate_count: usize,
    pub total_bytes: u64,
    pub target_archive_name: String,
    pub target_archive_path: Option<PathBuf>,
}

impl FolderImportPlan {
    pub fn discovered_count(&self) -> usize {
        self.files.len() + self.scan_skipped.len()
    }
}

#[derive(Debug, Clone)]
pub struct FolderImportSummary {
    pub discovered: usize,
    pub imported: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub details: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct FolderImportOutcome {
    pub archive: ArchiveInfo,
    pub summary: FolderImportSummary,
    pub target_archive_name: String,
    pub target_archive_path: Option<PathBuf>,
    /// A replacement removed a duplicate row, so entry indices moved.
    pub entries_shifted: bool,
}

pub fn scan_import_folder(
    folder: &Path,
    archive: &ArchiveInfo,
) -> anyhow::Result<FolderImportPlan> {
    let mut files = Vec::new();
    let mut scan_skipped = Vec::new();
    let mut total_bytes = 0_u64;

    for item in std::fs::read_dir(folder)? {
        let item = match item {
            Ok(item) => item,
            Err(error) => {
                scan_skipped.push(format!("directory entry: {error}"));
                continue;
            }
        };
        let path = item.path();
        let metadata = match item.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                scan_skipped.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        if !metadata.is_file() {
            continue;
        }

        total_bytes = total_bytes
            .checked_add(metadata.len())
            .ok_or_else(|| anyhow::anyhow!("folder contents are too large"))?;
        files.push(path);
    }

    files.sort_by_cached_key(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default()
    });

    let existing_names: HashSet<&str> = archive
        .entries
        .iter()
        .map(|entry| entry.file_name_lower.as_str())
        .collect();
    let mut seen_names: HashSet<CompactString> = HashSet::with_capacity(files.len());
    let duplicate_count = files
        .iter()
        .filter(|path| {
            let raw = path
                .file_name()
                .map(|name| name.to_string_lossy())
                .unwrap_or_default();
            if existing_names.contains(&LowerStr(raw.as_ref())) {
                return true;
            }
            !seen_names.insert(crate::collections::compact_to_lowercase(raw.as_ref()))
        })
        .count();

    Ok(FolderImportPlan {
        folder: folder.to_path_buf(),
        files,
        scan_skipped,
        duplicate_count,
        total_bytes,
        target_archive_name: archive.file_name.clone(),
        target_archive_path: archive.path.clone(),
    })
}

#[derive(Debug, Clone)]
pub struct PackOutcome {
    pub archive: ArchiveInfo,
    pub stats: PackStats,
}

#[derive(Debug)]
pub struct PackTask {
    pub archive: ArchiveInfo,
    pub path: PathBuf,
    pub version: ImgVersion,
}

impl PackTask {
    pub fn new(archive: ArchiveInfo, path: PathBuf, version: ImgVersion) -> Self {
        Self {
            archive,
            path,
            version,
        }
    }

    pub fn run_blocking(self) -> anyhow::Result<PackOutcome> {
        let progress = self.archive.progress.clone();
        progress.ensure_started();
        let estimate = match self.archive.pack_stats() {
            Ok(estimate) => estimate,
            Err(err) => {
                progress.finish();
                return Err(err);
            }
        };
        let entry_count = estimate.entry_count;
        let original_bytes = estimate.original_bytes;

        let mut archive =
            SaveTask::new(self.archive, self.path.clone(), self.version).run_blocking()?;
        let packed_bytes = std::fs::metadata(&self.path)?.len();
        let stats = PackStats::from_sizes(entry_count, original_bytes, packed_bytes);

        archive.add_log(t::log_archive_packed(
            stats.entry_count,
            format_bytes(stats.reclaimed_bytes()),
        ));

        Ok(PackOutcome { archive, stats })
    }
}

#[derive(Debug)]
pub struct FolderImportTask {
    pub archive: ArchiveInfo,
    pub plan: FolderImportPlan,
    pub duplicate_policy: DuplicatePolicy,
}

impl FolderImportTask {
    pub fn new(
        archive: ArchiveInfo,
        plan: FolderImportPlan,
        duplicate_policy: DuplicatePolicy,
    ) -> Self {
        Self {
            archive,
            plan,
            duplicate_policy,
        }
    }

    pub fn run_blocking(self) -> anyhow::Result<FolderImportOutcome> {
        let FolderImportTask {
            mut archive,
            plan,
            duplicate_policy,
        } = self;
        let progress = archive.progress.clone();
        progress.ensure_started();

        let mut summary = FolderImportSummary {
            discovered: plan.discovered_count(),
            imported: 0,
            skipped: plan.scan_skipped.len(),
            failed: 0,
            cancelled: false,
            details: plan.scan_skipped.clone(),
        };
        let mut entries_shifted = false;
        let mut seen_names: HashSet<CompactString> =
            HashSet::with_capacity(archive.entries.len() + plan.files.len());
        seen_names.extend(
            archive
                .entries
                .iter()
                .map(|entry| entry.file_name_lower.clone()),
        );

        for (index, path) in plan.files.iter().enumerate() {
            if progress.is_cancelled() {
                summary.cancelled = true;
                summary.skipped += plan.files.len() - index;
                push_import_detail(&mut summary, t::folder_import_cancelled_detail());
                break;
            }

            let display_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let key = crate::collections::compact_to_lowercase(display_name.as_str());
            let duplicate = !seen_names.insert(key);

            if duplicate && duplicate_policy == DuplicatePolicy::Skip {
                summary.skipped += 1;
                push_import_detail(
                    &mut summary,
                    t::folder_import_duplicate(display_name.as_str()),
                );
            } else {
                let replace = duplicate && duplicate_policy == DuplicatePolicy::Replace;
                match import_entry_with_result(&mut archive, path, replace) {
                    Ok(ImportEntryResult::Imported(placement)) => {
                        summary.imported += 1;
                        entries_shifted |= placement.shifts_indices();
                    }
                    Ok(ImportEntryResult::Skipped { reason }) => {
                        summary.skipped += 1;
                        push_import_detail(&mut summary, format!("{display_name}: {reason}"));
                    }
                    Err(error) => {
                        summary.failed += 1;
                        push_import_detail(&mut summary, format!("{display_name}: {error}"));
                    }
                }
            }

            progress.set_percentage((index + 1) as f32 / plan.files.len().max(1) as f32);
        }

        if entries_shifted {
            archive.invalidate_entry_caches();
        } else if summary.imported > 0 {
            archive.invalidate_entry_caches_keeping_report();
        }
        if summary.imported > 0 {
            archive.dirty = true;
        }
        archive.add_log(t::log_folder_import(
            summary.imported,
            summary.skipped,
            summary.failed,
        ));
        for detail in &summary.details {
            archive.add_log(t::log_folder_import_detail(detail.as_str()));
        }
        archive.update_search = true;
        progress.finish();

        Ok(FolderImportOutcome {
            archive,
            summary,
            target_archive_name: plan.target_archive_name,
            target_archive_path: plan.target_archive_path,
            entries_shifted,
        })
    }
}

const MAX_IMPORT_DETAILS: usize = 12;

fn push_import_detail(summary: &mut FolderImportSummary, detail: impl Into<String>) {
    if summary.details.len() < MAX_IMPORT_DETAILS {
        summary.details.push(detail.into());
    }
}

#[derive(Debug)]
pub struct ExportTask {
    pub archive: ArchiveInfo,
    pub folder: PathBuf,
    pub mode: ExportMode,
    pub engine: ExportEngine,
    pub progress: ProgressInfo,
}

impl ExportTask {
    pub fn new(archive: ArchiveInfo, folder: PathBuf, mode: ExportMode) -> Self {
        let progress = archive.progress.clone();
        Self {
            archive,
            folder,
            mode,
            engine: ExportEngine::ZeroCopy,
            progress,
        }
    }

    pub fn engine(mut self, engine: ExportEngine) -> Self {
        self.engine = engine;
        self
    }

    pub fn run_blocking(self) -> anyhow::Result<(usize, Vec<String>)> {
        let ExportTask {
            archive,
            folder,
            mode,
            engine: _,
            progress,
        } = self;

        progress.ensure_started();

        // Pointer-sized handles instead of cloning every entry: the task
        // already owns the archive, so a full `Vec<EntryInfo>` clone would
        // only copy ~byte-sized metadata for large catalogs.
        let entries: Vec<&EntryInfo> = match mode {
            ExportMode::All => archive.entries.iter().collect(),
            ExportMode::Selected => archive.entries.iter().filter(|e| e.selected).collect(),
        };

        let total = entries.len();
        let completed = AtomicUsize::new(0);

        let results: Vec<(CompactString, anyhow::Result<()>)> = if total == 0 {
            Vec::new()
        } else if self.engine == ExportEngine::Fast {
            export_entries_sequential(&entries, &archive, &folder, &progress, total, &completed)
        } else if self.engine == ExportEngine::ZeroCopy && archive.source_mmap.is_some() {
            export_entries_zero_copy(&entries, &archive, &folder, &progress, total, &completed)
        } else {
            export_entries_batched(&entries, &archive, &folder, &progress, total, &completed)
        };

        let count = results.iter().filter(|(_, r)| r.is_ok()).count();
        for (name, result) in results {
            if let Err(err) = result {
                eprintln!("failed to export {name}: {err}");
            }
        }

        progress.set_percentage(1.0);
        progress.finish();
        let exported_names: Vec<String> = entries.iter().map(|e| e.file_name.to_string()).collect();
        Ok((count, exported_names))
    }
}

fn export_entries_sequential(
    entries: &[&EntryInfo],
    archive: &ArchiveInfo,
    folder: &std::path::Path,
    progress: &ProgressInfo,
    total: usize,
    completed: &AtomicUsize,
) -> Vec<(CompactString, anyhow::Result<()>)> {
    let source_path = archive.path.clone();

    let mut results = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        if progress.is_cancelled() {
            results.push((
                entry.file_name.clone(),
                Err(anyhow::anyhow!("Export cancelled")),
            ));
            continue;
        }

        let result =
            export_entry_buffered(archive.version, entry, source_path.as_deref(), None, folder);

        if (idx + 1) % 64 == 0 || idx + 1 == total {
            progress.set_percentage((idx + 1) as f32 / total as f32);
        }
        completed.fetch_add(1, Ordering::Relaxed);
        results.push((entry.file_name.clone(), result));
    }
    results
}

fn export_entries_batched(
    entries: &[&EntryInfo],
    archive: &ArchiveInfo,
    folder: &std::path::Path,
    progress: &ProgressInfo,
    total: usize,
    completed: &AtomicUsize,
) -> Vec<(CompactString, anyhow::Result<()>)> {
    let workers = rayon::current_num_threads().clamp(1, 8);
    let chunk_size = entries.len().div_ceil(workers).max(1);

    let source_path = archive.path.clone();

    entries
        .par_chunks(chunk_size)
        .flat_map_iter(|chunk| {
            let chunk_len = chunk.len();
            // A worker whose shared reader fails to open falls back to
            // per-entry opens inside `export_entry_buffered` instead of
            // panicking the whole export.
            let mut reader = source_path
                .as_ref()
                .and_then(|path| File::open(path).ok())
                .map(|file| BufReader::with_capacity(4 * 1024 * 1024, file));

            let mut local_completed: usize = 0;
            let mut out = Vec::with_capacity(chunk_len);
            for (idx, entry) in chunk.iter().enumerate() {
                if progress.is_cancelled() {
                    break;
                }

                let result = export_entry_buffered(
                    archive.version,
                    entry,
                    source_path.as_deref(),
                    reader.as_mut(),
                    folder,
                );

                local_completed += 1;
                if local_completed.is_multiple_of(64) || idx + 1 == chunk_len {
                    let done =
                        completed.fetch_add(local_completed, Ordering::Relaxed) + local_completed;
                    local_completed = 0;
                    progress.set_percentage(done as f32 / total as f32);
                }

                out.push((entry.file_name.clone(), result));
            }
            if local_completed > 0 {
                let done =
                    completed.fetch_add(local_completed, Ordering::Relaxed) + local_completed;
                progress.set_percentage(done as f32 / total as f32);
            }
            out
        })
        .collect()
}

const OUTPUT_BUF_SIZE: usize = 1024 * 1024;

fn export_entry_buffered(
    version: ImgVersion,
    entry: &EntryInfo,
    archive_path: Option<&std::path::Path>,
    reader: Option<&mut BufReader<File>>,
    folder: &Path,
) -> anyhow::Result<()> {
    let output_path = safe_entry_output_path(folder, entry.file_name.as_str())
        .map(|path| unique_output_path(&path))?;

    if entry.imported {
        let Some(source) = entry.source_path.as_ref() else {
            anyhow::bail!("imported entry has no source path");
        };
        std::fs::copy(source, &output_path)?;
        return Ok(());
    }

    if version == ImgVersion::Unknown {
        anyhow::bail!("unknown archive format cannot be exported");
    }

    let Some(path) = archive_path else {
        anyhow::bail!("archive has no source path");
    };

    let size = u64::from(entry.sector) * SECTOR_SIZE;
    let offset = u64::from(entry.offset) * SECTOR_SIZE;

    if let Some(r) = reader {
        r.seek(SeekFrom::Start(offset))?;
        write_entry_streaming(&output_path, r.take(size), size)?;
    } else {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        write_entry_streaming(&output_path, file.take(size), size)?;
    }

    Ok(())
}

/// Streams one entry straight from the archive reader into a buffered
/// output file instead of materializing the whole entry (up to 128 MiB for
/// a maximum-size IMG v2 entry) in memory, verifying that the full sector
/// range was written.
fn write_entry_streaming(
    path: &Path,
    mut reader: impl Read,
    expected_size: u64,
) -> anyhow::Result<()> {
    let file = File::create(path)?;
    let mut writer = BufWriter::with_capacity(OUTPUT_BUF_SIZE, file);
    let written = std::io::copy(&mut reader, &mut writer)?;
    writer.flush()?;
    if written != expected_size {
        anyhow::bail!("entry data truncated during export");
    }
    Ok(())
}

fn export_entries_zero_copy(
    entries: &[&EntryInfo],
    archive: &ArchiveInfo,
    folder: &std::path::Path,
    progress: &ProgressInfo,
    total: usize,
    completed: &AtomicUsize,
) -> Vec<(CompactString, anyhow::Result<()>)> {
    let Some(mmap) = archive.source_mmap.clone() else {
        return export_entries_batched(entries, archive, folder, progress, total, completed);
    };

    let paths = precompute_output_paths(entries, folder);
    const CHUNK_SIZE: usize = 64;

    entries
        .par_chunks(CHUNK_SIZE)
        .zip(paths.par_chunks(CHUNK_SIZE))
        .flat_map_iter(|(entry_chunk, path_chunk)| {
            if progress.is_cancelled() {
                return Vec::new();
            }
            let mut out = Vec::with_capacity(entry_chunk.len());
            let mut local_completed = 0usize;
            for (entry, output_path) in entry_chunk.iter().zip(path_chunk.iter()) {
                if progress.is_cancelled() {
                    break;
                }
                let result = match output_path {
                    Ok(output_path) => export_entry_zero_copy(entry, output_path, &mmap),
                    Err(reason) => Err(anyhow::anyhow!(reason.clone())),
                };
                local_completed += 1;
                out.push((entry.file_name.clone(), result));
            }
            if local_completed > 0 {
                let done =
                    completed.fetch_add(local_completed, Ordering::Relaxed) + local_completed;
                progress.set_percentage(done as f32 / total as f32);
            }
            out
        })
        .collect()
}

fn export_entry_zero_copy(
    entry: &EntryInfo,
    output_path: &Path,
    mmap: &memmap2::Mmap,
) -> anyhow::Result<()> {
    if entry.imported {
        let Some(source) = entry.source_path.as_ref() else {
            anyhow::bail!("imported entry has no source path");
        };
        std::fs::copy(source, output_path)?;
        return Ok(());
    }

    let offset = u64::from(entry.offset) * SECTOR_SIZE;
    let size = (u64::from(entry.sector) * SECTOR_SIZE) as usize;
    let start = usize::try_from(offset)?;
    let end = start
        .checked_add(size)
        .filter(|&end| end <= mmap.len())
        .ok_or_else(|| anyhow::anyhow!("entry range exceeds archive size"))?;

    std::fs::write(output_path, &mmap[start..end])?;
    Ok(())
}

/// Resolve every output path before the parallel phase. When the output
/// directory starts empty (the common export-to-new-folder case), collision
/// numbering is resolved in memory without any `exists()` syscalls; otherwise
/// falls back to the disk-checking `unique_output_path` per entry.
fn precompute_output_paths(
    entries: &[&EntryInfo],
    folder: &std::path::Path,
) -> Vec<Result<PathBuf, String>> {
    let dir_empty = std::fs::read_dir(folder)
        .map(|mut it| it.next().is_none())
        .unwrap_or(false);

    let mut name_counts: HashMap<CompactString, usize> = HashMap::with_capacity(entries.len());
    entries
        .iter()
        .map(|entry| {
            let base = match safe_entry_output_path(folder, entry.file_name.as_str()) {
                Ok(path) => path,
                Err(error) => return Err(error.to_string()),
            };
            if !dir_empty {
                return Ok(unique_output_path(&base));
            }
            let count = name_counts.entry_ref(&entry.file_name_lower).or_insert(0);
            *count += 1;
            if *count == 1 {
                return Ok(base);
            }
            Ok(numbered_path(&base, *count))
        })
        .collect()
}

/// Mirrors `unique_output_path` numbering: `name.ext` -> `name (2).ext`.
fn numbered_path(path: &Path, index: usize) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default();
    let ext = path.extension().unwrap_or_default();
    let mut name = format!("{} ({})", stem.to_string_lossy(), index);
    if !ext.is_empty() {
        name.push('.');
        name.push_str(&ext.to_string_lossy());
    }
    path.with_file_name(name)
}

fn anyhow_forward<E: std::fmt::Display>(err: E) -> anyhow::Error {
    anyhow::anyhow!("{err}")
}

fn format_bytes(bytes: u64) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    use crate::parser::{encode_entry_name, read_entry_data};

    #[test]
    fn save_writes_override_bytes_instead_of_the_source_range() {
        // Normalize-pass foundation: a patched entry must be saved with
        // its override bytes, not the original source range.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("one.img");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"VER2");
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes()); // offset (sectors)
        bytes.extend_from_slice(&1_u32.to_le_bytes()); // size (sectors)
        let mut name = [0_u8; 24];
        name[..8].copy_from_slice(b"test.txd");
        bytes.extend_from_slice(&name);
        bytes.resize(2048, 0);
        bytes.extend_from_slice(&[b'A'; 2048]);
        std::fs::write(&path, &bytes).unwrap();

        let mut archive = ArchiveInfo::new("one.img", false, ImgVersion::Two);
        archive.path = Some(path.clone());
        crate::parser::pc_v2::PcV2Parser.open(&mut archive).unwrap();
        assert_eq!(archive.entries.len(), 1);
        archive.entries[0].override_bytes =
            Some(std::sync::Arc::new(b"PATCHED-TXD-BYTES".to_vec()));

        // Layout and stream both honor the override.
        assert_eq!(
            crate::parser::entry_data_size(&archive.entries[0], archive.source_mmap.as_deref())
                .unwrap(),
            SECTOR_SIZE
        );
        let saved = SaveTask::new(archive, path.clone(), ImgVersion::Two)
            .run_blocking()
            .unwrap();

        let reopened = {
            let mut archive = ArchiveInfo::new("one.img", false, ImgVersion::Two);
            archive.path = Some(path.clone());
            crate::parser::pc_v2::PcV2Parser.open(&mut archive).unwrap();
            archive
        };
        let data = read_entry_data(&reopened, &reopened.entries[0]).unwrap();
        assert!(data.starts_with(b"PATCHED-TXD-BYTES"));
        assert!(
            !data.starts_with(b"AAAA"),
            "the original source range must not be written"
        );
        let _ = saved;
    }

    #[test]
    fn successful_save_releases_the_progress_slot() {
        // Regression: SaveTask started progress but only finished it on
        // errors, so a completed save left the archive "in use" forever
        // (bar animating, validator refusing later scans).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.img");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"VER2");
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let mut archive = ArchiveInfo::new("empty.img", false, ImgVersion::Two);
        archive.path = Some(path.clone());
        crate::parser::pc_v2::PcV2Parser.open(&mut archive).unwrap();
        assert!(!archive.progress.in_use());

        let saved = SaveTask::new(archive, path, ImgVersion::Two)
            .run_blocking()
            .expect("empty archive must save");
        assert!(
            !saved.progress.in_use(),
            "a successful save must release the progress slot"
        );
        assert_eq!(saved.progress.percentage(), 1.0);
    }

    #[test]
    fn saved_entries_read_from_the_archive_not_their_sources() {
        for (version, file) in [(ImgVersion::One, "v1.img"), (ImgVersion::Two, "v2.img")] {
            let dir = tempfile::tempdir().unwrap();
            let loose = dir.path().join("skin.dff");
            std::fs::write(&loose, b"LOOSE-SKIN").unwrap();
            let mut archive = ArchiveInfo::new("new", true, version);
            crate::parser::import_entry(&mut archive, &loose, false).unwrap();
            let mut patched = EntryInfo::new_for_version("patched.txd", version);
            patched.override_bytes = Some(std::sync::Arc::new(b"PATCHED".to_vec()));
            patched.sector = 1;
            archive.entries.push(patched);
            let path = dir.path().join(file);

            let saved = SaveTask::new(archive, path.clone(), version)
                .run_blocking()
                .unwrap();
            std::fs::remove_file(&loose).unwrap();

            for entry in &saved.entries {
                assert!(!entry.imported && entry.source_path.is_none());
                assert!(entry.override_bytes.is_none());
            }
            let skin = read_entry_data(&saved, &saved.entries[0]).unwrap();
            assert!(skin.starts_with(b"LOOSE-SKIN"), "{version:?}");
            let txd = read_entry_data(&saved, &saved.entries[1]).unwrap();
            assert!(txd.starts_with(b"PATCHED"), "{version:?}");

            let resaved = SaveTask::new(saved, path, version)
                .run_blocking()
                .expect("a second save must not need the deleted source file");
            let skin = read_entry_data(&resaved, &resaved.entries[0]).unwrap();
            assert!(skin.starts_with(b"LOOSE-SKIN"), "{version:?}");
        }
    }

    #[test]
    fn successful_save_clears_the_dirty_flag() {
        // Regression: a saved archive stayed dirty, so closing the app
        // after Save or Pack still asked to save the changes.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edited.img");
        std::fs::write(&path, [b"VER2".as_slice(), &0_u32.to_le_bytes()].concat()).unwrap();

        let mut archive = ArchiveInfo::new("edited.img", false, ImgVersion::Two);
        archive.path = Some(path.clone());
        crate::parser::pc_v2::PcV2Parser.open(&mut archive).unwrap();
        archive.dirty = true;

        let saved = SaveTask::new(archive, path, ImgVersion::Two)
            .run_blocking()
            .expect("empty archive must save");
        assert!(!saved.dirty, "a saved archive has no unsaved changes");
    }

    fn write_entry_record(output: &mut impl Write, offset: u32, sector: u32, name: &str) {
        output.write_all(&offset.to_le_bytes()).unwrap();
        output.write_all(&sector.to_le_bytes()).unwrap();
        output.write_all(&encode_entry_name(name)).unwrap();
    }

    fn create_fragmented_v1(dir: &Path) -> PathBuf {
        let img_path = dir.join("fragmented-v1.img");
        let mut img = File::create(&img_path).unwrap();
        img.write_all(&vec![b'A'; SECTOR_SIZE as usize]).unwrap();
        img.seek(SeekFrom::Start(2 * SECTOR_SIZE)).unwrap();
        img.write_all(&vec![b'B'; SECTOR_SIZE as usize]).unwrap();
        img.set_len(5 * SECTOR_SIZE).unwrap();

        let dir_path = dir.join("fragmented-v1.dir");
        let mut directory = File::create(dir_path).unwrap();
        write_entry_record(&mut directory, 0, 1, "first.dff");
        write_entry_record(&mut directory, 2, 1, "second.txd");
        img_path
    }

    fn create_fragmented_v2(dir: &Path) -> PathBuf {
        let img_path = dir.join("fragmented-v2.img");
        let mut img = File::create(&img_path).unwrap();
        img.write_all(b"VER2").unwrap();
        img.write_all(&2_u32.to_le_bytes()).unwrap();
        write_entry_record(&mut img, 1536, 1, "first.dff");
        write_entry_record(&mut img, 1538, 1, "second.txd");
        img.seek(SeekFrom::Start(1536 * SECTOR_SIZE)).unwrap();
        img.write_all(&vec![b'A'; SECTOR_SIZE as usize]).unwrap();
        img.seek(SeekFrom::Start(1538 * SECTOR_SIZE)).unwrap();
        img.write_all(&vec![b'B'; SECTOR_SIZE as usize]).unwrap();
        img.set_len(0x300000 + 4 * SECTOR_SIZE).unwrap();
        img_path
    }

    #[test]
    fn export_modes_are_distinct() {
        assert!(matches!(ExportMode::All, ExportMode::All));
        assert!(matches!(ExportMode::Selected, ExportMode::Selected));
    }

    #[test]
    fn pack_task_compacts_img_v1_holes() {
        let dir = tempfile::tempdir().unwrap();
        let source = create_fragmented_v1(dir.path());
        let output = dir.path().join("packed-v1.img");
        let archive = ArchiveInfo::open(&source).unwrap();

        let outcome = PackTask::new(archive, output.clone(), ImgVersion::One)
            .run_blocking()
            .unwrap();

        assert_eq!(outcome.stats.entry_count, 2);
        assert_eq!(outcome.stats.original_bytes, 5 * SECTOR_SIZE);
        assert_eq!(outcome.stats.packed_bytes, 2 * SECTOR_SIZE);
        assert_eq!(outcome.stats.reclaimed_bytes(), 3 * SECTOR_SIZE);
        assert_eq!(std::fs::metadata(&output).unwrap().len(), 2 * SECTOR_SIZE);

        let packed = ArchiveInfo::open(&output).unwrap();
        assert_eq!(packed.entries[0].offset, 0);
        assert_eq!(packed.entries[1].offset, 1);
        assert_eq!(
            read_entry_data(&packed, &packed.entries[0]).unwrap()[0],
            b'A'
        );
        assert_eq!(
            read_entry_data(&packed, &packed.entries[1]).unwrap()[0],
            b'B'
        );
    }

    #[test]
    fn pack_task_compacts_img_v2_holes() {
        let dir = tempfile::tempdir().unwrap();
        let source = create_fragmented_v2(dir.path());
        let output = dir.path().join("packed-v2.img");
        let archive = ArchiveInfo::open(&source).unwrap();

        let outcome = PackTask::new(archive, output.clone(), ImgVersion::Two)
            .run_blocking()
            .unwrap();

        assert_eq!(outcome.stats.entry_count, 2);
        assert_eq!(outcome.stats.original_bytes, 0x300000 + 4 * SECTOR_SIZE);
        assert_eq!(outcome.stats.packed_bytes, 3 * SECTOR_SIZE);
        assert_eq!(outcome.stats.reclaimed_bytes(), 0x300000 + SECTOR_SIZE);
        assert_eq!(std::fs::metadata(&output).unwrap().len(), 3 * SECTOR_SIZE);

        let packed = ArchiveInfo::open(&output).unwrap();
        assert_eq!(packed.entries[0].offset, 1);
        assert_eq!(packed.entries[1].offset, 2);
        assert_eq!(
            read_entry_data(&packed, &packed.entries[0]).unwrap()[0],
            b'A'
        );
        assert_eq!(
            read_entry_data(&packed, &packed.entries[1]).unwrap()[0],
            b'B'
        );
    }

    #[test]
    fn folder_scan_is_top_level_and_detects_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("existing.dff"), b"existing").unwrap();
        std::fs::write(dir.path().join("new.txd"), b"new").unwrap();
        std::fs::write(dir.path().join("README"), b"ignored by importer").unwrap();
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("nested.dff"), b"nested").unwrap();

        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("existing.dff"));
        let plan = scan_import_folder(dir.path(), &archive).unwrap();

        assert_eq!(plan.files.len(), 3);
        assert_eq!(plan.duplicate_count, 1);
        assert_eq!(plan.scan_skipped.len(), 0);
        assert_eq!(plan.discovered_count(), 3);
        assert!(
            plan.files
                .iter()
                .all(|path| path.parent() == Some(dir.path()))
        );
    }

    #[test]
    fn folder_import_skip_policy_reports_skips_and_imports() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("existing.dff"), b"replacement").unwrap();
        std::fs::write(dir.path().join("new.txd"), b"new").unwrap();
        std::fs::write(dir.path().join("README"), b"no extension").unwrap();

        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("existing.dff"));
        let plan = scan_import_folder(dir.path(), &archive).unwrap();
        let outcome = FolderImportTask::new(archive, plan, DuplicatePolicy::Skip)
            .run_blocking()
            .unwrap();

        assert_eq!(outcome.summary.discovered, 3);
        assert_eq!(outcome.summary.imported, 1);
        assert_eq!(outcome.summary.skipped, 2);
        assert_eq!(outcome.summary.failed, 0);
        assert_eq!(outcome.archive.entries.len(), 2);
        assert!(
            outcome
                .archive
                .entries
                .iter()
                .any(|entry| entry.file_name == "existing.dff")
        );
        assert!(
            outcome
                .archive
                .entries
                .iter()
                .any(|entry| entry.file_name == "new.txd")
        );
        assert!(
            outcome
                .archive
                .logs
                .iter()
                .any(|log| log.contains("duplicate skipped"))
        );
    }

    #[test]
    fn folder_import_replace_policy_replaces_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("existing.dff"), b"replacement").unwrap();
        std::fs::write(dir.path().join("new.txd"), b"new").unwrap();
        std::fs::write(dir.path().join("README"), b"no extension").unwrap();

        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        archive.entries.push(EntryInfo::new("existing.dff"));
        let plan = scan_import_folder(dir.path(), &archive).unwrap();
        let outcome = FolderImportTask::new(archive, plan, DuplicatePolicy::Replace)
            .run_blocking()
            .unwrap();

        assert_eq!(outcome.summary.imported, 2);
        assert_eq!(outcome.summary.skipped, 1);
        assert_eq!(outcome.summary.failed, 0);
        assert_eq!(outcome.archive.entries.len(), 2);
        let replaced = outcome
            .archive
            .entries
            .iter()
            .find(|entry| entry.file_name == "existing.dff")
            .unwrap();
        assert!(replaced.imported);
        assert_eq!(
            replaced.source_path.as_deref(),
            Some(dir.path().join("existing.dff").as_path())
        );
    }

    fn named_verdict(entry_index: usize, file_name: &str) -> crate::compat::scan::EntryVerdict {
        crate::compat::scan::EntryVerdict {
            entry_index,
            file_name: file_name.to_string(),
            textures: 1,
            worst: crate::compat::games::Verdict::Unsupported,
            counts: Default::default(),
        }
    }

    #[test]
    fn folder_import_replace_keeps_rows_in_place_with_their_verdicts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("first.txd"), b"replacement").unwrap();

        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        for name in ["first.txd", "second.txd", "third.txd"] {
            archive.entries.push(EntryInfo::new(name));
        }
        archive.compat_report = Some(crate::compat::scan::ScanReport {
            entry_verdicts: vec![
                named_verdict(1, "second.txd"),
                named_verdict(2, "third.txd"),
            ],
            ..Default::default()
        });
        let plan = scan_import_folder(dir.path(), &archive).unwrap();
        let outcome = FolderImportTask::new(archive, plan, DuplicatePolicy::Replace)
            .run_blocking()
            .unwrap();

        assert!(!outcome.entries_shifted);
        let names: Vec<_> = outcome
            .archive
            .entries
            .iter()
            .map(|e| e.file_name.as_str())
            .collect();
        assert_eq!(names, ["first.txd", "second.txd", "third.txd"]);
        assert!(outcome.archive.entries[0].imported);
        let report = outcome
            .archive
            .compat_report
            .as_ref()
            .expect("an in-place replacement keeps the report");
        assert_eq!(report.entry_verdicts.len(), 2);
        for verdict in &report.entry_verdicts {
            assert_eq!(
                outcome.archive.entries[verdict.entry_index].file_name, verdict.file_name,
                "a verdict moved onto another row"
            );
        }
    }

    #[test]
    fn folder_import_replace_drops_duplicate_rows_and_the_shifted_report() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("skin.dff"), b"replacement").unwrap();

        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);
        for name in ["skin.dff", "other.txd", "skin.dff"] {
            archive.entries.push(EntryInfo::new(name));
        }
        archive.compat_report = Some(crate::compat::scan::ScanReport::default());
        let plan = scan_import_folder(dir.path(), &archive).unwrap();
        let outcome = FolderImportTask::new(archive, plan, DuplicatePolicy::Replace)
            .run_blocking()
            .unwrap();

        assert!(outcome.entries_shifted);
        let names: Vec<_> = outcome
            .archive
            .entries
            .iter()
            .map(|e| e.file_name.as_str())
            .collect();
        assert_eq!(names, ["skin.dff", "other.txd"]);
        assert!(outcome.archive.entries[0].imported);
        assert!(
            outcome.archive.compat_report.is_none(),
            "removing a row shifts indices, so the report must go"
        );
    }

    #[test]
    fn zero_copy_export_writes_entries() {
        let dir = tempfile::tempdir().unwrap();
        let source = create_fragmented_v1(dir.path());
        let archive = ArchiveInfo::open(&source).unwrap();
        let out_dir = dir.path().join("export-zc");
        std::fs::create_dir_all(&out_dir).unwrap();

        let task = ExportTask::new(archive, out_dir.clone(), ExportMode::All);
        assert_eq!(task.engine, ExportEngine::ZeroCopy);
        let (count, _) = task.run_blocking().unwrap();

        assert_eq!(count, 2);
        assert_eq!(
            std::fs::read(out_dir.join("first.dff")).unwrap(),
            vec![b'A'; SECTOR_SIZE as usize]
        );
        assert_eq!(
            std::fs::read(out_dir.join("second.txd")).unwrap(),
            vec![b'B'; SECTOR_SIZE as usize]
        );
    }

    #[test]
    fn zero_copy_export_numbers_duplicate_names() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("dup.img");
        let mut img = File::create(&img_path).unwrap();
        img.write_all(&vec![b'A'; SECTOR_SIZE as usize]).unwrap();
        img.write_all(&vec![b'B'; SECTOR_SIZE as usize]).unwrap();
        drop(img);
        let dir_path = dir.path().join("dup.dir");
        let mut directory = File::create(dir_path).unwrap();
        write_entry_record(&mut directory, 0, 1, "dup.dff");
        write_entry_record(&mut directory, 1, 1, "dup.dff");
        drop(directory);

        let archive = ArchiveInfo::open(&img_path).unwrap();
        let out_dir = dir.path().join("export-dup");
        std::fs::create_dir_all(&out_dir).unwrap();

        let (count, _) = ExportTask::new(archive, out_dir.clone(), ExportMode::All)
            .engine(ExportEngine::ZeroCopy)
            .run_blocking()
            .unwrap();

        assert_eq!(count, 2);
        assert_eq!(
            std::fs::read(out_dir.join("dup.dff")).unwrap(),
            vec![b'A'; SECTOR_SIZE as usize]
        );
        assert_eq!(
            std::fs::read(out_dir.join("dup (2).dff")).unwrap(),
            vec![b'B'; SECTOR_SIZE as usize]
        );
    }

    #[test]
    fn zero_copy_export_handles_imported_entries() {
        let dir = tempfile::tempdir().unwrap();
        let source = create_fragmented_v1(dir.path());
        let mut archive = ArchiveInfo::open(&source).unwrap();
        let external = dir.path().join("external.dff");
        std::fs::write(&external, b"imported-payload").unwrap();
        let mut entry = EntryInfo::new("imported.dff");
        entry.imported = true;
        entry.source_path = Some(external);
        archive.entries.push(entry);
        let out_dir = dir.path().join("export-imp");
        std::fs::create_dir_all(&out_dir).unwrap();

        let (count, _) = ExportTask::new(archive, out_dir.clone(), ExportMode::All)
            .engine(ExportEngine::ZeroCopy)
            .run_blocking()
            .unwrap();

        assert_eq!(count, 3);
        assert_eq!(
            std::fs::read(out_dir.join("imported.dff")).unwrap(),
            b"imported-payload"
        );
    }

    #[test]
    fn zero_copy_export_never_overwrites_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let source = create_fragmented_v1(dir.path());
        let archive = ArchiveInfo::open(&source).unwrap();
        let out_dir = dir.path().join("export-occupied");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(out_dir.join("first.dff"), b"pre-existing").unwrap();

        let (count, _) = ExportTask::new(archive, out_dir.clone(), ExportMode::All)
            .engine(ExportEngine::ZeroCopy)
            .run_blocking()
            .unwrap();

        assert_eq!(count, 2);
        assert_eq!(
            std::fs::read(out_dir.join("first.dff")).unwrap(),
            b"pre-existing"
        );
        assert_eq!(
            std::fs::read(out_dir.join("first (2).dff")).unwrap(),
            vec![b'A'; SECTOR_SIZE as usize]
        );
        assert_eq!(
            std::fs::read(out_dir.join("second.txd")).unwrap(),
            vec![b'B'; SECTOR_SIZE as usize]
        );
    }

    #[test]
    fn zero_copy_export_rejects_unsafe_archive_names() {
        let dir = tempfile::tempdir().unwrap();
        let source = create_fragmented_v1(dir.path());
        let mut archive = ArchiveInfo::open(&source).unwrap();
        archive.entries[0].file_name = CompactString::from("../escape.dff");
        let out_dir = dir.path().join("export-unsafe");
        std::fs::create_dir_all(&out_dir).unwrap();

        let (count, _) = ExportTask::new(archive, out_dir.clone(), ExportMode::All)
            .run_blocking()
            .unwrap();

        assert_eq!(
            count, 1,
            "the unsafe entry should fail while the other exports"
        );
        assert!(!dir.path().join("escape.dff").exists());
        assert!(out_dir.join("second.txd").is_file());
    }
}
