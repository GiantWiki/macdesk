use macdesk_core::config::LaunchpadConfig;
use macdesk_core::state::AppCatalogItem;
use std::ops::Range;
use std::path::Path;

pub(super) const COLS: usize = 6;
pub(super) const ROWS: usize = 4;
const PAGE_SIZE: usize = COLS * ROWS;

/// Use one absolute index for keyboard activation, page controls and the focus ring.
#[derive(Default)]
pub(super) struct Selection(usize);

impl Selection {
    pub(super) fn reset(&mut self) {
        self.0 = 0;
    }

    pub(super) fn page(&self) -> usize {
        self.0 / PAGE_SIZE
    }

    pub(super) fn cell(&self) -> usize {
        self.0 % PAGE_SIZE
    }

    pub(super) fn visible(&mut self, len: usize) -> Range<usize> {
        self.0 = self.0.min(len.saturating_sub(1));
        let start = self.page() * PAGE_SIZE;
        start..(start + PAGE_SIZE).min(len)
    }

    pub(super) fn selected<'a>(&self, items: &[&'a AppCatalogItem]) -> Option<&'a AppCatalogItem> {
        items.get(self.0).copied()
    }

    pub(super) fn select_page(&mut self, page: usize, len: usize) {
        if page < page_count(len) && page != self.page() {
            self.0 = page * PAGE_SIZE;
        }
    }

    pub(super) fn navigate(&mut self, vk: u16, len: usize) {
        let last = len.saturating_sub(1);
        self.0 = self.0.min(last);
        match vk {
            0x21 => self.select_page(self.page().saturating_sub(1), len), // Page Up
            0x22 => self.select_page(self.page() + 1, len),               // Page Down
            0x23 => self.0 = last,                                        // End
            0x24 => self.reset(),                                         // Home
            0x25 => self.0 = self.0.saturating_sub(1),
            0x26 if self.0 >= COLS => self.0 -= COLS,
            0x27 => self.0 = (self.0 + 1).min(last),
            0x28 if self.0 / COLS < last / COLS => self.0 = (self.0 + COLS).min(last),
            _ => {}
        }
    }
}

pub(super) fn page_count(len: usize) -> usize {
    len.div_ceil(PAGE_SIZE).max(1)
}

pub(super) fn page_dots(page: usize, pages: usize) -> Range<usize> {
    let count = pages.min(10);
    let start = page.saturating_sub(count / 2).min(pages - count);
    start..start + count
}

pub(super) fn search<'a>(
    catalog: &'a [AppCatalogItem],
    config: &LaunchpadConfig,
    category_id: Option<&str>,
    query: &str,
) -> Vec<&'a AppCatalogItem> {
    let category = category_id.and_then(|id| config.categories.iter().find(|c| c.id == id));
    let visible = catalog.iter().filter(|app| {
        let includes = |paths: &[String]| paths.iter().any(|p| p.eq_ignore_ascii_case(&app.path));
        if includes(&config.hidden_apps) {
            return false;
        }
        match category {
            Some(category) => includes(&category.app_paths),
            // "全部" is the uncategorized inbox. Once an app is filed under a category, it
            // lives in that category's tab (or any other category it was also added to).
            None => !config
                .categories
                .iter()
                .any(|category| includes(&category.app_paths)),
        }
    });
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return visible.collect();
    }

    let terms: Vec<_> = query.split_whitespace().collect();
    let mut ranked = Vec::new();
    for app in visible {
        let name = app.name.to_lowercase();
        let stem = Path::new(&app.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_lowercase();
        let rank = if name == query {
            0
        } else if stem == query {
            1
        } else if name.starts_with(&query) || stem.starts_with(&query) {
            2
        } else if name.contains(&query) || stem.contains(&query) {
            3
        } else if terms.len() > 1 && terms.iter().all(|t| name.contains(t) || stem.contains(t)) {
            4
        } else {
            continue;
        };
        ranked.push((rank, app));
    }
    // Preserve the catalog's order within a rank, including duplicate display names.
    ranked.sort_by_key(|&(rank, _)| rank);
    ranked.into_iter().map(|(_, app)| app).collect()
}

