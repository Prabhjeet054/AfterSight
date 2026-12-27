//! In-app updates through `tauri-plugin-updater`, driven only by the user.
//!
//! The webview cannot reach the plugin: no `updater:*` permission is granted.
//! It calls `check_for_update` and `install_update` below, which add rules on
//! top of the plugin's own:
//!
//! - The manifest comes from [`ENDPOINT`] over HTTPS, and so does the package.
//!   Since P2-11 the app makes neither request itself: the daemon fetches both
//!   through its egress broker (`POST /v1/update/manifest` and
//!   `/v1/update/package`, purpose `update_check`), so they are ledgered, obey
//!   the kill switch, and are pinned to `github.com` and GitHub's release CDN.
//!   The app then parses the manifest with `Updater::restore_update` and
//!   checks the bytes with `Update::verify`: the same checks as before, on
//!   bytes that came through the broker. The test-only `updater-local-test`
//!   build keeps the plugin's own requests, because the broker refuses
//!   loopback hosts by design.
//! - The package URL must be HTTPS on `github.com`. The plugin only warns
//!   about a plain-HTTP package URL; this module refuses it.
//! - Only a strictly newer version is offered ([`is_upgrade`]), so a validly
//!   signed older release is refused.
//! - `requireSignedVersion` is on in `tauri.conf.json`: the minisign trusted
//!   comment, which the Ed25519 signature covers, must name the announced
//!   version. A tampered manifest cannot pair a new version number with an
//!   older signed package.
//! - The plugin verifies the signature against the embedded public key before
//!   install. This module then reads `CFBundleShortVersionString` from the
//!   package itself ([`bundle_version`]) and refuses the install unless it is
//!   the announced version and newer than the running one.
//!
//! Nothing checks for updates on its own: a check is a network request, and
//! Phase 0 makes none without the user asking.

use std::io::Read;
use std::time::Duration;

use semver::Version;
use serde::Serialize;
#[cfg(not(feature = "updater-local-test"))]
use tauri::Manager;
use tauri::{AppHandle, Runtime, State};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::Mutex;

use crate::error::CommandError;

/// The manifest the release workflow publishes with every release.
pub const ENDPOINT: &str =
    "https://github.com/Prabhjeet054/AfterSight/releases/latest/download/latest.json";

/// Hosts a package URL may name. GitHub then redirects to its download CDN.
#[cfg(not(feature = "updater-local-test"))]
const PACKAGE_HOSTS: &[&str] = &["github.com"];
/// The `updater-local-test` feature adds `https://localhost:<port>` for the
/// tamper and downgrade test in docs/RELEASING.md. It is off by default, and
/// `check-release.sh` fails any build that has it ([`LOCAL_TEST_MARKER`]).
#[cfg(feature = "updater-local-test")]
const PACKAGE_HOSTS: &[&str] = &["github.com", "localhost"];

/// Printed by a local-test build on every check, so the string is in the
/// binary for `check-release.sh` to find.
#[cfg(feature = "updater-local-test")]
const LOCAL_TEST_MARKER: &str =
    "AFTERSIGHT_UPDATER_LOCAL_TEST_BUILD: update packages from localhost are accepted";

/// The placeholder in `tauri.conf.json` until the release key is generated.
/// A build that still carries it cannot update, and `check-release.sh` fails.
pub const PUBKEY_PLACEHOLDER: &str = "UPDATER_PUBLIC_KEY_NOT_SET";

/// Longest release-notes text passed to the webview. The notes come from the
/// unsigned manifest, so the UI renders them as plain text.
const MAX_NOTES: usize = 4_000;

/// Largest `Info.plist` read out of a package.
const MAX_PLIST: u64 = 1024 * 1024;

const TIMEOUT: Duration = Duration::from_secs(60);

/// The update the user last saw, so `install_update` installs exactly that one.
#[derive(Default)]
pub struct PendingUpdate(Mutex<Option<Update>>);

/// What `check_for_update` tells the webview.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UpdateInfo {
    /// A newer, valid release is available.
    pub available: bool,
    /// The running version.
    pub current: String,
    /// The newer version, when there is one.
    pub version: Option<String>,
    /// Release date as RFC 3339, when the manifest gives one.
    pub date: Option<String>,
    /// Release notes, at most 4,000 characters. Untrusted text.
    pub notes: Option<String>,
}

/// True only when `remote` is newer than `current`. A pre-release is offered
/// only to a build that is itself a pre-release.
#[must_use]
pub fn is_upgrade(current: &Version, remote: &Version) -> bool {
    if !remote.pre.is_empty() && current.pre.is_empty() {
        return false;
    }
    remote > current
}

