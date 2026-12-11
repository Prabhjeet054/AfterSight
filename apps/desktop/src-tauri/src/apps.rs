//! Apps the user can exclude: the ones running now and the ones installed.
//!
//! Running apps come from `NSWorkspace` (regular apps only, not background
//! agents). Installed apps come from the `Info.plist` of each `.app` bundle in
//! `/Applications`, `/System/Applications`, and `~/Applications`, one folder
//! deep (for `Utilities`). Only the bundle id and the display name are read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

/// Most apps returned.
pub const MAX_APPS: usize = 2_000;
/// Longest name kept.
const MAX_NAME: usize = 128;

/// One app the picker can show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CatalogApp {
    /// Bundle id, the value the exclusion list holds.
    pub bundle_id: String,
    /// Name to show.
    pub name: String,
    /// Running now.
    pub running: bool,
    /// Found in an applications folder.
    pub installed: bool,
}

/// Running and installed apps, merged by bundle id, sorted by name.
#[must_use]
pub fn catalog() -> Vec<CatalogApp> {
    let mut apps = BTreeMap::new();
    for (bundle_id, name) in installed(&roots()) {
        apps.insert(
            bundle_id.clone(),
            CatalogApp { bundle_id, name, running: false, installed: true },
        );
    }
    for (bundle_id, name) in running() {
        apps.entry(bundle_id.clone())
            .and_modify(|app: &mut CatalogApp| app.running = true)
            .or_insert(CatalogApp { bundle_id, name, running: true, installed: false });
    }
    let mut list: Vec<CatalogApp> = apps.into_values().collect();
    list.sort_by(|a, b| {
        a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.bundle_id.cmp(&b.bundle_id))
    });
    list.truncate(MAX_APPS);
    list
}

fn roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/Applications"), PathBuf::from("/System/Applications")];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join("Applications"));
    }
    roots
}

/// `(bundle_id, name)` for each `.app` directly in a root or one folder down.
#[must_use]
pub fn installed(roots: &[PathBuf]) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for root in roots {
        for entry in read_dir(root) {
            if is_bundle(&entry) {
                found.extend(bundle_info(&entry));
            } else if entry.is_dir() && !is_symlink(&entry) {
                found.extend(
                    read_dir(&entry)
                        .into_iter()
                        .filter(|p| is_bundle(p))
                        .filter_map(|p| bundle_info(&p)),
                );
            }
            if found.len() >= MAX_APPS {
                return found;
            }
        }
    }
    found
}

fn read_dir(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map_or_else(|_| Vec::new(), |entries| entries.flatten().map(|e| e.path()).collect())
}

fn is_symlink(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.file_type().is_symlink())
}

fn is_bundle(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "app") && path.is_dir()
}

/// Reads `CFBundleIdentifier` and a display name from `Contents/Info.plist`.
#[must_use]
pub fn bundle_info(bundle: &Path) -> Option<(String, String)> {
    let plist = plist::Value::from_file(bundle.join("Contents/Info.plist")).ok()?;
    let dict = plist.as_dictionary()?;
    let id = dict.get("CFBundleIdentifier")?.as_string()?;
    if !valid_bundle_id(id) {
        return None;
    }
    let fallback = bundle.file_stem().and_then(|s| s.to_str()).unwrap_or(id);
    let name = ["CFBundleDisplayName", "CFBundleName"]
        .iter()
        .find_map(|key| dict.get(key).and_then(plist::Value::as_string))
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(fallback);
    Some((id.to_owned(), clean_name(name)))
}

fn valid_bundle_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= crate::validate::MAX_BUNDLE_ID
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn clean_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(MAX_NAME).collect()
}

#[cfg(target_os = "macos")]
fn running() -> Vec<(String, String)> {
    use objc2_app_kit::{NSApplicationActivationPolicy, NSWorkspace};

    let workspace = NSWorkspace::sharedWorkspace();
    workspace
        .runningApplications()
        .iter()
        .filter(|app| app.activationPolicy() == NSApplicationActivationPolicy::Regular)
        .filter_map(|app| {
            let id = app.bundleIdentifier()?.to_string();
            if !valid_bundle_id(&id) {
                return None;
            }
            let name = app.localizedName().map_or_else(|| id.clone(), |name| name.to_string());
            Some((id, clean_name(&name)))
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn running() -> Vec<(String, String)> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::{bundle_info, catalog, installed};

    fn bundle(root: &std::path::Path, name: &str, plist: &str) {
        let contents = root.join(format!("{name}.app/Contents"));
        std::fs::create_dir_all(&contents).expect("dirs");
        std::fs::write(contents.join("Info.plist"), plist).expect("plist");
    }

    fn info(id: &str, name: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>
            <key>CFBundleIdentifier</key><string>{id}</string>
            <key>CFBundleName</key><string>{name}</string></dict></plist>"#
        )
    }

    #[test]
    fn installed_apps_are_read_from_bundles_one_level_deep() {
        let temp = tempfile::tempdir().expect("temp");
        bundle(temp.path(), "Notes", &info("com.apple.Notes", "Notes"));
        bundle(&temp.path().join("Utilities"), "Terminal", &info("com.apple.Terminal", "Terminal"));
        bundle(&temp.path().join("a/b"), "Deep", &info("com.example.Deep", "Deep"));
        bundle(temp.path(), "Bad", &info("com.bad; rm -rf", "Bad"));
        bundle(temp.path(), "Ctl", &info("com.example.Ctl", "Evil\u{1b}[31mName"));
        let mut apps = installed(&[temp.path().to_path_buf()]);
        apps.sort();
        assert_eq!(
            apps,
            vec![
                ("com.apple.Notes".into(), "Notes".into()),
                ("com.apple.Terminal".into(), "Terminal".into()),
                ("com.example.Ctl".into(), "Evil[31mName".into()),
            ]
        );
        assert_eq!(bundle_info(&temp.path().join("Missing.app")), None);
    }

    #[test]
    fn the_catalog_lists_this_mac_s_apps() {
        let apps = catalog();
        assert!(apps.iter().any(|app| app.installed), "/System/Applications has apps");
        assert!(apps.windows(2).all(|w| w[0].name.to_lowercase() <= w[1].name.to_lowercase()));
    }
}
