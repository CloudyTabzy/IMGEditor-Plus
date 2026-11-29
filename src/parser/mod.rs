use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use compact_str::CompactString;
use memmap2::{Mmap, MmapOptions};
use std::sync::Arc;

use crate::archive::{ArchiveInfo, EntryInfo};
use crate::i18n::t;

pub mod col;
pub mod db;
pub mod dff;
pub mod ifp;
pub mod inspector;
pub mod iparser;
pub mod pc_v1;
pub mod pc_v2;
pub mod texture_decoder;
pub mod txd;
pub mod txd_writer;
pub mod unknown;
pub mod xbox360;

pub use inspector::{EntryInspection, inspect_entry_cached, inspect_entry_standalone};
pub use iparser::ImgParser;
pub use pc_v1::PcV1Parser;
pub(crate) use pc_v1::V1ByteOrder;
pub use pc_v2::PcV2Parser;
pub use texture_decoder::DecodedTexture;
pub use unknown::UnknownParser;
pub use xbox360::Xbox360Parser;

pub const SECTOR_SIZE: u64 = 2048;
pub const ENTRY_SIZE: usize = 32;
pub const MAX_ENTRY_NAME_BYTES: usize = 24;
pub const MAX_ENTRY_NAME_LEN: usize = MAX_ENTRY_NAME_BYTES - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImgVersion {
    One,
    Two,
    Xbox360,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportEntryResult {
    Imported(ImportPlacement),
    Skipped { reason: String },
}

/// What an import does with a file named like an entry already in the
/// archive. The games look entries up by exact name, so the choice is
/// between the two files, never keeping both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicatePolicy {
    Skip,
    Replace,
}

/// Where an imported entry landed in the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportPlacement {
    Added,
    /// Took over the row of the same-named entry. `removed` counts further
    /// rows with that name that were dropped; any removal shifts the
    /// indices of the rows after them.
    Replaced {
        removed: usize,
    },
}

impl ImportPlacement {
    pub fn shifts_indices(self) -> bool {
        matches!(self, Self::Replaced { removed } if removed > 0)
    }
}

/// Return the data-file path used by a paired IMG v1 archive.
///
/// IMG v1 archives are represented by a `.img` data file and a sibling
/// `.dir` directory file.  Tools commonly let users select either half of
/// the pair, so all callers should normalize a `.dir` selection before
/// format detection, path identity checks, or parser dispatch.
pub fn canonical_img_path(path: &Path) -> PathBuf {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("dir"))
    {
        let mut canonical = path.to_path_buf();
        canonical.set_extension("img");
        canonical
    } else {
        path.to_path_buf()
    }
}

/// Whether a path is one of the paired IMG v1 archive files accepted by the
/// open/drop surfaces.
pub fn is_img_archive_path(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("img") || extension.eq_ignore_ascii_case("dir")
    })
}

pub fn detect_version(path: &Path) -> ImgVersion {
    let path = canonical_img_path(path);
    if PcV2Parser.is_valid(&path) {
        ImgVersion::Two
    } else if PcV1Parser.is_valid(&path) {
        ImgVersion::One
    } else if Xbox360Parser.is_valid(&path) {
        ImgVersion::Xbox360
    } else {
        ImgVersion::Unknown
    }
}

/// Open `archive` by dispatching to the first parser that recognizes the
/// file, parsing the directory exactly once. Detection order matches
/// [`detect_version`]: IMG v2 (VER2 magic), IMG v1 (little-endian directory
/// pair), Xbox 360 (big-endian directory pair), then [`UnknownParser`],
/// which leaves the archive with zero entries and [`ImgVersion::Unknown`].
///
/// A file that is *recognized* but structurally invalid (e.g. a VER2 header
/// with a truncated directory) surfaces the parser's specific error instead
/// of silently degrading to an unknown-format archive.
pub(crate) fn open_in_detect_order(archive: &mut ArchiveInfo) -> anyhow::Result<()> {
    let Some(path) = archive.path.clone() else {
        anyhow::bail!("new archives do not have a source path");
    };

    if PcV2Parser::recognizes(&path) {
        PcV2Parser.open(archive)?;
        archive.version = ImgVersion::Two;
        return Ok(());
    }

    if PcV1Parser::has_directory_file(&path) {
        if PcV1Parser.open(archive).is_ok() {
            archive.version = ImgVersion::One;
            return Ok(());
        }
        if Xbox360Parser.open(archive).is_ok() {
            archive.version = ImgVersion::Xbox360;
            return Ok(());
        }
    }

    UnknownParser.open(archive)
}