/// Use the same filtering and order as the default grid, without truncating search results.
pub(crate) fn warm_catalog_keys(catalog: &[AppCatalogItem], config: &LaunchpadConfig) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    search(catalog, config, None, "")
        .into_iter()
        .take(PAGE_SIZE * 2)
        .map(|app| app.icon_key.as_str())
        .filter(|key| !key.is_empty() && seen.insert(*key))
        .map(str::to_owned)
        .collect()
}

/// Every non-hidden catalog icon across all pages and category tabs, for boot-time prewarm.
pub(crate) fn all_catalog_keys(catalog: &[AppCatalogItem], config: &LaunchpadConfig) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    catalog
        .iter()
        .filter(|app| {
            !config
                .hidden_apps
                .iter()
                .any(|hidden| hidden.eq_ignore_ascii_case(&app.path))
        })
        .map(|app| app.icon_key.as_str())
        .filter(|key| !key.is_empty() && seen.insert(*key))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use macdesk_core::config::LaunchpadCategory;

    fn app(name: &str, path: &str) -> AppCatalogItem {
        AppCatalogItem {
            name: name.to_owned(),
            path: path.to_owned(),
            icon_key: String::new(),
        }
    }

    #[test]
    fn warmup_matches_visible_pages_and_keeps_later_apps_searchable() {
        let mut apps: Vec<_> = (0..80).map(|n| {
            let path = format!("app{n}.exe");
            let mut item = app(&path, &path);
            item.icon_key = path;
            item
        }).collect();
        let mut config = LaunchpadConfig::default();
        config.hidden_apps.push("APP0.exe".into());
        apps[3].icon_key = "app2.exe".into();
        apps[4].icon_key.clear();
        let keys = warm_catalog_keys(&apps, &config);
        assert_eq!(keys.len(), 2 * PAGE_SIZE - 2);
        assert_eq!(keys[0], "app1.exe");
        assert_eq!(keys.last().unwrap(), "app48.exe");
        assert_eq!(search(&apps, &config, None, "app79")[0].path, "app79.exe");
    }

    #[test]
    fn full_catalog_warmup_covers_later_pages_categories_and_skips_hidden_apps() {
        let mut apps: Vec<_> = (0..80).map(|n| {
            let path = format!("app{n}.exe");
            let mut item = app(&path, &path);
            item.icon_key = path;
            item
        }).collect();
        let mut config = LaunchpadConfig::default();
        config.hidden_apps.push("APP0.exe".into());
        config.categories.push(macdesk_core::config::LaunchpadCategory {
            id: "dev".into(),
            name: "Dev".into(),
            app_paths: vec!["app79.exe".into()],
        });
        apps[4].icon_key.clear();
        let keys = all_catalog_keys(&apps, &config);
        assert_eq!(keys.len(), 78);
        assert!(!keys.iter().any(|key| key.eq_ignore_ascii_case("app0.exe")));
        assert!(!keys.iter().any(|key| key.eq_ignore_ascii_case("app4.exe")));
        assert!(keys.iter().any(|key| key == "app79.exe"));
        // Prewarm is no longer truncated at the two-page warmup window.
        assert!(warm_catalog_keys(&apps, &config).len() < keys.len());
    }

    #[test]
    fn search_ranks_exact_then_prefix_then_substring_stably() {
        let catalog = [
            app("VS Code", "a.exe"),
            app("Code Editor", "b.exe"),
            app("代码", "Code.exe"),
            app("code", "c.exe"),
            app("CODE Studio", "d.exe"),
            app("工具", "mycode.exe"),
        ];
        let config = LaunchpadConfig::default();
        let paths = |q| {
            search(&catalog, &config, None, q)
                .iter()
                .map(|a| a.path.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            paths("  CoDe "),
            ["c.exe", "Code.exe", "b.exe", "d.exe", "a.exe", "mycode.exe"]
        );
        assert_eq!(
            paths("   "),
            ["a.exe", "b.exe", "Code.exe", "c.exe", "d.exe", "mycode.exe"]
        );
        assert_eq!(paths("代  CODE"), ["Code.exe"]);
        assert_eq!(paths("editor code"), ["b.exe"]);
        assert!(paths("editor missing").is_empty());
    }

    #[test]
    fn search_respects_categories_hidden_apps_and_unicode() {
        let catalog = [
            app("Éditeur", "A.exe"),
            app("Éditeur 2", "B.exe"),
            app("Éditeur 3", "C.exe"),
        ];
        let config = LaunchpadConfig {
            categories: vec![LaunchpadCategory {
                id: "work".into(),
                name: "工作".into(),
                app_paths: vec!["a.EXE".into(), "b.exe".into()],
            }],
            hidden_apps: vec!["A.EXE".into()],
            ..Default::default()
        };
        for query in ["", "édit"] {
            let hits = search(&catalog, &config, Some("work"), query);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].path, "B.exe");
            // Filed apps leave "全部"; only the uncategorized C remains there.
            let all = search(&catalog, &config, None, query);
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].path, "C.exe");
        }
    }

    #[test]
    fn categorized_apps_disappear_from_all_but_stay_in_each_assigned_category() {
        let catalog = [
            app("Steam", "steam.lnk"),
            app("Browser", "chrome.exe"),
            app("Inbox", "notes.exe"),
        ];
        let config = LaunchpadConfig {
            categories: vec![
                LaunchpadCategory {
                    id: "games".into(),
                    name: "游戏".into(),
                    app_paths: vec!["STEAM.LNK".into()],
                },
                LaunchpadCategory {
                    id: "daily".into(),
                    name: "常用".into(),
                    app_paths: vec!["steam.lnk".into(), "chrome.exe".into()],
                },
            ],
            ..Default::default()
        };
        let paths = |category, query| {
            search(&catalog, &config, category, query)
                .iter()
                .map(|app| app.path.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(None, ""), ["notes.exe"]);
        assert_eq!(paths(None, "steam"), Vec::<&str>::new());
        assert_eq!(paths(Some("games"), ""), ["steam.lnk"]);
        assert_eq!(paths(Some("daily"), ""), ["steam.lnk", "chrome.exe"]);
    }

    #[test]
    fn enter_and_focus_ring_agree_after_page_changes_and_short_last_row() {
        let catalog: Vec<_> = (0..51).map(|i| app("app", &i.to_string())).collect();
        let items: Vec<_> = catalog.iter().collect();
        let mut selection = Selection::default();
        for (key, expected) in [
            (0x21, 0),
            (0x25, 0),
            (0x26, 0),
            (0x22, 24),
            (0x25, 23),
            (0x27, 24),
            (0x28, 30),
            (0x26, 24),
            (0x22, 48),
            (0x23, 50),
            (0x28, 50),
            (0x27, 50),
            (0x22, 50),
            (0x21, 24),
            (0x24, 0),
        ] {
            selection.navigate(key, items.len());
            let visible = selection.visible(items.len());
            assert_eq!(visible.start + selection.cell(), expected);
            assert_eq!(
                selection.selected(&items).unwrap().path,
                expected.to_string()
            );
        }
        selection.select_page(1, items.len());
        selection.0 += 23;
        selection.navigate(0x28, items.len());
        assert_eq!(selection.selected(&items).unwrap().path, "50");
        selection.select_page(0, items.len());
        assert_eq!(selection.selected(&items).unwrap().path, "0");
    }

    #[test]
    fn empty_and_shrinking_catalog_never_activate_a_stale_index() {
        let mut selection = Selection(100);
        assert_eq!(selection.visible(28), 24..28);
        assert_eq!(selection.cell(), 3);
        assert!(selection.selected(&[]).is_none());
        for key in 0x21..=0x28 {
            selection.navigate(key, 0);
            assert_eq!(selection.visible(0), 0..0);
            assert_eq!(selection.page(), 0);
        }
        assert_eq!(page_count(0), 1);
        assert_eq!(page_count(PAGE_SIZE), 1);
        assert_eq!(page_count(PAGE_SIZE + 1), 2);
    }

    #[test]
    fn page_dots_follow_the_selection_past_page_ten() {
        for pages in 1..=40 {
            for page in 0..pages {
                let dots = page_dots(page, pages);
                assert!(dots.contains(&page));
                assert_eq!(dots.len(), pages.min(10));
                assert!(dots.end <= pages);
            }
        }
    }
}
