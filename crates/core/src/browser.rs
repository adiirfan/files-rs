//! Pure-Rust browser state: navigation stack, search/sort filtering,
//! multi-selection, favorites, and clipboard management.

use std::collections::HashSet;

use crate::model::{BackendId, ClipMode, Clipboard, Entry, NavTarget, SortBy};

#[derive(Debug)]
pub struct BrowserState {
    pub current: NavTarget,
    pub history: Vec<NavTarget>,
    pub raw_entries: Vec<Entry>,
    pub visible: Vec<Entry>,
    pub query: String,
    pub select_mode: bool,
    pub selected: HashSet<String>,
    pub favorites: HashSet<String>,
    pub clipboard: Option<Clipboard>,
    pub loading: bool,
    pub error: Option<String>,
}

impl Default for BrowserState {
    fn default() -> BrowserState {
        BrowserState {
            current: NavTarget::BrowseHome,
            history: Vec::new(),
            raw_entries: Vec::new(),
            visible: Vec::new(),
            query: String::new(),
            select_mode: false,
            selected: HashSet::new(),
            favorites: HashSet::new(),
            clipboard: None,
            loading: false,
            error: None,
        }
    }
}

impl BrowserState {
    pub fn navigate(&mut self, target: NavTarget) {
        if target != self.current {
            self.history.push(self.current.clone());
            if self.history.len() > 64 {
                self.history.remove(0);
            }
            self.current = target;
        }
        self.select_mode = false;
        self.selected.clear();
        self.query.clear();
        self.error = None;
    }

    pub fn go_up_or_back(&mut self) -> Option<NavTarget> {
        if self.select_mode {
            self.select_mode = false;
            self.selected.clear();
            return None;
        }
        // If inside a nested vault virtual folder, step up to parent folder first.
        if let NavTarget::Vault { path } = &self.current {
            let trimmed = path.trim_matches('/');
            if !trimmed.is_empty() {
                let parent = match trimmed.rsplit_once('/') {
                    Some((p, _)) => format!("/{p}"),
                    None => "/".to_string(),
                };
                let next = NavTarget::Vault { path: parent };
                if self.history.last() == Some(&next) {
                    self.history.pop();
                }
                self.current = next.clone();
                self.query.clear();
                self.error = None;
                return Some(next);
            }
        }
        // If inside a nested directory (below its backend root), step up to parent first.
        if let NavTarget::Directory { backend, path } = &self.current {
            let at_root = match backend {
                BackendId::Local(root) => path.trim_end_matches('/') == root.trim_end_matches('/'),
                BackendId::Remote(_) => path.trim_matches('/').is_empty(),
            };
            if !at_root
                && let Some(parent) = parent_path(path)
            {
                let next = NavTarget::Directory { backend: backend.clone(), path: parent };
                if self.history.last() == Some(&next) {
                    self.history.pop();
                }
                self.current = next.clone();
                self.query.clear();
                self.error = None;
                return Some(next);
            }
        }
        while let Some(prev) = self.history.pop() {
            if prev != self.current {
                self.current = prev.clone();
                self.query.clear();
                self.error = None;
                return Some(prev);
            }
        }
        if self.current != NavTarget::BrowseHome {
            self.current = NavTarget::BrowseHome;
            self.query.clear();
            self.error = None;
            return Some(NavTarget::BrowseHome);
        }
        None
    }

    pub fn set_entries(&mut self, entries: Vec<Entry>, show_hidden: bool, sort: SortBy, desc: bool) {
        self.raw_entries = entries;
        if self.select_mode {
            let existing: HashSet<&str> = self.raw_entries.iter().map(|e| e.path.as_str()).collect();
            self.selected.retain(|p| existing.contains(p.as_str()));
            if self.selected.is_empty() {
                self.select_mode = false;
            }
        }
        self.loading = false;
        self.error = None;
        self.rebuild_visible(show_hidden, sort, desc);
    }