pub fn sector_rounded_size(byte_len: u64) -> u64 {
    if byte_len == 0 {
        SECTOR_SIZE
    } else {
        let remainder = byte_len % SECTOR_SIZE;
        if remainder == 0 {
            byte_len
        } else {
            byte_len + SECTOR_SIZE - remainder
        }
    }
}

pub fn decode_entry_name(raw: &[u8; MAX_ENTRY_NAME_BYTES]) -> CompactString {
    let trimmed = raw.split(|&b| b == 0).next().unwrap_or(&[]);
    CompactString::from_utf8_lossy(trimmed)
}

pub fn encode_entry_name(name: &str) -> [u8; MAX_ENTRY_NAME_BYTES] {
    encode_entry_name_with_limit(name, MAX_ENTRY_NAME_LEN)
}

pub fn encode_entry_name_with_limit(name: &str, max_bytes: usize) -> [u8; MAX_ENTRY_NAME_BYTES] {
    let mut raw = [0u8; MAX_ENTRY_NAME_BYTES];
    let mut len = 0;
    let max_bytes = max_bytes.min(MAX_ENTRY_NAME_BYTES);

    for c in name.chars() {
        let mut buf = [0u8; 4];
        let encoded = c.encode_utf8(&mut buf);
        if len + encoded.len() > max_bytes {
            break;
        }
        raw[len..len + encoded.len()].copy_from_slice(encoded.as_bytes());
        len += encoded.len();
    }

    raw
}

/// Why `name` cannot be an entry name in a `version` archive, or `None` when
/// it can. The games read entry names as printable ASCII, and the parsers
/// refuse anything else on open, so storing e.g. a Cyrillic name would make
/// the saved archive unreadable.
pub fn entry_name_problem(name: &str, version: ImgVersion) -> Option<String> {
    if name.is_empty() {
        return Some(t::entry_name_empty());
    }
    if !name.bytes().all(|byte| (0x20..=0x7E).contains(&byte)) {
        return Some(t::entry_name_not_ascii());
    }
    let limit = entry_name_capacity(version);
    if name.len() > limit {
        return Some(t::entry_name_too_long(limit));
    }
    None
}

pub fn entry_name_capacity(version: ImgVersion) -> usize {
    match version {
        ImgVersion::Xbox360 => MAX_ENTRY_NAME_BYTES,
        _ => MAX_ENTRY_NAME_LEN,
    }
}

pub fn unique_output_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }

    let stem = path.file_stem().unwrap_or_default();
    let ext = path.extension().unwrap_or_default();
    let mut index = 2;

    loop {
        let mut name = format!("{} ({})", stem.to_string_lossy(), index);
        if !ext.is_empty() {
            name.push('.');
            name.push_str(&ext.to_string_lossy());
        }

        let candidate = path.with_file_name(&name);
        if !candidate.exists() {
            return candidate;
        }

        index += 1;
    }
}

/// Validate an archive entry name before using it as an extracted filename.
///
/// Archive directory records are fixed-width strings, not paths.  Keeping the
/// validation at the extraction boundary lets us continue opening old files
/// while preventing traversal, alternate data streams, and Windows device
/// names from escaping the selected output directory.
pub(crate) fn validate_entry_output_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() {
        anyhow::bail!("entry name is empty");
    }
    if name.as_bytes().contains(&0) {
        anyhow::bail!("entry name contains a NUL byte");
    }
    if name.contains(['/', '\\', ':']) {
        anyhow::bail!("entry name is not a single safe filename: {name}");
    }
    if name.ends_with(['.', ' ']) {
        anyhow::bail!("entry name has a trailing dot or space: {name}");
    }

    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        anyhow::bail!("entry name is not a single safe filename: {name}");
    }

    let device_name = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    if matches!(
        device_name.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        anyhow::bail!("entry name is a reserved Windows device name: {name}");
    }

    Ok(())
}

/// Resolve an archive entry to a path beneath `folder` after validating its
/// fixed-width directory name as a filename rather than a user-controlled
/// path.
pub(crate) fn safe_entry_output_path(folder: &Path, name: &str) -> anyhow::Result<PathBuf> {
    validate_entry_output_name(name)?;
    Ok(folder.join(name))
}

