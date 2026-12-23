//! The desktop search capsule's index logic, kept pure so it can be unit-tested anywhere:
//! which entries belong in the index, what name they show under, how a typed query ranks
//! them, and where the capsule sits. Walking the desktop folders, watching them for changes
//! and drawing the capsule live in the app crate; this module only decides.

use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;

use crate::matcher::match_name;

/// One file or folder on the desktop (the user's or the public one, at any depth).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    /// Full path, as the shell would open it.
    pub path: PathBuf,
    /// The name shown in the results: the file name with a shortcut's `.lnk` dropped
    /// (see [`display_name_for`]). The app may replace it with the shell's display name.
    pub display_name: String,
    /// The real file name, extension included ("微信.lnk"). Matched as well as the display
    /// name, so typing the extension still finds the entry.
    pub file_name: String,
    pub is_folder: bool,
    /// How far below a desktop root the entry sits: 0 on the desktop itself, 1 in a folder
    /// on the desktop, and so on. Shallower entries rank first at equal score.
    pub depth: u32,
}

impl IndexEntry {
    /// An entry for `path` under its real `file_name` (as the directory listing gave it),
    /// with the display name derived from the file name. The file name is passed in rather
    /// than split off the path here, so this stays correct whatever separator the path
    /// uses.
    pub fn new(
        path: impl Into<PathBuf>,
        file_name: impl Into<String>,
        is_folder: bool,
        depth: u32,
    ) -> Self {
        let file_name = file_name.into();
        let display_name = display_name_for(&file_name);
        Self {
            path: path.into(),
            display_name,
            file_name,
            is_folder,
            depth,
        }
    }
}

/// Whether a desktop entry belongs in the index: everything except hidden or system
/// entries and `desktop.ini` (the folder-customisation file Windows keeps on the desktop),
/// whose name is compared without case. The caller reads the attributes; this only decides.
pub fn is_indexable(file_name: &str, is_hidden_or_system: bool) -> bool {
    !is_hidden_or_system && !file_name.is_empty() && !file_name.eq_ignore_ascii_case("desktop.ini")
}

/// The name an entry shows under: a shortcut drops its `.lnk` (any case), everything else
/// keeps its file name whole, extension included. A name that is only the extension
/// (".lnk") is left alone rather than shown blank.
pub fn display_name_for(file_name: &str) -> String {
    match file_name.get(file_name.len().saturating_sub(4)..) {
        Some(ext) if ext.eq_ignore_ascii_case(".lnk") && file_name.len() > 4 => {
            file_name[..file_name.len() - 4].to_string()
        }
        _ => file_name.to_string(),
    }
}

/// One search result: which entry matched, how well, and what to highlight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// Index into the `entries` slice passed to [`search`].
    pub index: usize,
    /// The better of the display-name and file-name match scores (higher is better).
    pub score: u32,
    /// Char-index ranges of the entry's `display_name` to highlight (merged, ascending).
    /// Empty when only the file name matched, as when the query typed the `.lnk`.
    pub ranges: Vec<Range<usize>>,
    /// How often the entry was opened from search before, as `history` reported it.
    pub history: u32,
}

/// Searches `entries` for `query`, best first, at most `limit` hits.
///
/// Both names are matched with [`match_name`] (so pinyin full spelling, initials and mixes
/// work: "wx", "weixin" and "weix" all find 微信), the higher score counts, and the
/// highlight ranges come from the display name. Ranking is score, then how often the entry
/// was opened before (`history`, called with the entry's path as text — feed it
/// `Config::search_count`), then shallower depth, then display name. The same path indexed
/// twice (the two desktop roots overlapping) yields one hit. An empty or blank query, or a
/// `limit` of 0, finds nothing.
pub fn search(
    entries: &[IndexEntry],
    query: &str,
    history: &dyn Fn(&str) -> u32,
    limit: usize,
) -> Vec<Hit> {
    if limit == 0 || query.trim().is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<Hit> = Vec::new();
    // Lower-cased path -> position in `hits`, so a path indexed twice stays one hit.
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let shown = match_name(&entry.display_name, query);
        let file = (entry.file_name != entry.display_name)
            .then(|| match_name(&entry.file_name, query))
            .flatten();
        let Some(score) = shown
            .as_ref()
            .map(|m| m.score)
            .max(file.as_ref().map(|m| m.score))
        else {
            continue;
        };
        let hit = Hit {
            index,
            score,
            ranges: shown.map(|m| m.ranges).unwrap_or_default(),
            history: history(&entry.path.to_string_lossy()),
        };
        let key = entry.path.to_string_lossy().to_lowercase();
        match seen.get(&key) {
            Some(&at) => {
                if hit.score > hits[at].score {
                    hits[at] = hit;
                }
            }
            None => {
                seen.insert(key, hits.len());
                hits.push(hit);
            }
        }
    }
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.history.cmp(&a.history))
            .then_with(|| entries[a.index].depth.cmp(&entries[b.index].depth))
            .then_with(|| {
                entries[a.index]
                    .display_name
                    .to_lowercase()
                    .cmp(&entries[b.index].display_name.to_lowercase())
            })
            .then_with(|| a.index.cmp(&b.index))
    });
    hits.truncate(limit);
    hits
}