/// Refuses a package URL that is not HTTPS on an allowed host.
///
/// # Errors
///
/// `update` when the scheme is not `https`, the URL has userinfo or a port,
/// or the host is not in the allow list.
pub fn check_package_url(url: &tauri::Url) -> Result<(), CommandError> {
    let host_ok = url.host_str().is_some_and(|host| PACKAGE_HOSTS.contains(&host));
    if url.scheme() != "https"
        || !host_ok
        || !url.username().is_empty()
        || url.password().is_some()
        || (url.port().is_some() && !local_test_host(url))
    {
        return Err(refused("The update package is not on the release server."));
    }
    Ok(())
}

/// True only in an `updater-local-test` build, for `localhost`.
fn local_test_host(url: &tauri::Url) -> bool {
    cfg!(feature = "updater-local-test") && url.host_str() == Some("localhost")
}

/// `CFBundleShortVersionString` of the `.app` inside an updater package
/// (`Aftersight.app.tar.gz`), read without unpacking anything to disk.
///
/// # Errors
///
/// `update` when the archive cannot be read, has no `Contents/Info.plist` at
/// the top level of the app, or the version is missing or not semver.
pub fn bundle_version(package: &[u8]) -> Result<Version, CommandError> {
    let bad = || refused("The update package is not a valid app.");
    let gz = flate2::read::GzDecoder::new(package);
    let mut archive = tar::Archive::new(gz);
    for entry in archive.entries().map_err(|_| bad())? {
        let mut entry = entry.map_err(|_| bad())?;
        let path = entry.path().map_err(|_| bad())?.into_owned();
        let parts: Vec<_> = path.components().map(|part| part.as_os_str().to_owned()).collect();
        // `<Name>.app/Contents/Info.plist`, optionally after a leading `./`.
        let parts: Vec<_> = parts.iter().filter(|part| part.as_os_str() != ".").collect();
        let is_plist = parts.len() == 3
            && parts[0].to_string_lossy().ends_with(".app")
            && parts[1] == "Contents"
            && parts[2] == "Info.plist";
        if !is_plist {
            continue;
        }
        if entry.size() > MAX_PLIST {
            return Err(bad());
        }
        let mut bytes = Vec::new();
        entry.by_ref().take(MAX_PLIST).read_to_end(&mut bytes).map_err(|_| bad())?;
        let plist: plist::Dictionary = plist::from_bytes(&bytes).map_err(|_| bad())?;
        let version = plist
            .get("CFBundleShortVersionString")
            .and_then(plist::Value::as_string)
            .ok_or_else(bad)?;
        return Version::parse(version).map_err(|_| bad());
    }
    Err(bad())
}

/// The install rule on the package's own version: it is the announced one
/// and it is newer than the running one.
///
/// # Errors
///
/// `update` when either does not hold.
pub fn check_bundle(
    bundle: &Version,
    announced: &Version,
    current: &Version,
) -> Result<(), CommandError> {
    if bundle != announced {
        return Err(refused("The update package is not the version that was announced."));
    }
    if !is_upgrade(current, bundle) {
        return Err(refused("The update is not newer than this version."));
    }
    Ok(())
}

fn refused(message: &str) -> CommandError {
    CommandError { code: "update", message: message.to_owned() }
}

fn configured<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|updater| updater.get("pubkey"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|key| !key.is_empty() && key != PUBKEY_PLACEHOLDER)
}

fn running_version<R: Runtime>(app: &AppHandle<R>) -> Version {
    app.package_info().version.clone()
}

/// The release manifest, fetched by the daemon through the egress broker.
#[cfg(not(feature = "updater-local-test"))]
async fn daemon_manifest<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<serde_json::Value, CommandError> {
    let daemon = app
        .try_state::<std::sync::Arc<crate::daemon::Daemon>>()
        .ok_or_else(|| refused("The background service is not running."))?;
    let manifest = daemon
        .call(|client| async move { client.update_manifest().await })
        .await
        .map_err(|_| refused("The release server could not be reached or sent a bad answer."))?;
    Ok(manifest.manifest)
}

/// Package bytes from the release server, fetched by the daemon through the
/// egress broker. Not trusted until [`fetch_verified`] checks them.
#[cfg(not(feature = "updater-local-test"))]
async fn daemon_package<R: Runtime>(
    app: &AppHandle<R>,
    url: &tauri::Url,
) -> Result<Vec<u8>, CommandError> {
    let daemon = app
        .try_state::<std::sync::Arc<crate::daemon::Daemon>>()
        .ok_or_else(|| refused("The background service is not running."))?;
    let url = url.as_str().to_owned();
    daemon
        .call(|client| {
            let url = url.clone();
            async move { client.update_package(&url).await }
        })
        .await
        .map_err(|_| refused("The update could not be downloaded or its signature is not valid."))
}