/// Create a read-only memory mapping for an opened IMG archive file.
///
/// Centralizes the single `unsafe` `memmap2` boundary in the codebase:
/// - Uses `MmapOptions::no_probe_handle()` (`memmap2 0.9.12+`) so Windows
///   skips the two extra `CreateFileMappingW` write/exec capability probes and
///   maps directly with `PAGE_READONLY` / `FILE_MAP_READ`.
/// - `MmapOptions::map_if_safe()` is unsupported on Windows (it requires
///   kernel-sealed immutable descriptors such as Linux `memfd`), so callers
///   rely on our archive ownership protocol: `ArchiveInfo` holds the sole
///   long-lived `Arc<Mmap>`, drops it (`archive.source_mmap = None`) before
///   replacing an archive in place on save, and background load tasks only
///   borrow short-lived `Arc` clones while parsing.
pub(crate) fn map_archive_file(file: &std::fs::File) -> std::io::Result<Arc<Mmap>> {
    // SAFETY: IMG archives are opened read-only and never mutated through the
    // mapping; in-place saves write to a sibling `.temp` file and drop
    // `archive.source_mmap` before `std::fs::rename`. `no_probe_handle()`
    // guarantees the mapping cannot be widened to writable later.
    let mmap = unsafe { MmapOptions::new().no_probe_handle().map(file)? };
    Ok(Arc::new(mmap))
}

/// Read one entry's bytes from the archive source (preferring `source_mmap`).
pub fn read_entry_data(archive: &ArchiveInfo, entry: &EntryInfo) -> anyhow::Result<Vec<u8>> {
    read_entry_data_with_source(
        entry,
        archive.path.as_deref(),
        archive.source_mmap.as_deref(),
    )
}

pub fn read_entry_header(
    archive: &ArchiveInfo,
    entry: &EntryInfo,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    read_entry_header_standalone(
        entry,
        archive.path.as_deref(),
        archive.source_mmap.as_deref(),
        max_bytes,
    )
}

pub fn read_entry_header_standalone(
    entry: &EntryInfo,
    archive_path: Option<&Path>,
    source_mmap: Option<&Mmap>,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    // Pending edits (texture replacement, save-time fixes) are what the
    // next save writes, so the header must come from them.
    if let Some(bytes) = &entry.override_bytes {
        return Ok(bytes[..bytes.len().min(max_bytes)].to_vec());
    }
    if entry.imported {
        let source = entry
            .source_path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("imported entry has no source path"))?;
        let mut data = Vec::new();
        std::fs::File::open(source)?
            .take(max_bytes as u64)
            .read_to_end(&mut data)?;
        return Ok(data);
    }

    let source = archive_path.ok_or_else(|| anyhow::anyhow!("archive has no source path"))?;
    let offset = u64::from(entry.offset) * SECTOR_SIZE;
    let len = (u64::from(entry.sector) * SECTOR_SIZE).min(max_bytes as u64);

    if let Some(mmap) = source_mmap {
        let mmap_len = mmap.len() as u64;
        let start = offset.min(mmap_len) as usize;
        let end = offset.saturating_add(len).min(mmap_len) as usize;
        return Ok(mmap[start..end].to_vec());
    }

    let mut file = std::fs::File::open(source)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    file.take(len).read_to_end(&mut data)?;
    Ok(data)
}

/// Borrow one entry's bytes from `override_bytes` or `source_mmap` when
/// possible, falling back to an owned read for imported files or unmapped
/// archives. Keeps parallel scans and parsers zero-copy on mapped archives.
pub(crate) fn read_entry_bytes_with_source<'a>(
    entry: &'a EntryInfo,
    archive_source: Option<&Path>,
    source_mmap: Option<&'a Mmap>,
) -> anyhow::Result<std::borrow::Cow<'a, [u8]>> {
    if let Some(bytes) = &entry.override_bytes {
        return Ok(std::borrow::Cow::Borrowed(bytes.as_slice()));
    }
    if entry.imported {
        let source = entry
            .source_path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("imported entry has no source path"))?;
        return Ok(std::borrow::Cow::Owned(read_imported_file(source)?));
    }

    if let Some(mmap) = source_mmap {
        let range = checked_source_entry_range(entry, mmap.len())?;
        return Ok(std::borrow::Cow::Borrowed(&mmap[range]));
    }

    let source = archive_source.ok_or_else(|| anyhow::anyhow!("archive has no source path"))?;
    let size = u64::from(entry.sector) * SECTOR_SIZE;
    let offset = u64::from(entry.offset) * SECTOR_SIZE;
    let mut file = std::fs::File::open(source)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0u8; size as usize];
    file.read_exact(&mut data)?;
    Ok(std::borrow::Cow::Owned(data))
}

/// Zero-copy wrapper over [`read_entry_bytes_with_source`] for callers that
/// hold an [`ArchiveInfo`].
pub(crate) fn read_entry_bytes<'a>(
    archive: &'a ArchiveInfo,
    entry: &'a EntryInfo,
) -> anyhow::Result<std::borrow::Cow<'a, [u8]>> {
    read_entry_bytes_with_source(
        entry,
        archive.path.as_deref(),
        archive.source_mmap.as_deref(),
    )
}

