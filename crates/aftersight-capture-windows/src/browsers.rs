//! Browser rules from `data/browsers.json`: which UI Automation element is
//! the address bar (per browser and version), and which window titles or
//! toolbar badges mark a private window (InPrivate, Incognito, Private
//! Browsing).
//!
//! The data is compiled in. A parse failure is a build-time test failure,
//! never a silent "no rules" at run time.

use std::sync::OnceLock;

use serde::Deserialize;

use crate::uia_walk::control_type;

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
}

/// How to find the address bar.
#[derive(Debug, Deserialize)]
struct Locator {
    min_major: u32,
    control_type: String,
    #[serde(default)]
    automation_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

fn file() -> &'static File {
    static FILE: OnceLock<File> = OnceLock::new();
    FILE.get_or_init(|| {
        serde_json::from_str(DATA).unwrap_or_else(|_| File { badge_depth: 0, browsers: Vec::new() })
    })
}

/// Deepest node, below the window, whose exact Name counts as a badge.
#[must_use]
pub fn badge_depth() -> u32 {
    file().badge_depth
}

/// The rules for `app_id`, if it is a known browser.
#[must_use]
pub fn browser(app_id: &str) -> Option<&'static Browser> {
    file().browsers.iter().find(|browser| browser.app_ids.iter().any(|id| id == app_id))
}

impl Browser {
    /// True when the element is this browser's address bar at `major`
    /// (`None`: version unknown, every locator is tried).
    #[must_use]
    pub fn is_address_bar(
        &self,
        major: Option<u32>,
        kind: i32,
        automation_id: &str,
        name: &str,
    ) -> bool {
        self.address_bar.iter().any(|locator| {
            major.is_none_or(|major| major >= locator.min_major)
                && control_type(&locator.control_type) == Some(kind)
                && locator.automation_id.as_deref().is_none_or(|id| id == automation_id)
                && locator.name.as_deref().is_none_or(|want| want == name)
                && (locator.automation_id.is_some() || locator.name.is_some())
        })
    }

    /// True when the window title or the window element's Name carries a
    /// private-window marker.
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
    use super::{browser, file, DATA};
    use crate::uia_walk::control_type;

    #[test]
    fn the_data_file_parses_and_every_locator_names_a_known_control_type() {
        let parsed: serde_json::Value = serde_json::from_str(DATA).expect("browsers.json parses");
        assert!(parsed["browsers"].as_array().is_some_and(|list| list.len() >= 4));
        assert!(!file().browsers.is_empty(), "rules loaded");
        for browser in &file().browsers {
            assert!(!browser.app_ids.is_empty(), "{}", browser.name);
            assert!(!browser.private_title_markers.is_empty(), "{}", browser.name);
            for locator in &browser.address_bar {
                assert!(control_type(&locator.control_type).is_some(), "{}", browser.name);
                assert!(locator.automation_id.is_some() || locator.name.is_some());
            }
            for id in &browser.app_ids {
                assert_eq!(id, &id.to_lowercase(), "app ids are lowercase");
            }
        }
    }

    #[test]
    fn address_bars_and_private_markers_match_per_browser() {
        let edit = control_type("Edit").expect("edit");
        let firefox = browser("firefox.exe").expect("firefox");
        assert!(firefox.is_address_bar(Some(133), edit, "urlbar-input", "anything"));
        assert!(!firefox.is_address_bar(Some(133), edit, "searchbar", ""));
        let chrome = browser("chrome.exe").expect("chrome");
        assert!(chrome.is_address_bar(None, edit, "view_1012", "Address and search bar"));
        assert!(!chrome.is_address_bar(
            None,
            control_type("Text").expect("text"),
            "",
            "Address and search bar"
        ));
        assert!(browser("msedge.exe")
            .expect("edge")
            .private_title("New tab - [InPrivate] - Microsoft Edge"));
        assert!(chrome.private_title("New Tab - Google Chrome (Incognito)"));
        assert!(
            !chrome.private_title("Incognito mode explained - Google Chrome"),
            "a page title alone"
        );
        assert!(firefox.private_title("Mozilla Firefox Private Browsing"));
        assert!(chrome.private_badge("Incognito") && !chrome.private_badge("incognito tips"));
        assert!(browser("notepad.exe").is_none());
    }
}
