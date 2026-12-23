//! The desktop search capsule's App side: the in-memory index of the desktop folders
//! (the user's and the public one, recursively), the watchers that keep it fresh, and
//! what the capsule's commands do — search as the user types, open a result, remember
//! where the capsule was dragged to, and make or take away the capsule with its setting.
//! The window itself is `crate::desktop_search`; the matching and ranking are
//! `pecofence_core::desktop_index`.

use super::*;
use crate::commands::WM_APP_DESKTOP_SEARCH;
use crate::desktop_search::{DesktopSearch, HEIGHT_DIP, Row as CapsuleRow, WIDTH_DIP};
use pecofence_core::desktop_index::{self, Hit, IndexEntry};
use std::ffi::c_void;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};

/// The control window's timer for a finished scan and for the watchers' debounce.
pub(super) const TIMER_DESKTOP_SEARCH: usize = 174;
/// The most entries the index holds; a desktop past that is truncated (and logged).
const MAX_ENTRIES: usize = 20_000;
/// The deepest folder level indexed (0 is the desktop itself).
const MAX_DEPTH: u32 = 8;
/// The results the capsule shows at once.
const MAX_ROWS: usize = 10;
/// A change on the desktop is taken up this long after the last one.
const RESCAN_DEBOUNCE_MS: u32 = 500;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// One finished scan, handed from its thread to the UI thread.
struct ScanResult {
    generation: u64,
    entries: Vec<IndexEntry>,
    /// Each entry's last-write time (unix seconds), for its icon key.
    mtimes: Vec<i64>,
    truncated: bool,
}

#[derive(Default)]
pub(super) struct DesktopSearchState {
    window: Option<DesktopSearch>,
    entries: Vec<IndexEntry>,
    mtimes: Vec<i64>,
    watchers: Vec<DirWatcher>,
    query: String,
    results: Vec<Hit>,
    selected: usize,
    /// Which scan is current; a result of an older one (the capsule was switched off
    /// and on again meanwhile) is dropped.
    generation: u64,
    scanning: bool,
    /// The desktop changed again while a scan ran: scan once more when it lands.
    dirty_again: bool,
    /// Set by the watcher threads; read on the UI thread.
    dirty: Arc<AtomicBool>,
    slot: Arc<Mutex<Option<ScanResult>>>,
}

