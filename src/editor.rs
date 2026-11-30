use std::path::{Path, PathBuf};

use compact_str::CompactString;

use crate::archive::{ArchiveInfo, EntryInfo};
use crate::collections::{HashMap, HashSet};
use crate::i18n::t;
use crate::parser::{
    ImgVersion, ImportEntryResult, PreparedImportBatch, SECTOR_SIZE, import_entry_with_result,
};
use crate::sort::SortChain;

/// A name an import would put on an existing row, with the user's choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateImport {
    /// The first clashing file's name, as shown in the dialog.
    pub name: String,
    /// Lowercase name, the key the games and the importer match on.
    pub key: CompactString,
    pub existing_bytes: u64,
    /// Size of the file that would take the row.
    pub incoming_bytes: u64,
    /// Ticked: replace the entry. Unticked: skip the file.
    pub replace: bool,
}

/// Size the entry table lists for an entry: patched bytes when present,
/// otherwise the sector-rounded size the archive stores.
fn listed_bytes(entry: &EntryInfo) -> u64 {
    entry
        .override_bytes
        .as_ref()
        .map(|bytes| bytes.len() as u64)
        .unwrap_or(u64::from(entry.sector) * SECTOR_SIZE)
}

/// What [`Editor::apply_prepared_import`] did with a batch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportApplied {
    pub added: usize,
    pub replaced: usize,
    /// Duplicates the caller chose to skip.
    pub skipped: usize,
    /// Duplicate rows were removed, so entry indices moved.
    pub shifted: bool,
}

impl ImportApplied {
    pub fn imported(&self) -> usize {
        self.added + self.replaced
    }
}

#[derive(Debug, Default)]
pub struct Editor {
    archives: Vec<ArchiveInfo>,
    selected_archive: Option<usize>,
    selected_entry: Option<usize>,
    pending_messages: Vec<String>,
    /// Default sort chain copied into newly-opened archives. The
    /// app layer is responsible for keeping this in sync with
    /// `Config::default_sort_chain`.
    default_sort_chain: SortChain,
    /// Literal-type display mode (`Config::literal_file_types`). The
    /// app layer keeps this in sync; it feeds type grouping and the
    /// type sort.
    pub(crate) file_type_literal: bool,
    /// Right-click context selection adds to the existing selection
    /// instead of replacing it (`Config::context_selection_accumulates`).
    pub(crate) context_selection_accumulates: bool,
    /// Last archive id handed out by [`Editor::add_archive`].
    last_archive_uid: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenArchiveError {
    #[error("IMG format not supported")]
    UnsupportedFormat,
    #[error(transparent)]
    OpenFailed(#[from] anyhow::Error),
}

impl Editor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the default sort chain used for newly-opened archives.
    /// The app layer calls this whenever the user reconfigures the
    /// sort so subsequent opens inherit the new setup.
    pub fn set_default_sort_chain(&mut self, chain: SortChain) {
        self.default_sort_chain = chain;
    }

    pub fn archives(&self) -> &[ArchiveInfo] {
        &self.archives
    }

    pub fn archives_mut(&mut self) -> &mut Vec<ArchiveInfo> {
        &mut self.archives
    }

    pub fn selected_archive(&self) -> Option<usize> {
        self.selected_archive
    }

    pub fn selected_archive_mut(&mut self) -> Option<&mut ArchiveInfo> {
        self.selected_archive
            .and_then(|index| self.archives.get_mut(index))
    }

    pub fn selected_entry(&self) -> Option<usize> {
        self.selected_entry
    }

    pub fn take_messages(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_messages)
    }

    pub fn add_message(&mut self, message: String) {
        self.pending_messages.push(message);
    }

    pub fn add_archive(&mut self, mut archive: ArchiveInfo) {
        self.last_archive_uid += 1;
        archive.uid = self.last_archive_uid;
        self.archives.push(archive);
        self.selected_archive = Some(self.archives.len() - 1);
        self.selected_entry = None;
    }