/// How far below the work area's top edge the capsule sits by default, in DIPs.
pub const DEFAULT_TOP_OFFSET: f32 = 24.0;

/// The capsule's default place: centred across the work area, [`DEFAULT_TOP_OFFSET`] DIPs
/// below its top. All values are DIPs; `work_x`/`work_y` is the work area's top-left corner
/// and the result is the capsule's top-left corner.
pub fn default_position(work_x: f32, work_y: f32, work_w: f32, capsule_w: f32) -> (f32, f32) {
    let x = work_x + ((work_w - capsule_w) / 2.0).max(0.0);
    (x, work_y + DEFAULT_TOP_OFFSET)
}

/// Moves a capsule of `w`×`h` DIPs at (`x`, `y`) the least amount that keeps it wholly
/// inside the work area (`work_x`, `work_y`, `work_w`, `work_h`), all in DIPs. A capsule
/// wider or taller than the work area is pinned to its left/top edge. Non-finite
/// coordinates fall back to that edge too, so a place remembered from a monitor that went
/// away can never strand the capsule off screen.
pub fn clamp_position(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    work_x: f32,
    work_y: f32,
    work_w: f32,
    work_h: f32,
) -> (f32, f32) {
    let clamp_axis = |v: f32, size: f32, start: f32, span: f32| {
        if !v.is_finite() {
            return start;
        }
        let far = start + (span - size).max(0.0);
        v.clamp(start.min(far), start.max(far))
    };
    (
        clamp_axis(x, w, work_x, work_w),
        clamp_axis(y, h, work_y, work_h),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, is_folder: bool, depth: u32) -> IndexEntry {
        let file_name = path.rsplit('\\').next().unwrap_or(path);
        IndexEntry::new(path, file_name, is_folder, depth)
    }

    fn no_history(_: &str) -> u32 {
        0
    }

    fn names<'a>(entries: &'a [IndexEntry], hits: &[Hit]) -> Vec<&'a str> {
        hits.iter()
            .map(|h| entries[h.index].display_name.as_str())
            .collect()
    }

    #[test]
    fn pinyin_initials_full_and_mixed_find_weixin() {
        let entries = vec![
            entry(r"C:\Users\jk\Desktop\微信.lnk", false, 0),
            entry(r"C:\Users\jk\Desktop\预算表.xlsx", false, 0),
            entry(r"C:\Users\jk\Desktop\notes.txt", false, 0),
        ];
        for query in ["wx", "weixin", "weix", "wexin", "微信", "WX"] {
            let hits = search(&entries, query, &no_history, 10);
            assert_eq!(names(&entries, &hits), ["微信"], "{query}");
            assert_eq!(hits[0].ranges.len(), 1, "{query}");
            assert_eq!(hits[0].ranges[0], 0..2, "{query}");
        }
        let hits = search(&entries, "ysb", &no_history, 10);
        assert_eq!(names(&entries, &hits), ["预算表.xlsx"]);
    }

    #[test]
    fn shortcut_matches_by_both_names() {
        let entries = vec![entry(r"C:\Users\jk\Desktop\微信.lnk", false, 0)];
        assert_eq!(entries[0].display_name, "微信");
        assert_eq!(entries[0].file_name, "微信.lnk");
        // The extension typed out still finds it, with nothing to highlight in "微信".
        let hits = search(&entries, "微信.lnk", &no_history, 10);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].ranges.is_empty());
        let hits = search(&entries, "lnk", &no_history, 10);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn display_name_drops_only_a_real_lnk() {
        assert_eq!(display_name_for("微信.lnk"), "微信");
        assert_eq!(display_name_for("微信.LNK"), "微信");
        assert_eq!(display_name_for("a.LnK"), "a");
        assert_eq!(display_name_for(".lnk"), ".lnk");
        assert_eq!(display_name_for("lnk"), "lnk");
        assert_eq!(display_name_for("微信.lnk.txt"), "微信.lnk.txt");
        assert_eq!(display_name_for("预算表.xlsx"), "预算表.xlsx");
        assert_eq!(display_name_for("文件夹"), "文件夹");
        assert_eq!(display_name_for(""), "");
    }

    #[test]
    fn desktop_ini_and_hidden_or_system_are_not_indexed() {
        assert!(!is_indexable("desktop.ini", false));
        assert!(!is_indexable("Desktop.INI", false));
        assert!(!is_indexable("DESKTOP.INI", false));
        assert!(!is_indexable("微信.lnk", true));
        assert!(!is_indexable("", false));
        assert!(is_indexable("微信.lnk", false));
        assert!(is_indexable("desktop.ini.txt", false));
        assert!(is_indexable("my desktop.ini", false));
    }

    #[test]
    fn ranking_is_score_then_history_then_depth_then_name() {
        let entries = vec![
            entry(r"C:\Desktop\报告\周报告.docx", false, 1),
            entry(r"C:\Desktop\报告.docx", false, 0),
            entry(r"C:\Desktop\报告模板.docx", false, 0),
            entry(r"C:\Desktop\月报告.docx", false, 0),
        ];
        // Score decides first (exact stem, then prefix, then substring); within the
        // substring pair the often-opened one wins over the deeper one.
        let history = |p: &str| if p.contains("月报告") { 5 } else { 0 };
        let hits = search(&entries, "报告", &history, 10);
        assert_eq!(
            names(&entries, &hits),
            ["报告.docx", "报告模板.docx", "月报告.docx", "周报告.docx"]
        );
        assert_eq!(hits[2].history, 5);

        // At equal score and history, shallower first, then display name.
        let entries = vec![
            entry(r"C:\Desktop\报告\周报告.docx", false, 1),
            entry(r"C:\Desktop\周报告.docx", false, 0),
            entry(r"C:\Desktop\b报告.docx", false, 0),
            entry(r"C:\Desktop\a报告.docx", false, 0),
        ];
        let hits = search(&entries, "报告", &no_history, 10);
        let paths: Vec<String> = hits
            .iter()
            .map(|h| entries[h.index].path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            paths,
            [
                r"C:\Desktop\a报告.docx",
                r"C:\Desktop\b报告.docx",
                r"C:\Desktop\周报告.docx",
                r"C:\Desktop\报告\周报告.docx",
            ]
        );
    }

    #[test]
    fn same_path_indexed_twice_is_one_hit() {
        let entries = vec![
            entry(r"C:\Users\Public\Desktop\微信.lnk", false, 0),
            entry(r"c:\users\public\desktop\微信.lnk", false, 0),
            entry(r"C:\Users\jk\Desktop\微信.lnk", false, 0),
        ];
        let hits = search(&entries, "wx", &no_history, 10);
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn limit_truncates_and_empty_query_finds_nothing() {
        let entries: Vec<IndexEntry> = (0..15)
            .map(|i| entry(&format!(r"C:\Desktop\文件{i:02}.txt"), false, 0))
            .collect();
        assert_eq!(search(&entries, "文件", &no_history, 10).len(), 10);
        assert_eq!(search(&entries, "文件", &no_history, 0).len(), 0);
        assert!(search(&entries, "", &no_history, 10).is_empty());
        assert!(search(&entries, "   ", &no_history, 10).is_empty());
        assert!(search(&[], "文件", &no_history, 10).is_empty());
    }

    #[test]
    fn default_position_is_top_centre() {
        assert_eq!(default_position(0.0, 0.0, 1920.0, 520.0), (700.0, 24.0));
        // A work area that does not start at the origin (second monitor, taskbar on top).
        assert_eq!(
            default_position(1920.0, 48.0, 1280.0, 520.0),
            (2300.0, 72.0)
        );
        // Wider than the work area: pinned to its left edge, never negative.
        assert_eq!(default_position(100.0, 0.0, 400.0, 520.0), (100.0, 24.0));
    }

    #[test]
    fn clamp_position_keeps_the_capsule_in_the_work_area() {
        // Already inside: unchanged.
        assert_eq!(
            clamp_position(700.0, 24.0, 520.0, 48.0, 0.0, 0.0, 1920.0, 1040.0),
            (700.0, 24.0)
        );
        // Dragged past every edge.
        assert_eq!(
            clamp_position(-50.0, -10.0, 520.0, 48.0, 0.0, 0.0, 1920.0, 1040.0),
            (0.0, 0.0)
        );
        assert_eq!(
            clamp_position(1900.0, 2000.0, 520.0, 48.0, 0.0, 0.0, 1920.0, 1040.0),
            (1400.0, 992.0)
        );
        // Offset work area.
        assert_eq!(
            clamp_position(0.0, 0.0, 520.0, 48.0, 1920.0, 48.0, 1280.0, 984.0),
            (1920.0, 48.0)
        );
        // Bigger than the work area, and non-finite remembered places.
        assert_eq!(
            clamp_position(300.0, 300.0, 800.0, 600.0, 0.0, 0.0, 640.0, 480.0),
            (0.0, 0.0)
        );
        assert_eq!(
            clamp_position(
                f32::NAN,
                f32::INFINITY,
                520.0,
                48.0,
                10.0,
                20.0,
                1920.0,
                1040.0
            ),
            (10.0, 20.0)
        );
    }
}
