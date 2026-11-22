//! Changes since the saved index, kept beside it instead of copied into it.
//!
//! The saved table (`index.map`) is mapped read-only. Without this, a change
//! to one file meant building a whole new table on the heap (4M rows, about
//! 375 MB, and the CPU to copy them) until the next save. A [`Delta`] holds
//! only what changed: which saved rows no longer count (`removed`), and the
//! entries now at those places (`added`, a small table in path order).
//! Searches read both (`query::search`); saving merges them into a new
//! saved table ([`Delta::merged`]) and starts a new, empty delta.
use crate::table::{Builder, Table};
use std::sync::OnceLock;

pub struct Delta {
    /// One bit per row of the saved table: set when the row was removed or
    /// replaced since.
    removed: Vec<u64>,
    removed_count: usize,
    /// Entries added or changed since, in path order.
    added: Table,
    /// The saved table with this delta applied, built on first need (the
    /// few operators that compare entries across the whole index).
    merged: OnceLock<Table>,
}
impl std::fmt::Debug for Delta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Delta(-{} +{})", self.removed_count, self.added.len())
    }
}
impl Delta {
    /// No changes yet over a saved table of `rows` rows.
    pub fn new(rows: usize) -> Self {
        Self {
            removed: vec![0; rows.div_ceil(64)],
            removed_count: 0,
            added: Table::default(),
            merged: OnceLock::new(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.removed_count == 0 && self.added.is_empty()
    }
    pub fn is_removed(&self, row: usize) -> bool {
        self.removed
            .get(row / 64)
            .is_some_and(|w| w & (1 << (row % 64)) != 0)
    }
    /// The removed rows as bit words (row `i` is bit `i % 64` of word `i / 64`).
    pub fn removed_words(&self) -> &[u64] {
        &self.removed
    }
    pub fn removed_count(&self) -> usize {
        self.removed_count
    }
    pub fn added(&self) -> &Table {
        &self.added
    }
    /// How many entries the index has with this delta applied.
    pub fn len(&self, base: &Table) -> usize {
        base.len() - self.removed_count + self.added.len()
    }
    /// The delta after the folder (or file) `subtree` was looked at again:
    /// every saved row at or below it, and every row added there before,
    /// gives way to `fresh`, its rows now (in path order, all at or below
    /// `subtree`; empty when it is gone).
    pub fn replace(&self, base: &Table, subtree: &[u8], fresh: &Table) -> Self {
        let mut removed = self.removed.clone();
        let mut removed_count = self.removed_count;
        let start = base.lower_bound(subtree);
        let end = base.subtree_end(start, subtree);
        for row in start..end {
            let (word, bit) = (row / 64, 1_u64 << (row % 64));
            if removed[word] & bit == 0 {
                removed[word] |= bit;
                removed_count += 1;
            }
        }
        let old = &self.added;
        let from = old.lower_bound(subtree);
        let to = old.subtree_end(from, subtree);
        let mut builder = Builder::with_capacity(old.len() - (to - from) + fresh.len());
        builder.copy_range(old, 0, from);
        builder.copy_range(fresh, 0, fresh.len());
        builder.copy_range(old, to, old.len());
        Self {
            removed,
            removed_count,
            added: builder.finish(),
            merged: OnceLock::new(),
        }
    }
    /// The saved table with this delta applied, as one table: the rows still
    /// current and the added ones, interleaved in path order. Built once per
    /// delta and kept (on the heap) while it lasts.
    pub fn merged(&self, base: &Table) -> &Table {
        self.merged.get_or_init(|| self.merge(base))
    }
    /// Whether `merged` was built: a full copy on the heap, which the next
    /// compaction turns into the saved (mapped) table.
    pub fn has_merged(&self) -> bool {
        self.merged.get().is_some()
    }
    /// `merged`, built afresh and owned: for saving.
    pub fn merge(&self, base: &Table) -> Table {
        let mut builder = Builder::with_capacity(self.len(base));
        let mut cursor = 0;
        let mut path = Vec::new();
        for i in 0..self.added.len() {
            self.added.write_path(i, &mut path);
            let until = base.lower_bound(&path).max(cursor);
            self.copy_live(&mut builder, base, cursor, until);
            cursor = until;
            builder.push_from(&self.added, i);
        }
        self.copy_live(&mut builder, base, cursor, base.len());
        builder.finish()
    }
    /// Copies the rows of `from..to` that were not removed, a run at a time.
    fn copy_live(&self, builder: &mut Builder, base: &Table, from: usize, to: usize) {
        let mut row = from;
        while row < to {
            while row < to && self.is_removed(row) {
                row += 1;
            }
            let start = row;
            while row < to && !self.is_removed(row) {
                row += 1;
            }
            builder.copy_range(base, start, row);
        }
    }
    /// The rows at or below `path` with this delta applied, as a small table
    /// (what a rescan of `path` replaces; for the change history).
    pub fn subtree(&self, base: &Table, path: &[u8]) -> Table {
        let mut builder = Builder::default();
        let start = base.lower_bound(path);
        let end = base.subtree_end(start, path);
        let from = self.added.lower_bound(path);
        let to = self.added.subtree_end(from, path);
        let mut cursor = start;
        let mut added = Vec::new();
        for i in from..to {
            self.added.write_path(i, &mut added);
            let until = base.lower_bound(&added).clamp(cursor, end);
            self.copy_live(&mut builder, base, cursor, until);
            cursor = until;
            builder.push_from(&self.added, i);
        }
        self.copy_live(&mut builder, base, cursor, end);
        builder.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Entry, Kind};

    fn table(paths: &[&str]) -> Table {
        let entries = paths
            .iter()
            .map(|p| {
                let kind = if p.ends_with('/') {
                    Kind::Folder
                } else {
                    Kind::File
                };
                Entry::new(p.trim_end_matches('/').as_bytes().to_vec(), kind, 1, 0)
            })
            .collect();
        Table::from_entries(entries)
    }
    fn paths(table: &Table) -> Vec<String> {
        (0..table.len())
            .map(|i| String::from_utf8(table.path(i)).unwrap())
            .collect()
    }

    #[test]
    fn replacing_subtrees_matches_a_rebuilt_table() {
        let base = table(&[
            "/r/", "/r/a/", "/r/a/1", "/r/a/2", "/r/b/", "/r/b/3", "/r/c",
        ]);
        let delta = Delta::new(base.len());
        assert!(delta.is_empty());
        // /r/a now holds 2 and 4; /r/b is gone; /r/d appeared.
        let delta = delta
            .replace(&base, b"/r/a", &table(&["/r/a/", "/r/a/2", "/r/a/4"]))
            .replace(&base, b"/r/b", &table(&[]))
            .replace(&base, b"/r/d", &table(&["/r/d"]));
        assert_eq!(delta.removed_count(), 5);
        assert_eq!(paths(delta.added()), ["/r/a", "/r/a/2", "/r/a/4", "/r/d"]);
        let expected = ["/r", "/r/a", "/r/a/2", "/r/a/4", "/r/c", "/r/d"];
        assert_eq!(paths(delta.merged(&base)), expected);
        assert_eq!(delta.len(&base), expected.len());
        // Looking at /r/a again replaces what was added there before.
        let again = delta.replace(&base, b"/r/a", &table(&["/r/a/"]));
        assert_eq!(paths(&again.merge(&base)), ["/r", "/r/a", "/r/c", "/r/d"]);
        // One folder's current rows, from the saved table and the delta.
        assert_eq!(
            paths(&delta.subtree(&base, b"/r/a")),
            ["/r/a", "/r/a/2", "/r/a/4"]
        );
        assert_eq!(paths(&delta.subtree(&base, b"/r")), expected);
        assert!(delta.subtree(&base, b"/r/b").is_empty());
    }
}