    pub fn rebuild_visible(&mut self, show_hidden: bool, sort: SortBy, desc: bool) {
        let q = self.query.trim().to_ascii_lowercase();
        let mut out: Vec<Entry> = self
            .raw_entries
            .iter()
            .filter(|e| (show_hidden || !e.hidden) && (q.is_empty() || e.name.to_ascii_lowercase().contains(&q)))
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            // Directories always first.
            match (a.is_dir, b.is_dir) {
                (true, false) => return std::cmp::Ordering::Less,
                (false, true) => return std::cmp::Ordering::Greater,
                _ => {}
            }
            let ord = match sort {
                SortBy::Name => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
                SortBy::Date => b.modified.cmp(&a.modified).then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
                SortBy::Size => b.size.cmp(&a.size).then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
                SortBy::Type => {
                    let ext_a = a.name.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
                    let ext_b = b.name.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
                    ext_a.cmp(&ext_b).then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
                }
            };
            if desc { ord.reverse() } else { ord }
        });
        self.visible = out;
    }

    pub fn toggle_select(&mut self, path: &str) {
        self.select_mode = true;
        if !self.selected.remove(path) {
            self.selected.insert(path.to_string());
        }
        if self.selected.is_empty() {
            self.select_mode = false;
        }
    }

    pub fn select_all(&mut self) {
        self.select_mode = !self.visible.is_empty();
        self.selected = self.visible.iter().map(|e| e.path.clone()).collect();
    }

    pub fn selected_entries(&self) -> Vec<Entry> {
        self.visible.iter().filter(|e| self.selected.contains(&e.path)).cloned().collect()
    }

    pub fn stage_clipboard(&mut self, mode: ClipMode, source: BackendId) -> usize {
        let items = self.selected_entries();
        let n = items.len();
        if n > 0 {
            self.clipboard = Some(Clipboard { mode, source, items });
            self.select_mode = false;
            self.selected.clear();
        }
        n
    }

    pub fn toggle_favorite(&mut self, path: &str) -> bool {
        if self.favorites.remove(path) {
            false
        } else {
            self.favorites.insert(path.to_string());
            true
        }
    }
}

/// Parent directory for a POSIX-style path, stopping at root ("/" or "").
pub fn parent_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    match trimmed.rsplit_once('/') {
        Some(("", _)) => Some("/".to_string()),
        Some((p, _)) => Some(p.to_string()),
        None => Some(String::new()),
    }
}

pub fn join_path(base: &str, name: &str) -> String {
    let clean_name = name.trim_start_matches('/');
    if base.is_empty() {
        clean_name.to_string()
    } else if base == "/" {
        format!("/{clean_name}")
    } else {
        format!("{}/{}", base.trim_end_matches('/'), clean_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_dirs_first_and_filters_hidden_and_query() {
        let mut b = BrowserState::default();
        b.set_entries(
            vec![
                Entry::new("b.txt".into(), "/b.txt".into(), false, 10, 100),
                Entry::new(".secret".into(), "/.secret".into(), false, 5, 200),
                Entry::new("Docs".into(), "/Docs".into(), true, 0, 50),
                Entry::new("a.txt".into(), "/a.txt".into(), false, 20, 300),
            ],
            false,
            SortBy::Name,
            false,
        );
        let names: Vec<&str> = b.visible.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Docs", "a.txt", "b.txt"]);

        b.query = "a.".into();
        b.rebuild_visible(true, SortBy::Name, false);
        assert_eq!(b.visible.len(), 1);
        assert_eq!(b.visible[0].name, "a.txt");
    }

    #[test]
    fn parent_and_join_paths() {
        assert_eq!(parent_path("/storage/emulated/0/Download"), Some("/storage/emulated/0".into()));
        assert_eq!(parent_path("/storage"), Some("/".into()));
        assert_eq!(parent_path("/"), None);
        assert_eq!(join_path("/storage/emulated/0", "Download"), "/storage/emulated/0/Download");
        assert_eq!(join_path("", "Movies"), "Movies");
    }

    #[test]
    fn set_entries_prunes_missing_selections() {
        let mut b = BrowserState::default();
        b.set_entries(
            vec![
                Entry::new("a.txt".into(), "/a.txt".into(), false, 10, 100),
                Entry::new("b.txt".into(), "/b.txt".into(), false, 20, 200),
            ],
            false,
            SortBy::Name,
            false,
        );
        b.toggle_select("/a.txt");
        b.toggle_select("/b.txt");
        assert!(b.select_mode);
        assert_eq!(b.selected.len(), 2);

        // Reload without /b.txt: selection should keep only /a.txt.
        b.set_entries(
            vec![Entry::new("a.txt".into(), "/a.txt".into(), false, 10, 100)],
            false,
            SortBy::Name,
            false,
        );
        assert!(b.select_mode);
        assert_eq!(b.selected.len(), 1);
        assert!(b.selected.contains("/a.txt"));

        // Reload empty: selection clears and select_mode exits.
        b.set_entries(Vec::new(), false, SortBy::Name, false);
        assert!(!b.select_mode);
        assert!(b.selected.is_empty());
    }
}