    pub fn add_opened_archive(&mut self, mut archive: ArchiveInfo) -> bool {
        if self.archive_already_open(&archive.file_name, archive.path.as_deref()) {
            return false;
        }

        archive.sort_chain = self.default_sort_chain.clone();
        archive.sync_sort_state_from_chain();
        archive.update_selected_list("", self.file_type_literal);
        self.add_archive(archive);
        true
    }

    pub fn new_archive(&mut self) {
        let name = unique_archive_name(&self.archives, &t::archive_untitled());
        let mut archive = ArchiveInfo::new(name, true, ImgVersion::One);
        archive.sort_chain = self.default_sort_chain.clone();
        archive.sync_sort_state_from_chain();
        self.add_archive(archive);
    }

    pub fn open_archive(&mut self, path: impl Into<PathBuf>) -> Result<(), OpenArchiveError> {
        let path = crate::parser::canonical_img_path(&path.into());
        let file_name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("Untitled")
            .to_string();

        if self.archive_already_open(&file_name, Some(&path)) {
            return Ok(());
        }

        let mut archive = ArchiveInfo::open(path).map_err(OpenArchiveError::OpenFailed)?;
        if archive.version == ImgVersion::Unknown {
            return Err(OpenArchiveError::UnsupportedFormat);
        }

        archive.sort_chain = self.default_sort_chain.clone();
        archive.sync_sort_state_from_chain();
        archive.update_selected_list("", self.file_type_literal);
        self.add_archive(archive);
        Ok(())
    }

    pub fn close_archive(&mut self, index: usize) {
        if index < self.archives.len() {
            self.archives.remove(index);

            self.selected_archive = match self.archives.len() {
                0 => None,
                len => Some((self.selected_archive.unwrap_or(0)).min(len - 1)),
            };
            self.selected_entry = None;
        }
    }

    pub fn close_selected_archive(&mut self) {
        if let Some(index) = self.selected_archive {
            self.close_archive(index);
        }
    }

    pub fn select_archive(&mut self, index: usize) {
        if index < self.archives.len() {
            self.selected_archive = Some(index);
            self.selected_entry = None;
        }
    }

    pub fn set_selected_entry(&mut self, index: Option<usize>) {
        self.selected_entry = index;
    }

    /// Mark a context-menu target as selected without clearing an existing
    /// multi-selection. This matches the original editor's context actions:
    /// the clicked entry is included in Delete/Export while other selected
    /// entries remain selected.
    /// Select an entry for the context menu. In accumulate mode the
    /// entry is added to the selection. In replace mode the selection
    /// is only replaced when the right-clicked entry is NOT already
    /// selected — right-clicking an item that is part of an existing
    /// multi-selection (select-all, shift-click, …) keeps that
    /// selection intact and just opens the menu on it.
    pub fn select_context_entry(&mut self, index: usize) {
        let accumulates = self.context_selection_accumulates;
        if let Some(archive) = self.selected_archive_mut()
            && archive.entries.get(index).is_some()
        {
            let already_selected = archive.entries[index].selected;
            if !accumulates && !already_selected {
                for entry in archive.entries.iter_mut() {
                    entry.selected = false;
                }
            }
            archive.entries[index].selected = true;
            archive.refresh_export_status();
            self.selected_entry = Some(index);
        }
    }

    pub fn select_entry(&mut self, clicked: usize, shift: bool, ctrl: bool) {
        let anchor = self.selected_entry;

        {
            let Some(archive) = self.selected_archive_mut() else {
                return;
            };

            archive.clear_rename();

            if shift {
                // Compute the range in DISPLAY-ROW space (positions
                // within selected_indices), then select the mapped
                // entry indices. This avoids grabbing entries from
                // unrelated types that happen to sit between anchor
                // and clicked in the raw entries array.
                let a = anchor.unwrap_or(clicked);
                // The reverse lookup lets us find display positions in O(1)
                // instead of scanning the filtered list.
                let targets: Vec<usize> = {
                    let a_pos = archive.display_row_of(a);
                    let c_pos = archive.display_row_of(clicked);
                    match (a_pos, c_pos) {
                        (Some(ap), Some(cp)) => {
                            let lo = ap.min(cp);
                            let hi = ap.max(cp);
                            archive.selected_indices[lo..=hi].to_vec()
                        }
                        _ => vec![clicked],
                    }
                };
                for &ei in &targets {
                    if let Some(e) = archive.entries.get_mut(ei) {
                        e.selected = true;
                    }
                }
            } else if !ctrl {
                for e in &mut archive.entries {
                    e.selected = false;
                }
                if let Some(e) = archive.entries.get_mut(clicked) {
                    e.selected = true;
                }
            } else if let Some(e) = archive.entries.get_mut(clicked) {
                e.selected = !e.selected;
            }

            archive.refresh_export_status();
        } // archive borrow drops here

        self.selected_entry = Some(clicked);
    }