/// Asks the release server, through the daemon's egress broker, whether a
/// newer version exists. Makes one HTTPS request; installs nothing.
#[tauri::command]
pub async fn check_for_update<R: Runtime>(
    app: AppHandle<R>,
    pending: State<'_, PendingUpdate>,
) -> Result<UpdateInfo, CommandError> {
    if !configured(&app) {
        return Err(refused("Updates are not set up in this build."));
    }
    #[cfg(feature = "updater-local-test")]
    eprintln!("{LOCAL_TEST_MARKER}");
    let current = running_version(&app);
    let updater = app
        .updater_builder()
        .version_comparator(|current, release| is_upgrade(&current, &release.version))
        .timeout(TIMEOUT)
        .build()
        .map_err(|_| refused("Updates are not set up in this build."))?;
    #[cfg(not(feature = "updater-local-test"))]
    let found = updater
        .restore_update(daemon_manifest(&app).await?)
        .map_err(|_| refused("The release server could not be reached or sent a bad answer."))?;
    #[cfg(feature = "updater-local-test")]
    let found = updater
        .check()
        .await
        .map_err(|_| refused("The release server could not be reached or sent a bad answer."))?;
    let mut slot = pending.0.lock().await;
    let Some(update) = found else {
        *slot = None;
        return Ok(UpdateInfo {
            available: false,
            current: current.to_string(),
            version: None,
            date: None,
            notes: None,
        });
    };
    check_package_url(&update.download_url)?;
    let info = UpdateInfo {
        available: true,
        current: current.to_string(),
        version: Some(update.version.clone()),
        date: update
            .date
            .and_then(|date| date.format(&time::format_description::well_known::Rfc3339).ok()),
        notes: update.body.as_ref().map(|notes| notes.chars().take(MAX_NOTES).collect()),
    };
    *slot = Some(update);
    Ok(info)
}

/// Downloads, verifies, and installs the update the last check found, then
/// restarts the background service and the app.
#[tauri::command]
pub async fn install_update<R: Runtime>(
    app: AppHandle<R>,
    pending: State<'_, PendingUpdate>,
    version: String,
) -> Result<(), CommandError> {
    let (update, package) = verify_pending(&app, &pending, &version).await?;
    // `install` verifies the signature again before it replaces the app.
    update.install(&package).map_err(|_| refused("The update could not be installed."))?;
    *pending.0.lock().await = None;
    // The daemon binary inside the app was replaced too. Restart it on the new
    // one; if that fails, it moves over at its next start.
    let _ = crate::service::restart();
    app.restart();
}

/// What `install_update` does before `install`: validate the version, match
/// it to the checked update, then [`fetch_verified`]. Public so
/// `examples/updater-https.rs` runs the real path without installing.
///
/// # Errors
///
/// Invalid input, no matching checked update, or any refusal.
pub async fn verify_pending<R: Runtime>(
    app: &AppHandle<R>,
    pending: &PendingUpdate,
    version: &str,
) -> Result<(Update, Vec<u8>), CommandError> {
    let announced = crate::validate::update_version(version)?;
    let update = {
        let slot = pending.0.lock().await;
        match slot.as_ref() {
            Some(update) if Version::parse(&update.version).ok() == Some(announced.clone()) => {
                update.clone()
            }
            _ => return Err(refused("Check for updates again before installing.")),
        }
    };
    let package = fetch_verified(app, &update, &announced).await?;
    Ok((update, package))
}