/// Read one entry's bytes from the archive source, preferring the mmap and
/// honoring imported/override entries. Shared by the save, export, and
/// conversion tasks that hold only a path + mmap snapshot.
pub(crate) fn read_entry_data_with_source(
    entry: &EntryInfo,
    archive_source: Option<&Path>,
    source_mmap: Option<&Mmap>,
) -> anyhow::Result<Vec<u8>> {
    read_entry_bytes_with_source(entry, archive_source, source_mmap)
        .map(std::borrow::Cow::into_owned)
}

const ZERO_SECTOR: [u8; SECTOR_SIZE as usize] = [0; SECTOR_SIZE as usize];

/// Size of the entry data as written during save, matching
/// `read_entry_data_with_source` without copying anything.
pub(crate) fn entry_data_size(
    entry: &EntryInfo,
    source_mmap: Option<&Mmap>,
) -> anyhow::Result<u64> {
    if let Some(bytes) = &entry.override_bytes {
        return Ok(sector_rounded_size(bytes.len() as u64));
    }
    if entry.imported {
        let source = entry
            .source_path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("imported entry has no source path"))?;
        let actual = std::fs::metadata(source)?.len();
        return Ok(sector_rounded_size(actual));
    }
    let size = u64::from(entry.sector) * SECTOR_SIZE;
    if let Some(mmap) = source_mmap {
        let range = checked_source_entry_range(entry, mmap.len())?;
        return u64::try_from(range.len())
            .map_err(|_| anyhow::anyhow!("entry data size does not fit in u64"));
    }
    Ok(size)
}

/// Streams one entry's data to `out`, reading straight from the source memory
/// map when available instead of materializing a per-entry `Vec`. Writes
/// exactly `layout_size` bytes, the value `entry_data_size` reported during
/// the layout pass, or fails: the directory is written from that layout, so
/// any other length would shift every later entry.
pub(crate) fn stream_entry_data(
    out: &mut impl Write,
    entry: &EntryInfo,
    layout_size: u64,
    source_path: Option<&Path>,
    source_mmap: Option<&Mmap>,
    source_file: &mut Option<BufReader<std::fs::File>>,
) -> anyhow::Result<()> {
    if let Some(bytes) = &entry.override_bytes {
        out.write_all(bytes)?;
        let actual = bytes.len() as u64;
        let pad = sector_rounded_size(actual) - actual;
        if pad > 0 {
            out.write_all(&ZERO_SECTOR[..pad as usize])?;
        }
        return Ok(());
    }
    if entry.imported {
        let source = entry
            .source_path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("imported entry has no source path"))?;
        let file = std::fs::File::open(source)?;
        let actual = file.metadata()?.len();
        if sector_rounded_size(actual) != layout_size {
            anyhow::bail!(
                "imported file {} changed size during save",
                source.display()
            );
        }
        let copied = std::io::copy(&mut file.take(actual), out)?;
        if copied != actual {
            anyhow::bail!(
                "imported file {} was truncated during save",
                source.display()
            );
        }
        let pad = layout_size - actual;
        if pad > 0 {
            out.write_all(&ZERO_SECTOR[..pad as usize])?;
        }
        return Ok(());
    }

    let size = u64::from(entry.sector) * SECTOR_SIZE;
    let offset = u64::from(entry.offset) * SECTOR_SIZE;

    if let Some(mmap) = source_mmap {
        let range = checked_source_entry_range(entry, mmap.len())?;
        out.write_all(&mmap[range])?;
        return Ok(());
    }

    let source = source_path.ok_or_else(|| anyhow::anyhow!("archive has no source path"))?;
    if source_file.is_none() {
        *source_file = Some(BufReader::with_capacity(
            4 * 1024 * 1024,
            std::fs::File::open(source)?,
        ));
    }
    let reader = source_file.as_mut().expect("source file opened above");
    reader.seek(SeekFrom::Start(offset))?;
    let written = std::io::copy(&mut reader.take(size), out)?;
    if written != size {
        anyhow::bail!("entry data truncated during save");
    }
    Ok(())
}

fn checked_source_entry_range(
    entry: &EntryInfo,
    source_len: usize,
) -> anyhow::Result<std::ops::Range<usize>> {
    let start = u64::from(entry.offset)
        .checked_mul(SECTOR_SIZE)
        .ok_or_else(|| anyhow::anyhow!("entry {} byte offset overflows", entry.file_name))?;
    let size = u64::from(entry.sector)
        .checked_mul(SECTOR_SIZE)
        .ok_or_else(|| anyhow::anyhow!("entry {} byte size overflows", entry.file_name))?;
    let end = start
        .checked_add(size)
        .ok_or_else(|| anyhow::anyhow!("entry {} byte range overflows", entry.file_name))?;
    let source_len = u64::try_from(source_len)
        .map_err(|_| anyhow::anyhow!("source size does not fit in u64"))?;
    if start > source_len || end > source_len {
        anyhow::bail!(
            "entry {} range [{start}, {end}) exceeds source size {source_len}",
            entry.file_name
        );
    }
    let start = usize::try_from(start)
        .map_err(|_| anyhow::anyhow!("entry {} start does not fit in usize", entry.file_name))?;
    let end = usize::try_from(end)
        .map_err(|_| anyhow::anyhow!("entry {} end does not fit in usize", entry.file_name))?;
    Ok(start..end)
}