impl App {
    /// The capsule follows its setting: made (and its index started) when on, taken
    /// away — window, watchers, index — when off. Called at start-up and whenever the
    /// setting changes.
    pub(super) fn sync_desktop_search(&mut self) {
        let enabled = self.state.config.settings.desktop_search.enabled;
        match (enabled, self.desktop_search.window.is_some()) {
            (true, false) => {
                let (rect, dpi) = self.desktop_search_place();
                match DesktopSearch::create(&self.ctx, rect, dpi) {
                    Ok(capsule) => {
                        let hidden = {
                            let mut anchor = self.anchor.borrow_mut();
                            match anchor.as_mut() {
                                Some(a) => {
                                    a.register_fence(capsule.hwnd(), Some(capsule.shadow_hwnd()));
                                    let hidden = a.fences_hidden();
                                    if !hidden {
                                        a.reanchor("desktop search shown");
                                    }
                                    hidden
                                }
                                None => false,
                            }
                        };
                        if hidden {
                            capsule.set_shown(false);
                        }
                        self.desktop_search.window = Some(capsule);
                        self.start_desktop_search_watchers();
                        self.start_desktop_search_scan();
                        tracing::info!("desktop search on");
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "desktop search capsule was not made");
                    }
                }
            }
            (false, true) => {
                if let Some(capsule) = self.desktop_search.window.take() {
                    if let Some(a) = self.anchor.borrow_mut().as_mut() {
                        a.end_hover_front(capsule.hwnd());
                        a.unregister_fence(capsule.hwnd());
                    }
                    drop(capsule);
                }
                let state = &mut self.desktop_search;
                state.watchers.clear();
                state.entries.clear();
                state.mtimes.clear();
                state.results.clear();
                state.query.clear();
                state.selected = 0;
                state.generation += 1;
                state.scanning = false;
                state.dirty_again = false;
                state.dirty.store(false, Ordering::SeqCst);
                if let Ok(mut slot) = state.slot.lock() {
                    *slot = None;
                }
                window::kill_timer(self.control.hwnd(), TIMER_DESKTOP_SEARCH);
                tracing::info!("desktop search off");
            }
            _ => {}
        }
    }

    /// Where the capsule stands: the remembered place on its monitor, or the default
    /// (centred at the top of the main work area), clamped into the work area.
    fn desktop_search_place(&self) -> (RECT, u32) {
        let settings = &self.state.config.settings.desktop_search;
        let areas = &self.state.work_areas;
        let work = settings
            .monitor
            .as_deref()
            .and_then(|m| areas.iter().find(|a| a.device_path == m || a.gdi_name == m))
            .or_else(|| areas.first());
        let Some(work) = work else {
            return (
                RECT {
                    left: 24,
                    top: 24,
                    right: 24 + WIDTH_DIP as i32,
                    bottom: 24 + HEIGHT_DIP as i32,
                },
                96,
            );
        };
        let scale = work.dpi.max(96) as f32 / 96.0;
        let work_w = (work.right - work.left) as f32 / scale;
        let work_h = (work.bottom - work.top) as f32 / scale;
        let (x, y) = match (settings.x, settings.y) {
            (Some(x), Some(y)) => (x, y),
            _ => desktop_index::default_position(0.0, 0.0, work_w, WIDTH_DIP),
        };
        let (x, y) =
            desktop_index::clamp_position(x, y, WIDTH_DIP, HEIGHT_DIP, 0.0, 0.0, work_w, work_h);
        let left = work.left + (x * scale).round() as i32;
        let top = work.top + (y * scale).round() as i32;
        (
            RECT {
                left,
                top,
                right: left + (WIDTH_DIP * scale).round() as i32,
                bottom: top + (HEIGHT_DIP * scale).round() as i32,
            },
            work.dpi,
        )
    }

    fn start_desktop_search_watchers(&mut self) {
        let control = self.control.hwnd().0 as isize;
        for root in desktop_roots() {
            let dirty = self.desktop_search.dirty.clone();
            let watcher = DirWatcher::start_tree(&root, move |events| {
                if events.iter().any(|e| matches!(e, FsEvent::Overflow)) {
                    tracing::info!("desktop search watcher overflowed; rescanning in full");
                }
                dirty.store(true, Ordering::SeqCst);
                window::post_message(HWND(control as *mut c_void), WM_APP_DESKTOP_SEARCH, 1, 0);
            });
            match watcher {
                Ok(watcher) => self.desktop_search.watchers.push(watcher),
                Err(e) => {
                    tracing::warn!(root = %root.display(), error = %e, "desktop search watcher did not start");
                }
            }
        }
    }

    /// A scan of the desktop folders on its own thread; the result comes back through
    /// the slot and a message to the control window.
    fn start_desktop_search_scan(&mut self) {
        let state = &mut self.desktop_search;
        if state.window.is_none() {
            return;
        }
        if state.scanning {
            state.dirty_again = true;
            return;
        }
        state.generation += 1;
        let generation = state.generation;
        state.scanning = true;
        let slot = state.slot.clone();
        let control = self.control.hwnd().0 as isize;
        let roots = desktop_roots();
        let spawned = std::thread::Builder::new()
            .name("pecofence-desktop-search-scan".to_string())
            .spawn(move || {
                let started = Instant::now();
                let (entries, mtimes, truncated) = scan_desktop(&roots);
                tracing::info!(
                    entries = entries.len(),
                    truncated,
                    ms = started.elapsed().as_millis() as u64,
                    "desktop search index scanned"
                );
                if let Ok(mut slot) = slot.lock() {
                    *slot = Some(ScanResult {
                        generation,
                        entries,
                        mtimes,
                        truncated,
                    });
                }
                window::post_message(HWND(control as *mut c_void), WM_APP_DESKTOP_SEARCH, 0, 0);
            });
        if let Err(e) = spawned {
            self.desktop_search.scanning = false;
            tracing::error!(error = %e, "desktop search scan thread did not start");
        }
    }

    /// The scan/debounce timer: a finished scan replaces the index (and refreshes the
    /// results for the text in the box); a dirtied desktop is rescanned.
    pub(super) fn desktop_search_timer(&mut self) {
        let result = self
            .desktop_search
            .slot
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(result) = result
            && result.generation == self.desktop_search.generation
        {
            let refresh = {
                let state = &mut self.desktop_search;
                state.scanning = false;
                if state.window.is_some() {
                    tracing::info!(
                        entries = result.entries.len(),
                        truncated = result.truncated,
                        "desktop search index ready"
                    );
                    state.entries = result.entries;
                    state.mtimes = result.mtimes;
                    !state.query.trim().is_empty()
                } else {
                    false
                }
            };
            if refresh {
                self.desktop_search_refresh();
            }
        }
        if self.desktop_search.dirty.swap(false, Ordering::SeqCst) {
            if self.desktop_search.scanning {
                self.desktop_search.dirty_again = true;
            } else {
                self.start_desktop_search_scan();
            }
        }
        if self.desktop_search.dirty_again && !self.desktop_search.scanning {
            self.desktop_search.dirty_again = false;
            self.desktop_search.dirty.store(true, Ordering::SeqCst);
            window::set_timer(
                self.control.hwnd(),
                TIMER_DESKTOP_SEARCH,
                RESCAN_DEBOUNCE_MS,
            );
        }
    }

    /// The text in the box changed: search again, from the top.
    pub(super) fn desktop_search_changed(&mut self, text: String) {
        self.desktop_search.query = text;
        self.desktop_search.selected = 0;
        self.desktop_search_refresh();
    }

    fn desktop_search_refresh(&mut self) {
        let hits = {
            let entries = &self.desktop_search.entries;
            let query = &self.desktop_search.query;
            let config = &self.state.config;
            desktop_index::search(entries, query, &|path| config.search_count(path), MAX_ROWS)
        };
        tracing::debug!(
            chars = self.desktop_search.query.chars().count(),
            hits = hits.len(),
            "desktop search ran"
        );
        self.desktop_search.results = hits;
        let len = self.desktop_search.results.len();
        if self.desktop_search.selected >= len {
            self.desktop_search.selected = len.saturating_sub(1);
        }
        let rows: Vec<CapsuleRow> = self
            .desktop_search
            .results
            .iter()
            .map(|hit| {
                let entry = &self.desktop_search.entries[hit.index];
                let mtime = self
                    .desktop_search
                    .mtimes
                    .get(hit.index)
                    .copied()
                    .unwrap_or(0);
                let (icon_key, icon_only) =
                    crate::icons::icon_key_for(&entry.path, entry.is_folder, mtime);
                CapsuleRow {
                    name: entry.display_name.clone(),
                    ranges: hit.ranges.clone(),
                    detail: entry
                        .path
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    path: entry.path.clone(),
                    icon_key,
                    icon_only,
                }
            })
            .collect();
        let selected = self.desktop_search.selected;
        if let Some(capsule) = &self.desktop_search.window {
            capsule.set_rows(rows, selected);
        }
    }

    /// The highlight moves one row, wrapping at both ends.
    pub(super) fn desktop_search_step(&mut self, dir: i32) {
        let len = self.desktop_search.results.len();
        if len == 0 {
            return;
        }
        let selected = (self.desktop_search.selected as i32 + dir).rem_euclid(len as i32) as usize;
        self.desktop_search.selected = selected;
        if let Some(capsule) = &self.desktop_search.window {
            capsule.set_selected(selected);
        }
    }

    pub(super) fn desktop_search_hover(&mut self, row: usize) {
        if row < self.desktop_search.results.len() {
            self.desktop_search.selected = row;
            if let Some(capsule) = &self.desktop_search.window {
                capsule.set_selected(row);
            }
        }
    }

    /// Enter: the highlighted result opens.
    pub(super) fn desktop_search_open(&mut self) {
        let row = self.desktop_search.selected;
        self.desktop_search_open_at(row, false);
    }

    /// Ctrl+Enter: the folder holding the highlighted result opens, with it selected.
    pub(super) fn desktop_search_open_folder(&mut self) {
        let row = self.desktop_search.selected;
        self.desktop_search_open_at(row, true);
    }

    pub(super) fn desktop_search_open_row(&mut self, row: usize) {
        self.desktop_search_open_at(row, false);
    }

    fn desktop_search_open_at(&mut self, row: usize, folder_only: bool) {
        let Some(hit) = self.desktop_search.results.get(row) else {
            return;
        };
        let entry = self.desktop_search.entries[hit.index].clone();
        if !entry.path.exists() {
            // Gone since the scan: drop it from the index and the list, and rescan.
            tracing::info!("desktop search result no longer exists; rescanning");
            self.desktop_search.entries.remove(hit.index);
            if hit.index < self.desktop_search.mtimes.len() {
                self.desktop_search.mtimes.remove(hit.index);
            }
            self.desktop_search.dirty.store(true, Ordering::SeqCst);
            window::set_timer(
                self.control.hwnd(),
                TIMER_DESKTOP_SEARCH,
                RESCAN_DEBOUNCE_MS,
            );
            self.desktop_search_refresh();
            return;
        }
        self.state
            .config
            .note_search_open(&entry.path.to_string_lossy());
        self.state.mark_dirty();
        self.schedule_save();
        self.desktop_search.query.clear();
        self.desktop_search.results.clear();
        self.desktop_search.selected = 0;
        if let Some(capsule) = &self.desktop_search.window {
            capsule.clear_query();
            capsule.blur(false);
        }
        tracing::info!(
            is_folder = entry.is_folder,
            folder_only,
            "desktop search result opened"
        );
        if folder_only {
            open_containing_folder(&entry.path);
        } else {
            self.start_launch(None, entry.path, entry.is_folder, None);
        }
    }

    /// Esc: text in the box clears (and the results collapse, the keyboard staying);
    /// an empty box gives the keyboard back and sinks into the desktop.
    pub(super) fn desktop_search_escape(&mut self) {
        if !self.desktop_search.query.is_empty() {
            self.desktop_search.query.clear();
            self.desktop_search.results.clear();
            self.desktop_search.selected = 0;
            if let Some(capsule) = &self.desktop_search.window {
                capsule.clear_query();
            }
        } else if let Some(capsule) = &self.desktop_search.window {
            capsule.blur(true);
        }
    }

    /// The capsule was dragged: its place (the offset in its monitor's work area, and
    /// which monitor) is remembered.
    pub(super) fn desktop_search_moved(&mut self, rect: RECT) {
        let (cx, cy) = (
            rect.left + (rect.right - rect.left) / 2,
            rect.top + (rect.bottom - rect.top) / 2,
        );
        let areas = &self.state.work_areas;
        let work = areas
            .iter()
            .find(|a| cx >= a.left && cx < a.right && cy >= a.top && cy < a.bottom)
            .or_else(|| areas.first());
        let Some(work) = work else {
            return;
        };
        let scale = work.dpi.max(96) as f32 / 96.0;
        let x = (rect.left - work.left) as f32 / scale;
        let y = (rect.top - work.top) as f32 / scale;
        let monitor = work.device_path.clone();
        let settings = &mut self.state.config.settings.desktop_search;
        settings.x = Some(x);
        settings.y = Some(y);
        settings.monitor = Some(monitor.clone());
        tracing::info!(monitor, x, y, "desktop search capsule place remembered");
        self.settings_mutated();
    }

    /// The theme or wallpaper changed: the capsule redraws with the fences.
    pub(super) fn desktop_search_visuals_changed(&mut self) {
        if let Some(capsule) = &self.desktop_search.window {
            capsule.set_visuals(
                *self.ctx.theme.borrow(),
                self.ctx.backdrops.borrow().clone(),
                self.ctx.shadow_style.get(),
            );
        }
    }

    /// The displays changed: the capsule goes back to its remembered (clamped) place.
    pub(super) fn desktop_search_display_changed(&mut self) {
        if self.desktop_search.window.is_some() {
            let (rect, dpi) = self.desktop_search_place();
            if let Some(capsule) = &self.desktop_search.window {
                capsule.set_place(rect, dpi);
            }
        }
    }

    /// Icons arrived: the capsule draws its rows again if any was pending.
    pub(super) fn desktop_search_icons_ready(&mut self) {
        if let Some(capsule) = &self.desktop_search.window {
            capsule.redraw_icons();
        }
    }

    /// The icon draw keys the capsule's rows use, for the icon prune.
    pub(super) fn desktop_search_needed_icons(&self, icons: &IconCache, out: &mut HashSet<String>) {
        if let Some(capsule) = &self.desktop_search.window {
            capsule.needed_icons(icons, out);
        }
    }

    /// The render stack was rebuilt: the capsule takes a surface of the new device.
    pub(super) fn desktop_search_recreate(&mut self) {
        if let Some(capsule) = &self.desktop_search.window {
            capsule.recreate(self.ctx.stack.clone());
        }
    }
}