    pub fn select_all(&mut self, selected: bool) {
        if let Some(archive) = self.selected_archive_mut() {
            archive.clear_rename();
            for entry in &mut archive.entries {
                entry.selected = selected;
            }
            archive.refresh_export_status();
        }
    }

    pub fn invert_selection(&mut self) {
        if let Some(archive) = self.selected_archive_mut() {
            archive.clear_rename();
            for entry in &mut archive.entries {
                entry.selected = !entry.selected;
            }
            archive.refresh_export_status();
        }
    }

    pub fn clear_selection(&mut self) {
        if let Some(archive) = self.selected_archive_mut() {
            archive.clear_rename();
            for entry in &mut archive.entries {
                entry.selected = false;
            }
            archive.refresh_export_status();
        }
        self.selected_entry = None;
    }

    pub fn delete_selected(&mut self) {
        let literal = self.file_type_literal;
        if let Some(archive) = self.selected_archive_mut() {
            archive.entries.retain(|entry| !entry.selected);
            archive.invalidate_entry_caches();
            archive.update_selected_list("", literal);
            archive.dirty = true;
            self.selected_entry = None;
        }
    }

    pub fn rename_selected(&mut self, new_name: &str) {
        let selected = self.selected_entry;
        let literal = self.file_type_literal;
        if let Some(archive) = self.selected_archive_mut() {
            let version = archive.version;
            if let Some(index) = selected
                && let Some(entry) = archive.entries.get_mut(index)
            {
                // Only the name changes: patched bytes (replaced or generated
                // textures) and the data location must survive a rename.
                entry.rename_for_version(new_name, version);
                archive.invalidate_entry_caches_keeping_report();
                archive.dirty = true;
                archive.update_selected_list("", literal);
            }
            archive.clear_rename();
        }
    }

    pub fn import_files(&mut self, paths: &[PathBuf], replace: bool) {
        let Some(archive) = self.selected_archive_mut() else {
            return;
        };

        Self::append_import_to(archive, paths, replace);
    }

    pub fn update_filtered_list(&mut self, filter: &str) {
        let literal = self.file_type_literal;
        if let Some(archive) = self.selected_archive_mut() {
            archive.update_selected_list(filter, literal);
            archive.update_search = false;
        }
    }

    /// Take a clone of the currently selected archive (returns None if none).
    /// Used by the App layer to launch async I/O tasks without holding &mut self.
    pub fn clone_selected_archive(&self) -> Option<(usize, ArchiveInfo)> {
        let index = self.selected_archive?;
        self.archives.get(index).map(|a| (index, a.clone()))
    }

    /// Replace the archive at `index` (used after an async save completes).
    /// Swap in a new copy of the archive at `index` (a saved, packed or
    /// folder-imported copy of it); the tab keeps its identity.
    pub fn replace_archive(&mut self, index: usize, mut archive: ArchiveInfo) {
        if index < self.archives.len() {
            archive.uid = self.archives[index].uid;
            self.archives[index] = archive;
        }
    }

    pub fn add_log_to(&mut self, index: usize, message: String) {
        if let Some(archive) = self.archives.get_mut(index) {
            archive.add_log(message);
        }
    }

    pub fn append_import(&mut self, index: usize, paths: Vec<PathBuf>, replace: bool) {
        if let Some(archive) = self.archives.get_mut(index) {
            Self::append_import_to(archive, &paths, replace);
        }
    }