/// Every check before `install`: the package URL, the download with its
/// Ed25519 signature and signed version, and the version inside the package.
/// Public so `examples/updater-https.rs` can run the real path against a
/// local server without installing anything.
///
/// # Errors
///
/// Any refusal, as the `update` error code.
pub async fn fetch_verified<R: Runtime>(
    app: &AppHandle<R>,
    update: &Update,
    announced: &Version,
) -> Result<Vec<u8>, CommandError> {
    check_package_url(&update.download_url)?;
    #[cfg(not(feature = "updater-local-test"))]
    let package = {
        let package = daemon_package(app, &update.download_url).await?;
        // The Ed25519 signature and the signed version. `restore_update`
        // forces `requireSignedVersion` on.
        update.verify(&package).map_err(|_| {
            refused("The update could not be downloaded or its signature is not valid.")
        })?;
        package
    };
    // `download` verifies the Ed25519 signature and the signed version.
    #[cfg(feature = "updater-local-test")]
    let package = update.download(|_, _| {}, || {}).await.map_err(|_| {
        refused("The update could not be downloaded or its signature is not valid.")
    })?;
    check_bundle(&bundle_version(&package)?, announced, &running_version(app))?;
    Ok(package)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use semver::Version;

    use super::{bundle_version, check_bundle, check_package_url, is_upgrade};

    fn v(text: &str) -> Version {
        Version::parse(text).expect("version")
    }

    #[test]
    fn only_a_strictly_newer_release_is_an_upgrade() {
        assert!(is_upgrade(&v("0.1.0"), &v("0.1.1")));
        assert!(is_upgrade(&v("0.1.0"), &v("1.0.0")));
        assert!(!is_upgrade(&v("0.1.0"), &v("0.1.0")), "same version");
        assert!(!is_upgrade(&v("0.2.0"), &v("0.1.0")), "no downgrade from 0.2.0 to 0.1.0");
        assert!(!is_upgrade(&v("0.2.0"), &v("0.1.9")), "downgrade");
        assert!(!is_upgrade(&v("0.1.0"), &v("0.0.1")), "downgrade");
        assert!(!is_upgrade(&v("0.1.0"), &v("0.2.0-beta.1")), "pre-release to a stable build");
        assert!(is_upgrade(&v("0.2.0-beta.1"), &v("0.2.0-beta.2")));
        assert!(is_upgrade(&v("0.2.0-beta.1"), &v("0.2.0")));
    }

    #[test]
    fn localhost_packages_are_accepted_only_by_a_local_test_build() {
        let url = tauri::Url::parse("https://localhost:8443/Aftersight.app.tar.gz").expect("url");
        assert_eq!(super::check_package_url(&url).is_ok(), cfg!(feature = "updater-local-test"));
        // Even then: plain http, other loopback names, and userinfo stay refused.
        for bad in [
            "http://localhost:8443/a.tar.gz",
            "https://127.0.0.1:8443/a.tar.gz",
            "https://user@localhost:8443/a.tar.gz",
            "https://github.com:8443/a.tar.gz",
        ] {
            let url = tauri::Url::parse(bad).expect("url");
            assert!(super::check_package_url(&url).is_err(), "{bad}");
        }
    }

    #[test]
    fn package_urls_must_be_https_on_github() {
        let ok = "https://github.com/Prabhjeet054/AfterSight/releases/download/v0.1.1/Aftersight.app.tar.gz";
        assert!(check_package_url(&ok.parse().expect("url")).is_ok());
        for bad in [
            "http://github.com/Prabhjeet054/AfterSight/releases/download/v0.1.1/a.tar.gz",
            "https://evil.example/a.tar.gz",
            "https://github.com.evil.example/a.tar.gz",
            "https://user:pass@github.com/a.tar.gz",
            "https://github.com:8443/a.tar.gz",
            "file:///tmp/a.tar.gz",
        ] {
            let error = check_package_url(&bad.parse().expect("url")).expect_err(bad);
            assert_eq!(error.code, "update", "{bad}");
        }
    }

    fn package(version: Option<&str>, path: &str) -> Vec<u8> {
        let plist = match version {
            Some(version) => format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"#
            ),
            None => r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict></dict></plist>"#.to_owned(),
        };
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(plist.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, path, plist.as_bytes()).expect("append");
        let tar = tar.into_inner().expect("tar");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).expect("gz");
        gz.finish().expect("finish")
    }

    #[test]
    fn the_bundle_version_is_read_from_the_package() {
        let bytes = package(Some("0.1.1"), "Aftersight.app/Contents/Info.plist");
        assert_eq!(bundle_version(&bytes).expect("version"), v("0.1.1"));
        let dotted = package(Some("0.1.2"), "./Aftersight.app/Contents/Info.plist");
        assert_eq!(bundle_version(&dotted).expect("version"), v("0.1.2"));
    }

    #[test]
    fn packages_without_a_readable_version_are_refused() {
        for bytes in [
            package(None, "Aftersight.app/Contents/Info.plist"),
            package(Some("not a version"), "Aftersight.app/Contents/Info.plist"),
            // A nested Info.plist (a helper or framework) is not the app's.
            package(Some("9.9.9"), "Aftersight.app/Contents/Frameworks/X.framework/Info.plist"),
            package(Some("9.9.9"), "Other/Contents/Info.plist"),
            b"not a gzip stream".to_vec(),
            Vec::new(),
        ] {
            assert_eq!(bundle_version(&bytes).expect_err("refused").code, "update");
        }
    }

    #[test]
    fn the_package_must_be_the_announced_newer_version() {
        assert!(check_bundle(&v("0.1.1"), &v("0.1.1"), &v("0.1.0")).is_ok());
        // A manifest that announces 0.1.1 but points at the signed 0.1.0 package.
        assert!(check_bundle(&v("0.1.0"), &v("0.1.1"), &v("0.1.0")).is_err());
        // An older package announced as itself.
        assert!(check_bundle(&v("0.0.9"), &v("0.0.9"), &v("0.1.0")).is_err());
        // Reinstalling the running version.
        assert!(check_bundle(&v("0.1.0"), &v("0.1.0"), &v("0.1.0")).is_err());
    }
}