/// The two desktop folders, without a duplicate when they are the same folder.
fn desktop_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in [shell::user_desktop(), shell::public_desktop()]
        .into_iter()
        .flatten()
    {
        if !roots.iter().any(|r| {
            r.to_string_lossy()
                .eq_ignore_ascii_case(&root.to_string_lossy())
        }) {
            roots.push(root);
        }
    }
    roots
}

/// Walks the desktop folders breadth-first (so a truncated index keeps the shallow
/// entries), skipping hidden and system entries and `desktop.ini`, and never following
/// a link or junction down — the link itself is indexed, its target is not walked.
fn scan_desktop(roots: &[PathBuf]) -> (Vec<IndexEntry>, Vec<i64>, bool) {
    let mut entries: Vec<IndexEntry> = Vec::new();
    let mut mtimes: Vec<i64> = Vec::new();
    let mut truncated = false;
    let mut queue: VecDeque<(PathBuf, u32)> = roots.iter().map(|r| (r.clone(), 0)).collect();
    'walk: while let Some((dir, depth)) = queue.pop_front() {
        let Ok(listing) = std::fs::read_dir(&dir) else {
            tracing::debug!(dir = %dir.display(), "desktop search scan could not read a folder");
            continue;
        };
        for item in listing.flatten() {
            if entries.len() >= MAX_ENTRIES {
                truncated = true;
                break 'walk;
            }
            let path = item.path();
            let file_name = item.file_name().to_string_lossy().into_owned();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let attrs = meta.file_attributes();
            let hidden_or_system = attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0;
            if !desktop_index::is_indexable(&file_name, hidden_or_system) {
                continue;
            }
            let kind = meta.file_type();
            let is_link = kind.is_symlink() || attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0;
            let is_folder = kind.is_dir() || (is_link && path.is_dir());
            mtimes.push(filetime_to_unix(meta.last_write_time()));
            entries.push(IndexEntry::new(path.clone(), file_name, is_folder, depth));
            if kind.is_dir() && !is_link && depth < MAX_DEPTH {
                queue.push_back((path, depth + 1));
            }
        }
    }
    (entries, mtimes, truncated)
}

/// A Windows FILETIME (100ns ticks since 1601) as unix seconds.
fn filetime_to_unix(ticks: u64) -> i64 {
    (ticks as i64 / 10_000_000) - 11_644_473_600
}

/// Explorer opens the folder holding `path`, with `path` selected (the Peek search's
/// Ctrl+Enter, same shape).
fn open_containing_folder(path: &Path) {
    let before = pecofence_platform::dialogs::explorer_windows();
    // `/select,"<path>"`: quoted as a whole.
    let spawned = std::process::Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn();
    match spawned {
        Ok(_) => pecofence_platform::dialogs::select_after_open(path.to_path_buf(), false, before),
        Err(e) => tracing::warn!(error = %e, "desktop search: Explorer did not start"),
    }
}