    pub fn append_import_to(archive: &mut ArchiveInfo, paths: &[PathBuf], replace: bool) {
        let mut count = 0;
        let mut shifted = false;
        for path in paths {
            if let Ok(ImportEntryResult::Imported(placement)) =
                import_entry_with_result(archive, path, replace)
            {
                count += 1;
                shifted |= placement.shifts_indices();
            }
        }
        Self::finish_import(archive, count, shifted);
    }

    /// The batch files that would land on an existing row: named like an
    /// entry already in `archive` or like an earlier file in the batch. Each
    /// name is listed once, in batch order, and starts ticked for
    /// replacement.
    pub fn duplicate_imports(archive: &ArchiveInfo, entries: &[EntryInfo]) -> Vec<DuplicateImport> {
        if entries.is_empty() {
            return Vec::new();
        }
        let mut holders: HashMap<&str, u64> = HashMap::with_capacity(archive.entries.len());
        for entry in &archive.entries {
            holders
                .entry(entry.file_name_lower.as_str())
                .or_insert_with(|| listed_bytes(entry));
        }
        let mut listed: HashMap<&str, usize> = HashMap::new();
        let mut duplicates: Vec<DuplicateImport> = Vec::new();
        for entry in entries {
            let key = entry.file_name_lower.as_str();
            let incoming_bytes = listed_bytes(entry);
            let Some(&existing_bytes) = holders.get(key) else {
                holders.insert(key, incoming_bytes);
                continue;
            };
            match listed.get(key) {
                // A later file with the same name is the one that would win.
                Some(&at) => duplicates[at].incoming_bytes = incoming_bytes,
                None => {
                    listed.insert(key, duplicates.len());
                    duplicates.push(DuplicateImport {
                        name: entry.file_name.to_string(),
                        key: entry.file_name_lower.clone(),
                        existing_bytes,
                        incoming_bytes,
                        replace: true,
                    });
                }
            }
        }
        duplicates
    }

    /// Merge a prepared batch into `archive`. A file named like an entry
    /// already there, or like an earlier file in the batch, is a duplicate:
    /// `replace` gets its lowercase name and decides whether it is skipped
    /// or put in that entry's row, as [`crate::parser::place_imported_entry`]
    /// does, so a batch never leaves two rows with one name.
    pub fn apply_prepared_import(
        archive: &mut ArchiveInfo,
        batch: PreparedImportBatch,
        replace: impl Fn(&str) -> bool,
    ) -> ImportApplied {
        for line in batch.logs {
            archive.add_log(line);
        }
        let mut applied = ImportApplied::default();
        let mut rows: HashMap<CompactString, usize> = HashMap::new();
        let mut extra_rows: HashMap<CompactString, Vec<usize>> = HashMap::new();
        if !batch.entries.is_empty() {
            rows.reserve(archive.entries.len() + batch.entries.len());
            for (row, entry) in archive.entries.iter().enumerate() {
                if rows.contains_key(entry.file_name_lower.as_str()) {
                    extra_rows
                        .entry(entry.file_name_lower.clone())
                        .or_default()
                        .push(row);
                } else {
                    rows.insert(entry.file_name_lower.clone(), row);
                }
            }
        }

        let mut replaced_rows: HashSet<usize> = HashSet::new();
        let mut removed_rows: Vec<usize> = Vec::new();
        for mut entry in batch.entries {
            match rows.get(entry.file_name_lower.as_str()).copied() {
                None => {
                    rows.insert(entry.file_name_lower.clone(), archive.entries.len());
                    archive.entries.push(entry);
                    applied.added += 1;
                }
                Some(_) if !replace(entry.file_name_lower.as_str()) => {
                    archive.add_log(t::log_import_skipped(
                        entry.file_name.as_str(),
                        t::import_skip_duplicate().as_str(),
                    ));
                    applied.skipped += 1;
                }
                Some(row) => {
                    if let Some(extra) = extra_rows.remove(entry.file_name_lower.as_str()) {
                        removed_rows.extend(extra);
                    }
                    entry.selected = archive.entries[row].selected;
                    archive.entries[row] = entry;
                    replaced_rows.insert(row);
                    applied.replaced += 1;
                }
            }
        }

        if !removed_rows.is_empty() {
            removed_rows.sort_unstable();
            let mut position = 0;
            archive.entries.retain(|_| {
                let keep = removed_rows.binary_search(&position).is_err();
                position += 1;
                keep
            });
            applied.shifted = true;
        } else if !replaced_rows.is_empty()
            && let Some(report) = archive.compat_report.as_mut()
        {
            report
                .entry_verdicts
                .retain(|verdict| !replaced_rows.contains(&verdict.entry_index));
        }

        Self::finish_import(archive, applied.imported(), applied.shifted);
        if applied.replaced > 0 {
            archive.add_log(t::log_replaced_entries(applied.replaced));
        }
        applied
    }