fn read_imported_file(source: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    let actual_len = std::fs::metadata(source)?.len();
    let rounded_len = sector_rounded_size(actual_len);
    let mut data = vec![0u8; rounded_len as usize];
    let mut file = std::fs::File::open(source)?;
    file.read_exact(&mut data[..actual_len as usize])?;
    Ok(data)
}

pub fn read_entry_data_from_source(
    entry: &EntryInfo,
    archive_source: Option<&std::path::Path>,
) -> anyhow::Result<Vec<u8>> {
    read_entry_data_with_source(entry, archive_source, None)
}

pub fn export_entry_to_file(
    archive: &ArchiveInfo,
    entry: &EntryInfo,
    output_path: &Path,
) -> anyhow::Result<()> {
    validate_entry_output_name(entry.file_name.as_str())?;
    let output_path = unique_output_path(output_path);

    if entry.imported {
        let source = entry
            .source_path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("imported entry has no source path"))?;
        std::fs::copy(source, &output_path)?;
        return Ok(());
    }

    let data = read_entry_bytes(archive, entry)?;
    std::fs::write(&output_path, data.as_ref())?;
    Ok(())
}

#[derive(Debug, Clone)]
pub enum PreparedImportEntry {
    Ready(EntryInfo),
    Skipped { log: Option<String>, reason: String },
}

#[derive(Debug, Clone, Default)]
pub struct PreparedImportBatch {
    pub entries: Vec<EntryInfo>,
    pub logs: Vec<String>,
    pub skipped: usize,
}

pub fn prepare_import_entry(
    path: &Path,
    version: ImgVersion,
) -> anyhow::Result<PreparedImportEntry> {
    if path.extension().is_none() {
        return Ok(PreparedImportEntry::Skipped {
            log: None,
            reason: t::import_skip_no_extension(),
        });
    }

    let metadata = std::fs::metadata(path)?;
    if !metadata.is_file() {
        let reason = t::import_skip_not_file();
        let log = t::log_import_skipped(path.display().to_string(), reason.as_str());
        return Ok(PreparedImportEntry::Skipped {
            log: Some(log),
            reason,
        });
    }

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("import path is not valid UTF-8"))?;

    if let Some(reason) = entry_name_problem(file_name, version) {
        let log = t::log_import_skipped(file_name, reason.as_str());
        return Ok(PreparedImportEntry::Skipped {
            log: Some(log),
            reason,
        });
    }

    let byte_len = metadata.len();
    let mut entry = EntryInfo::new_for_version(file_name, version);
    entry.source_path = Some(path.to_path_buf());
    entry.imported = true;
    entry.sector = (sector_rounded_size(byte_len) / SECTOR_SIZE) as u32;
    Ok(PreparedImportEntry::Ready(entry))
}

const PARALLEL_PREPARE_IMPORT_MIN: usize = 32;

pub fn prepare_import_batch(paths: &[PathBuf], version: ImgVersion) -> PreparedImportBatch {
    let mut batch = PreparedImportBatch {
        entries: Vec::with_capacity(paths.len()),
        ..PreparedImportBatch::default()
    };
    let record = |batch: &mut PreparedImportBatch, outcome: anyhow::Result<PreparedImportEntry>| {
        match outcome {
            Ok(PreparedImportEntry::Ready(entry)) => batch.entries.push(entry),
            Ok(PreparedImportEntry::Skipped { log, .. }) => {
                batch.skipped += 1;
                if let Some(line) = log {
                    batch.logs.push(line);
                }
            }
            Err(_) => {
                batch.skipped += 1;
            }
        }
    };

    if paths.len() >= PARALLEL_PREPARE_IMPORT_MIN {
        use rayon::prelude::*;
        // Large drag-and-drop batches overlap per-file metadata syscalls across
        // workers while preserving exact input order.
        let outcomes: Vec<anyhow::Result<PreparedImportEntry>> = paths
            .par_iter()
            .map(|path| prepare_import_entry(path, version))
            .collect();
        for outcome in outcomes {
            record(&mut batch, outcome);
        }
    } else {
        for path in paths {
            record(&mut batch, prepare_import_entry(path, version));
        }
    }
    batch
}

