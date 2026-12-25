//! Browser rules from `data/browsers.json`: which accessible is the address
//! bar, and which window titles or badges mark a private window.
//!
//! The data is compiled in. A parse failure is a test failure, never a
//! silent "no rules" at run time.

use std::sync::OnceLock;

use serde::Deserialize;

use crate::atspi_walk::role_by_name;
use crate::model::AppIdentity;

const DATA: &str = include_str!("../data/browsers.json");

#[derive(Debug, Deserialize)]
struct File {
    badge_depth: u32,
    browsers: Vec<Browser>,
}

/// One browser's rules.
#[derive(Debug, Deserialize)]
pub struct Browser {
    /// Product name, for logs and docs.
    pub name: String,
    app_ids: Vec<String>,
    address_bar: Vec<Locator>,
    private_title_markers: Vec<String>,
    private_badges: Vec<String>,
    #[allow(dead_code)]
    checked: String,
}

#[derive(Debug, Deserialize)]
struct Locator {
    role: String,
    #[serde(default)]
    accessible_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

fn file() -> &'static File {
    static FILE: OnceLock<File> = OnceLock::new();
    FILE.get_or_init(|| {
        serde_json::from_str(DATA).unwrap_or_else(|_| File { badge_depth: 0, browsers: Vec::new() })
    })
}

/// Deepest node, below the frame, whose exact name counts as a badge.
#[must_use]
pub fn badge_depth() -> u32 {
    file().badge_depth
}

/// The rules for `app`, if any of its ids is a known browser.
#[must_use]
pub fn browser(app: &AppIdentity) -> Option<&'static Browser> {
    file().browsers.iter().find(|browser| browser.app_ids.iter().any(|id| app.ids.contains(id)))
}

/// True when `title` carries a private marker of the browser `app` is.
#[must_use]
pub fn private_title(app: &AppIdentity, title: &str) -> bool {
    browser(app).is_some_and(|rules| rules.private_title(title))
}

impl Browser {
    /// True when the accessible is this browser's address bar.
    #[must_use]
    pub fn is_address_bar(&self, role: u32, accessible_id: &str, name: &str) -> bool {
        self.address_bar.iter().any(|locator| {
            role_by_name(&locator.role) == Some(role)
                && locator.accessible_id.as_deref().is_none_or(|id| id == accessible_id)
                && locator.name.as_deref().is_none_or(|want| want == name)
                && (locator.accessible_id.is_some() || locator.name.is_some())
        })
    }

    /// True when the title carries a private-window marker.
    #[must_use]
    pub fn private_title(&self, title: &str) -> bool {
        !title.is_empty() && self.private_title_markers.iter().any(|marker| title.contains(marker))
    }

    /// True when `name` is exactly one of this browser's private badges.
    #[must_use]
    pub fn private_badge(&self, name: &str) -> bool {
        self.private_badges.iter().any(|badge| badge == name)
    }
}

#[cfg(test)]
mod tests {
    use super::{browser, file, private_title, DATA};
    use crate::atspi_walk::{role_by_name, roles};
    use crate::model::AppIdentity;

    fn app(id: &str) -> AppIdentity {
        AppIdentity::new(1, [id.to_owned()], String::new())
    }

    #[test]
    fn the_data_file_parses_and_every_locator_names_a_known_role() {
        let parsed: serde_json::Value = serde_json::from_str(DATA).expect("browsers.json parses");
        assert!(parsed["browsers"].as_array().is_some_and(|list| list.len() >= 6));
        assert!(!file().browsers.is_empty());
        for browser in &file().browsers {
            assert!(
                !browser.app_ids.is_empty() && !browser.private_title_markers.is_empty(),
                "{}",
                browser.name
            );
            for locator in &browser.address_bar {
                assert!(role_by_name(&locator.role).is_some(), "{}", browser.name);
                assert!(locator.accessible_id.is_some() || locator.name.is_some());
            }
            for id in &browser.app_ids {
                assert_eq!(id, &id.to_lowercase(), "app ids are lowercase");
            }
        }
    }

    #[test]
    fn address_bars_and_private_markers_match_per_browser() {
        let firefox = browser(&app("org.mozilla.firefox")).expect("firefox");
        assert!(firefox.is_address_bar(roles::ENTRY, "urlbar-input", "anything"));
        assert!(!firefox.is_address_bar(roles::ENTRY, "searchbar", ""));
        assert!(!firefox.is_address_bar(roles::PASSWORD_TEXT, "urlbar-input", ""));
        // Firefox 162 on GNOME: a combo box named for the search engine, no id.
        assert!(firefox.is_address_bar(
            roles::COMBO_BOX,
            "",
            "Search with Google or enter address"
        ));
        assert!(!firefox.is_address_bar(roles::COMBO_BOX, "", "Font size"));
        let chrome = browser(&app("google-chrome")).expect("chrome");
        assert!(chrome.is_address_bar(roles::ENTRY, "", "Address and search bar"));
        assert!(private_title(&app("google-chrome"), "New Tab - Google Chrome (Incognito)"));
        assert!(!private_title(&app("google-chrome"), "Incognito mode explained - Google Chrome"));
        assert!(private_title(&app("firefox"), "Mozilla Firefox Private Browsing"));
        assert!(private_title(&app("firefox"), "Example — Mozilla Firefox Private Browsing"));
        assert!(chrome.private_badge("Incognito") && !chrome.private_badge("incognito tips"));
        assert!(browser(&app("org.gnome.texteditor")).is_none());
    }
}