    /// Removing a duplicate row moves later rows, so the index-keyed
    /// compatibility report is dropped then; in-place replacements and
    /// appends keep it.
    fn finish_import(archive: &mut ArchiveInfo, count: usize, shifted: bool) {
        if shifted {
            archive.invalidate_entry_caches();
        } else if count > 0 {
            archive.invalidate_entry_caches_keeping_report();
        }
        if count > 0 {
            archive.dirty = true;
        }
        archive.add_log(t::log_imported_entries(count));
        archive.update_search = true;
    }

    pub fn has_active_progress(&self) -> bool {
        self.archives
            .iter()
            .any(|archive| archive.progress.in_use())
    }

    /// True when this archive is already open: by canonical path when
    /// both carry one (III, VC and SA all ship `gta3.img`, so the name
    /// alone cannot be the identity), otherwise by name for untitled
    /// archives.
    fn archive_already_open(&self, name: &str, path: Option<&Path>) -> bool {
        self.archives
            .iter()
            .any(|archive| match (archive.path.as_deref(), path) {
                (Some(open), Some(candidate)) => same_file(open, candidate),
                _ => archive.file_name == name,
            })
    }
}

/// Best-effort identity for two archive paths: canonicalize both and
/// compare, falling back to a literal comparison when canonicalization
/// fails (e.g. a file vanished between open and now).
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn unique_archive_name(archives: &[ArchiveInfo], base: &str) -> String {
    if !archives.iter().any(|archive| archive.file_name == base) {
        return base.to_string();
    }

    for index in 2..100 {
        let candidate = format!("{base}({index})");
        if !archives
            .iter()
            .any(|archive| archive.file_name == candidate)
        {
            return candidate;
        }
    }

    base.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepared(names: &[&str]) -> PreparedImportBatch {
        PreparedImportBatch {
            entries: names
                .iter()
                .map(|name| {
                    let mut entry = EntryInfo::new(*name);
                    entry.imported = true;
                    entry
                })
                .collect(),
            ..PreparedImportBatch::default()
        }
    }

    fn archive_with(names: &[&str]) -> ArchiveInfo {
        let mut archive = ArchiveInfo::new("test", true, ImgVersion::Two);
        archive
            .entries
            .extend(names.iter().map(|name| EntryInfo::new(*name)));
        archive
    }

    fn verdict(entry_index: usize) -> crate::compat::scan::EntryVerdict {
        crate::compat::scan::EntryVerdict {
            entry_index,
            file_name: String::new(),
            textures: 1,
            worst: crate::compat::games::Verdict::Native,
            counts: Default::default(),
        }
    }

    fn names(archive: &ArchiveInfo) -> Vec<&str> {
        archive
            .entries
            .iter()
            .map(|e| e.file_name.as_str())
            .collect()
    }

    #[test]
    fn renaming_keeps_patched_bytes_and_the_data_source() {
        let mut editor = Editor::new();
        editor.new_archive();
        let mut generated = EntryInfo::new("MyTex.txd");
        generated.imported = true;
        generated.override_bytes = Some(std::sync::Arc::new(b"GENERATED".to_vec()));
        generated.sector = 1;
        editor.archives[0].entries.push(generated);
        editor.selected_entry = Some(0);

        editor.rename_selected("Renamed.txd");

        let entry = &editor.archives[0].entries[0];
        assert_eq!(entry.file_name, "Renamed.txd");
        assert_eq!(entry.file_name_lower, "renamed.txd");
        assert_eq!(
            entry.override_bytes.as_deref().map(Vec::as_slice),
            Some(b"GENERATED".as_slice()),
            "a rename must not throw away the entry's bytes"
        );
        assert!(entry.imported);
        assert_eq!(entry.sector, 1);
    }

    #[test]
    fn duplicate_imports_list_each_clash_once_with_both_sizes() {
        let mut archive = archive_with(&["skin.dff", "a.txd"]);
        archive.entries[0].sector = 40;
        archive.entries[1].sector = 3;
        let mut batch = prepared(&["new.col", "A.TXD", "skin.dff", "new.col", "a.txd"]);
        for (entry, sectors) in batch.entries.iter_mut().zip([1, 4, 44, 2, 5]) {
            entry.sector = sectors;
        }

        let duplicates = Editor::duplicate_imports(&archive, &batch.entries);

        let summary: Vec<_> = duplicates
            .iter()
            .map(|d| {
                (
                    d.name.as_str(),
                    d.key.as_str(),
                    d.existing_bytes / 2048,
                    d.incoming_bytes / 2048,
                    d.replace,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                // The later a.txd is the file that would win the row.
                ("A.TXD", "a.txd", 3, 5, true),
                ("skin.dff", "skin.dff", 40, 44, true),
                // Clashes inside the batch compare against the first file.
                ("new.col", "new.col", 1, 2, true),
            ]
        );
        assert!(Editor::duplicate_imports(&archive, &prepared(&["x.dff"]).entries).is_empty());
    }

    #[test]
    fn prepared_import_replaces_rows_in_place_and_keeps_other_verdicts() {
        let mut archive = archive_with(&["a.txd", "skin.txd", "b.txd"]);
        archive.entries[1].selected = true;
        archive.compat_report = Some(crate::compat::scan::ScanReport {
            entry_verdicts: vec![verdict(0), verdict(1), verdict(2)],
            ..Default::default()
        });

        let applied =
            Editor::apply_prepared_import(&mut archive, prepared(&["SKIN.txd", "new.col"]), |_| {
                true
            });

        assert_eq!(
            applied,
            ImportApplied {
                added: 1,
                replaced: 1,
                skipped: 0,
                shifted: false
            }
        );
        assert_eq!(names(&archive), ["a.txd", "SKIN.txd", "b.txd", "new.col"]);
        assert!(archive.entries[1].imported && archive.entries[1].selected);
        let kept: Vec<_> = archive
            .compat_report
            .as_ref()
            .unwrap()
            .entry_verdicts
            .iter()
            .map(|verdict| verdict.entry_index)
            .collect();
        assert_eq!(kept, [0, 2]);
        assert!(archive.dirty);
        assert!(
            archive
                .logs
                .iter()
                .any(|log| log.contains("Replaced 1 existing entry"))
        );
    }

    #[test]
    fn prepared_import_replace_drops_duplicate_rows_and_shifted_report() {
        let mut archive = archive_with(&["skin.dff", "a.txd", "SKIN.dff", "b.txd"]);
        archive.compat_report = Some(crate::compat::scan::ScanReport::default());

        let applied = Editor::apply_prepared_import(
            &mut archive,
            prepared(&["Skin.DFF", "new.col", "new.col"]),
            |_| true,
        );

        assert_eq!(
            applied,
            ImportApplied {
                added: 1,
                replaced: 2,
                skipped: 0,
                shifted: true
            }
        );
        assert_eq!(names(&archive), ["Skin.DFF", "a.txd", "b.txd", "new.col"]);
        assert!(archive.compat_report.is_none());
    }

    #[test]
    fn prepared_import_follows_the_choice_for_each_name() {
        let mut archive = archive_with(&["keep.dff", "swap.txd"]);

        let applied = Editor::apply_prepared_import(
            &mut archive,
            prepared(&["KEEP.dff", "SWAP.txd"]),
            |name| name == "swap.txd",
        );

        assert_eq!(
            applied,
            ImportApplied {
                added: 0,
                replaced: 1,
                skipped: 1,
                shifted: false
            }
        );
        assert_eq!(names(&archive), ["keep.dff", "SWAP.txd"]);
        assert!(!archive.entries[0].imported && archive.entries[1].imported);
    }

    #[test]
    fn prepared_import_skip_keeps_existing_rows_and_logs_each_skip() {
        let mut archive = archive_with(&["skin.dff", "a.txd"]);
        archive.compat_report = Some(crate::compat::scan::ScanReport {
            entry_verdicts: vec![verdict(1)],
            ..Default::default()
        });

        let applied = Editor::apply_prepared_import(
            &mut archive,
            prepared(&["skin.dff", "new.col", "NEW.col"]),
            |_| false,
        );

        assert_eq!(
            applied,
            ImportApplied {
                added: 1,
                replaced: 0,
                skipped: 2,
                shifted: false
            }
        );
        assert_eq!(names(&archive), ["skin.dff", "a.txd", "new.col"]);
        assert!(!archive.entries[0].imported);
        assert_eq!(
            archive
                .logs
                .iter()
                .filter(|log| log.contains("an entry with this name already exists"))
                .count(),
            2
        );
        assert_eq!(
            archive.compat_report.as_ref().unwrap().entry_verdicts.len(),
            1
        );
    }

    #[test]
    fn same_named_archives_from_different_paths_can_coexist() {
        let dir = tempfile::tempdir().unwrap();
        let iii_dir = dir.path().join("III");
        let sa_dir = dir.path().join("SA");
        std::fs::create_dir(&iii_dir).unwrap();
        std::fs::create_dir(&sa_dir).unwrap();
        let iii = iii_dir.join("gta3.img");
        let sa = sa_dir.join("gta3.img");
        std::fs::write(&iii, b"a").unwrap();
        std::fs::write(&sa, b"b").unwrap();

        let mut editor = Editor::new();
        let mut first = ArchiveInfo::new("gta3", false, ImgVersion::One);
        first.path = Some(iii.clone());
        assert!(editor.add_opened_archive(first));

        // The second gta3.img lives elsewhere: it must open too.
        let mut second = ArchiveInfo::new("gta3", false, ImgVersion::Two);
        second.path = Some(sa.clone());
        assert!(
            editor.add_opened_archive(second),
            "a different path with the same file name is not a duplicate"
        );
        assert_eq!(editor.archives.len(), 2);

        // Re-opening the same file is still refused.
        let mut again = ArchiveInfo::new("gta3", false, ImgVersion::One);
        again.path = Some(iii);
        assert!(!editor.add_opened_archive(again));

        // Untitled archives keep name-based uniqueness.
        let mut untitled = ArchiveInfo::new("gta3", true, ImgVersion::One);
        untitled.path = None;
        assert!(!editor.add_opened_archive(untitled));
    }

    #[test]
    fn new_archive_creates_untitled_tab() {
        let mut editor = Editor::new();
        editor.new_archive();
        assert_eq!(editor.archives.len(), 1);
        assert_eq!(editor.archives[0].file_name, "Untitled");
        assert_eq!(editor.selected_archive, Some(0));
    }

    #[test]
    fn new_archive_avoids_duplicate_names() {
        let mut editor = Editor::new();
        editor.new_archive();
        editor.new_archive();
        assert_eq!(editor.archives[0].file_name, "Untitled");
        assert_eq!(editor.archives[1].file_name, "Untitled(2)");
    }

    #[test]
    fn close_archive_updates_selection() {
        let mut editor = Editor::new();
        editor.new_archive();
        editor.new_archive();
        editor.close_archive(0);
        assert_eq!(editor.archives.len(), 1);
        assert_eq!(editor.selected_archive, Some(0));
    }

    #[test]
    fn select_all_and_invert() {
        let mut editor = Editor::new();
        editor.new_archive();
        editor.archives[0].entries.push(EntryInfo::new("a.dff"));
        editor.archives[0].entries.push(EntryInfo::new("b.txd"));

        editor.select_all(true);
        assert!(editor.archives[0].entries.iter().all(|e| e.selected));

        editor.invert_selection();
        assert!(editor.archives[0].entries.iter().all(|e| !e.selected));
    }

    #[test]
    fn clear_selection_resets_entries_and_anchor() {
        let mut editor = Editor::new();
        editor.new_archive();
        editor.archives[0].entries.push(EntryInfo::new("a.dff"));
        editor.archives[0].entries.push(EntryInfo::new("b.txd"));
        editor.archives[0].entries[0].selected = true;
        editor.archives[0].entries[1].selected = true;
        editor.selected_entry = Some(1);

        editor.clear_selection();

        assert!(editor.archives[0].entries.iter().all(|e| !e.selected));
        assert_eq!(editor.selected_entry, None);
    }

    #[test]
    fn delete_selected_removes_entries() {
        let mut editor = Editor::new();
        editor.new_archive();
        editor.archives[0].entries.push(EntryInfo::new("a.dff"));
        editor.archives[0].entries.push(EntryInfo::new("b.txd"));
        editor.archives[0].entries[0].selected = true;

        editor.delete_selected();
        assert_eq!(editor.archives[0].entries.len(), 1);
        assert_eq!(editor.archives[0].entries[0].file_name, "b.txd");
    }

    #[test]
    fn context_selection_preserves_existing_selection() {
        let mut editor = Editor::new();
        editor.context_selection_accumulates = true;
        editor.new_archive();
        editor.archives[0].entries.push(EntryInfo::new("a.dff"));
        editor.archives[0].entries.push(EntryInfo::new("b.txd"));
        editor.archives[0].entries[0].selected = true;

        editor.select_context_entry(1);

        assert!(editor.archives[0].entries[0].selected);
        assert!(editor.archives[0].entries[1].selected);
        assert_eq!(editor.selected_entry, Some(1));
    }

    #[test]
    fn context_selection_replaces_when_not_accumulating() {
        let mut editor = Editor::new();
        editor.context_selection_accumulates = false;
        editor.new_archive();
        editor.archives[0].entries.push(EntryInfo::new("a.dff"));
        editor.archives[0].entries.push(EntryInfo::new("b.txd"));
        editor.archives[0].entries.push(EntryInfo::new("c.col"));
        editor.archives[0].entries[0].selected = true;
        editor.archives[0].entries[1].selected = true;

        editor.select_context_entry(2);

        assert!(!editor.archives[0].entries[0].selected);
        assert!(!editor.archives[0].entries[1].selected);
        assert!(editor.archives[0].entries[2].selected);
        assert_eq!(editor.selected_entry, Some(2));
    }

    #[test]
    fn context_selection_keeps_multi_selection_when_target_is_selected() {
        let mut editor = Editor::new();
        editor.context_selection_accumulates = false;
        editor.new_archive();
        editor.archives[0].entries.push(EntryInfo::new("a.dff"));
        editor.archives[0].entries.push(EntryInfo::new("b.txd"));
        editor.archives[0].entries.push(EntryInfo::new("c.col"));
        // Select-all style multi-selection.
        editor.archives[0].entries[0].selected = true;
        editor.archives[0].entries[1].selected = true;
        editor.archives[0].entries[2].selected = true;

        editor.select_context_entry(1);

        // Right-clicking an already-selected member keeps the group.
        assert!(editor.archives[0].entries.iter().all(|e| e.selected));
        assert_eq!(editor.selected_entry, Some(1));
    }

    #[test]
    fn rename_selected_updates_entry() {
        let mut editor = Editor::new();
        editor.new_archive();
        editor.archives[0].entries.push(EntryInfo::new("a.dff"));
        editor.selected_entry = Some(0);

        editor.rename_selected("renamed.txd");
        assert_eq!(editor.archives[0].entries[0].file_name, "renamed.txd");
        assert_eq!(editor.archives[0].entries[0].file_type, "Texture");
    }
}