pub fn import_entry(archive: &mut ArchiveInfo, path: &Path, replace: bool) -> anyhow::Result<()> {
    import_entry_with_result(archive, path, replace).map(|_| ())
}

pub fn import_entry_with_result(
    archive: &mut ArchiveInfo,
    path: &Path,
    replace: bool,
) -> anyhow::Result<ImportEntryResult> {
    match prepare_import_entry(path, archive.version)? {
        PreparedImportEntry::Skipped { log, reason } => {
            if let Some(line) = log {
                archive.add_log(line);
            }
            Ok(ImportEntryResult::Skipped { reason })
        }
        PreparedImportEntry::Ready(entry) => Ok(ImportEntryResult::Imported(place_imported_entry(
            archive, entry, replace,
        ))),
    }
}

/// Append `entry`, or with `replace` put it in the row of the entry with the
/// same name (case-insensitive, as the games look names up).
///
/// Replacing in place keeps that row's index and selection, so the
/// index-keyed compatibility verdicts of every other row stay valid; only
/// the replaced row's verdict, which described the old bytes, is dropped.
/// Further rows with the same name are removed, since the games could only
/// ever use one of them.
pub fn place_imported_entry(
    archive: &mut ArchiveInfo,
    mut entry: EntryInfo,
    replace: bool,
) -> ImportPlacement {
    let existing = if replace {
        archive
            .entries
            .iter()
            .position(|existing| existing.file_name_lower == entry.file_name_lower)
    } else {
        None
    };
    let Some(index) = existing else {
        archive.entries.push(entry);
        return ImportPlacement::Added;
    };

    let name = entry.file_name_lower.clone();
    entry.selected = archive.entries[index].selected;
    archive.entries[index] = entry;
    if let Some(report) = archive.compat_report.as_mut() {
        report
            .entry_verdicts
            .retain(|verdict| verdict.entry_index != index);
    }

    let before = archive.entries.len();
    let mut position = 0;
    archive.entries.retain(|existing| {
        let keep = position <= index || existing.file_name_lower != name;
        position += 1;
        keep
    });
    ImportPlacement::Replaced {
        removed: before - archive.entries.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn sector_rounded_size_examples() {
        assert_eq!(sector_rounded_size(0), SECTOR_SIZE);
        assert_eq!(sector_rounded_size(1), SECTOR_SIZE);
        assert_eq!(sector_rounded_size(SECTOR_SIZE), SECTOR_SIZE);
        assert_eq!(sector_rounded_size(SECTOR_SIZE + 1), SECTOR_SIZE * 2);
    }

    #[test]
    fn encode_decode_ascii_name() {
        let raw = encode_entry_name("player.dff");
        assert_eq!(&raw[..10], b"player.dff");
        assert_eq!(decode_entry_name(&raw), "player.dff");
    }

    #[test]
    fn encode_pads_with_zeros() {
        let raw = encode_entry_name("x");
        assert_eq!(raw[0], b'x');
        assert_eq!(raw[1], 0);
        assert_eq!(raw[MAX_ENTRY_NAME_BYTES - 1], 0);
    }

    #[test]
    fn encode_truncates_long_names() {
        let name = "a".repeat(30);
        let raw = encode_entry_name(&name);
        assert_eq!(raw[MAX_ENTRY_NAME_LEN], 0);
        assert_eq!(decode_entry_name(&raw), "a".repeat(MAX_ENTRY_NAME_LEN));
    }

    #[test]
    fn encode_unicode_respects_byte_budget() {
        let name = "é".repeat(12);
        let raw = encode_entry_name(&name);
        let decoded = decode_entry_name(&raw);
        assert_eq!(decoded.chars().count(), 11);
    }

    #[test]
    fn unique_output_path_avoids_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("file.txt");
        std::fs::write(&base, "x").unwrap();

        assert_eq!(unique_output_path(&base), dir.path().join("file (2).txt"));
    }

    #[test]
    fn extraction_names_are_single_safe_filenames() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            safe_entry_output_path(dir.path(), "model.dff").unwrap(),
            dir.path().join("model.dff")
        );

        for name in [
            "../escape.dff",
            "nested/model.dff",
            r"nested\model.dff",
            r"C:\escape.dff",
            "file:",
            "CON.txt",
            "trailing. ",
        ] {
            assert!(
                safe_entry_output_path(dir.path(), name).is_err(),
                "unsafe entry name was accepted: {name}"
            );
        }
    }

    #[test]
    fn export_rejects_unsafe_archive_names_before_reading_data() {
        let dir = tempfile::tempdir().unwrap();
        let archive = ArchiveInfo::new("test", false, ImgVersion::One);
        let entry = EntryInfo::new("../escape.dff");
        let error = export_entry_to_file(&archive, &entry, &dir.path().join("output")).unwrap_err();
        assert!(error.to_string().contains("safe filename"));
    }

    #[test]
    fn mapped_entry_ranges_are_not_silently_clamped() {
        let mut entry = EntryInfo::new("truncated.dff");
        entry.offset = 1;
        entry.sector = 1;
        let error = checked_source_entry_range(&entry, SECTOR_SIZE as usize).unwrap_err();
        assert!(error.to_string().contains("exceeds source size"));
    }

    #[test]
    fn streaming_rejects_an_imported_file_that_changed_after_layout() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("grown.txd");
        std::fs::write(&source, [1u8; 10]).unwrap();
        let mut entry = EntryInfo::new("grown.txd");
        entry.imported = true;
        entry.source_path = Some(source.clone());
        let layout_size = entry_data_size(&entry, None).unwrap();

        std::fs::write(&source, vec![2u8; SECTOR_SIZE as usize + 1]).unwrap();
        let mut out = Vec::new();
        let error =
            stream_entry_data(&mut out, &entry, layout_size, None, None, &mut None).unwrap_err();
        assert!(error.to_string().contains("changed size during save"));
    }

    #[test]
    fn header_reads_prefer_pending_edits_and_stop_at_the_entry_end() {
        let mut edited = EntryInfo::new("edited.txd");
        edited.override_bytes = Some(std::sync::Arc::new(b"PATCHED".to_vec()));
        let header = read_entry_header_standalone(&edited, None, None, 5).unwrap();
        assert_eq!(header, b"PATCH");

        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("two.img");
        let mut bytes = vec![b'A'; SECTOR_SIZE as usize];
        bytes.extend(vec![b'B'; SECTOR_SIZE as usize]);
        std::fs::write(&archive_path, &bytes).unwrap();
        let mut first = EntryInfo::new("first.dff");
        first.sector = 1;
        let header = read_entry_header_standalone(&first, Some(&archive_path), None, 8192).unwrap();
        assert_eq!(header.len(), SECTOR_SIZE as usize);
        assert!(header.iter().all(|&byte| byte == b'A'));
    }

    #[test]
    fn import_entry_skips_directories_with_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let import_dir = dir.path().join("textures.txd");
        std::fs::create_dir(&import_dir).unwrap();
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::One);

        import_entry(&mut archive, &import_dir, false).unwrap();

        assert!(archive.entries.is_empty());
        assert!(
            archive
                .logs
                .iter()
                .any(|log| log.contains(&t::import_skip_not_file()))
        );
    }

    #[test]
    fn import_skips_names_the_games_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let cyrillic = dir.path().join("текстура.txd");
        std::fs::write(&cyrillic, b"data").unwrap();
        let long = dir.path().join("a_name_well_past_24_bytes.txd");
        std::fs::write(&long, b"data").unwrap();
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::Two);

        for path in [&cyrillic, &long] {
            let result = import_entry_with_result(&mut archive, path, false).unwrap();
            assert!(
                matches!(result, ImportEntryResult::Skipped { .. }),
                "{path:?}"
            );
        }
        assert!(archive.entries.is_empty());
    }

    fn verdict_for(entry_index: usize) -> crate::compat::scan::EntryVerdict {
        crate::compat::scan::EntryVerdict {
            entry_index,
            file_name: String::new(),
            textures: 1,
            worst: crate::compat::games::Verdict::Native,
            counts: Default::default(),
        }
    }

    #[test]
    fn replacing_an_import_keeps_the_row_and_the_other_verdicts() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::Two);
        for name in ["a.dff", "Skin.dff", "b.txd"] {
            archive.entries.push(EntryInfo::new(name));
        }
        archive.entries[1].selected = true;
        archive.compat_report = Some(crate::compat::scan::ScanReport {
            entry_verdicts: vec![verdict_for(1), verdict_for(2)],
            ..Default::default()
        });

        let mut replacement = EntryInfo::new("SKIN.DFF");
        replacement.imported = true;
        let placement = place_imported_entry(&mut archive, replacement, true);

        assert_eq!(placement, ImportPlacement::Replaced { removed: 0 });
        assert!(!placement.shifts_indices());
        let names: Vec<_> = archive
            .entries
            .iter()
            .map(|e| e.file_name.as_str())
            .collect();
        assert_eq!(names, ["a.dff", "SKIN.DFF", "b.txd"]);
        assert!(archive.entries[1].imported && archive.entries[1].selected);
        let verdicts: Vec<_> = archive
            .compat_report
            .as_ref()
            .unwrap()
            .entry_verdicts
            .iter()
            .map(|verdict| verdict.entry_index)
            .collect();
        assert_eq!(verdicts, [2], "only the replaced row's stale verdict goes");
    }

    #[test]
    fn replacing_drops_later_rows_with_the_same_name() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::Two);
        for name in ["skin.dff", "a.dff", "skin.dff", "b.txd"] {
            archive.entries.push(EntryInfo::new(name));
        }

        let placement = place_imported_entry(&mut archive, EntryInfo::new("skin.dff"), true);

        assert_eq!(placement, ImportPlacement::Replaced { removed: 1 });
        assert!(placement.shifts_indices());
        let names: Vec<_> = archive
            .entries
            .iter()
            .map(|e| e.file_name.as_str())
            .collect();
        assert_eq!(names, ["skin.dff", "a.dff", "b.txd"]);
    }

    #[test]
    fn adding_without_replace_appends_even_on_a_name_clash() {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::Two);
        archive.entries.push(EntryInfo::new("skin.dff"));

        let placement = place_imported_entry(&mut archive, EntryInfo::new("skin.dff"), false);

        assert_eq!(placement, ImportPlacement::Added);
        assert_eq!(archive.entries.len(), 2);
    }

    #[test]
    fn entry_name_problem_accepts_only_printable_ascii_within_capacity() {
        assert_eq!(entry_name_problem("player.dff", ImgVersion::Two), None);
        assert_eq!(entry_name_problem("my file (2).txd", ImgVersion::One), None);
        assert_eq!(
            entry_name_problem("", ImgVersion::Two),
            Some(t::entry_name_empty())
        );
        assert_eq!(
            entry_name_problem("модель.dff", ImgVersion::Two),
            Some(t::entry_name_not_ascii())
        );
        assert_eq!(
            entry_name_problem("tab\tname.dff", ImgVersion::Two),
            Some(t::entry_name_not_ascii())
        );
        let capacity = entry_name_capacity(ImgVersion::Two);
        assert_eq!(
            entry_name_problem(&"x".repeat(capacity + 1), ImgVersion::Two),
            Some(t::entry_name_too_long(capacity))
        );
        assert_eq!(
            entry_name_problem(&"x".repeat(capacity), ImgVersion::Two),
            None
        );
    }

    #[test]
    fn detect_img_v1_format() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("test.img");
        let dir_path = dir.path().join("test.dir");
        std::fs::write(&img_path, vec![0_u8; SECTOR_SIZE as usize]).unwrap();

        let mut record = Vec::new();
        record.extend_from_slice(&0_u32.to_le_bytes());
        record.extend_from_slice(&1_u32.to_le_bytes());
        record.extend_from_slice(&encode_entry_name("entry.dff"));
        std::fs::write(&dir_path, record).unwrap();

        assert_eq!(detect_version(&img_path), ImgVersion::One);
        assert_eq!(detect_version(&dir_path), ImgVersion::One);
        assert_eq!(canonical_img_path(&dir_path), img_path);
        assert!(is_img_archive_path(&dir_path));
        assert!(is_img_archive_path(&img_path));
    }

    #[test]
    fn canonical_img_path_is_case_insensitive_and_preserves_other_paths() {
        let dir = tempfile::tempdir().unwrap();
        let upper_dir = dir.path().join("archive.DIR");
        let other = dir.path().join("archive.bin");

        assert_eq!(
            canonical_img_path(&upper_dir),
            dir.path().join("archive.img")
        );
        assert_eq!(canonical_img_path(&other), other);
        assert!(!is_img_archive_path(&other));
    }

    #[test]
    fn detect_rejects_out_of_range_v1_pair() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("invalid.img");
        let dir_path = dir.path().join("invalid.dir");
        std::fs::write(&img_path, vec![0_u8; SECTOR_SIZE as usize]).unwrap();

        let mut record = Vec::new();
        record.extend_from_slice(&1_u32.to_le_bytes());
        record.extend_from_slice(&1_u32.to_le_bytes());
        record.extend_from_slice(&encode_entry_name("outside.dff"));
        std::fs::write(&dir_path, record).unwrap();

        assert_eq!(detect_version(&img_path), ImgVersion::Unknown);
    }

    #[test]
    fn detect_img_v2_format() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("test.img");
        let mut file = std::fs::File::create(&img_path).unwrap();
        file.write_all(b"VER2").unwrap();
        file.write_all(&0_u32.to_le_bytes()).unwrap();

        assert_eq!(detect_version(&img_path), ImgVersion::Two);
    }

    #[test]
    fn detect_unknown_format() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("test.bin");
        std::fs::File::create(&img_path).unwrap();

        assert_eq!(detect_version(&img_path), ImgVersion::Unknown);
    }
}
