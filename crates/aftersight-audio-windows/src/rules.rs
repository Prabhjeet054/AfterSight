//! The decisions of the Windows backend, as pure functions over
//! [`crate::model`] data, so they are tested on every platform.

// The process tables are built here with the default hasher.
#![allow(clippy::implicit_hasher)]

use std::collections::{HashMap, HashSet};

use aftersight_audio::engine::mic::MicPermission;
use aftersight_audio::engine::system::{
    bundle_matches, AudioProcess, SystemScope, SystemSnapshot, TapPlan, Unavailable, OWN_APP_IDS,
};
use aftersight_audio::{AudioDeviceId, AudioDeviceInfo, DeviceKind};

use crate::model::{
    Endpoint, Flow, LoopbackMode, LoopbackTarget, MicPrivacy, ProcessEntry, Session,
};

/// The first Windows build with process loopback
/// (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`): "Minimum supported
/// client: Windows 10 Build 20348" in the `AUDIOCLIENT_ACTIVATION_PARAMS` and
/// `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS` requirements, and the
/// ApplicationLoopback sample's "requires Windows 10 build 20348 or later".
/// Every Windows 11 build is newer (22000+). ADR 0044 (As built, P2-07).
pub const PROCESS_LOOPBACK_MIN_BUILD: u32 = 20_348;

/// The rate and channels the loopback stream asks for. The audio engine
/// converts to them (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`), since process
/// loopback has no endpoint mix format of its own. Mono, like the macOS tap:
/// system audio is one pipeline device, never mixed with the microphone.
pub const LOOPBACK_RATE: u32 = 48_000;
/// See [`LOOPBACK_RATE`].
pub const LOOPBACK_CHANNELS: u16 = 1;

/// The Settings page for microphone privacy.
pub const MIC_PRIVACY_URI: &str = "ms-settings:privacy-microphone";

/// What to tell the user when Windows denies the microphone.
pub const MIC_PERMISSION_GUIDANCE: &str = "Windows is blocking the microphone for Aftersight. \
Open Settings > Privacy & security > Microphone, turn on \"Microphone access\" and \"Let desktop \
apps access your microphone\", then resume audio.";

/// Longest parent chain a tree walk follows (process ids are reused, so a
/// chain can loop or wander into unrelated processes).
const MAX_DEPTH: usize = 64;

/// The pipeline id of a capture endpoint: the SHA-256 of its endpoint id string.
#[must_use]
pub fn endpoint_device_id(endpoint_id: &str) -> AudioDeviceId {
    AudioDeviceId::from_uid(endpoint_id)
}

/// The pipeline device for a capture endpoint.
#[must_use]
pub fn endpoint_info(endpoint: &Endpoint) -> AudioDeviceInfo {
    AudioDeviceInfo {
        uid_hash: endpoint_device_id(&endpoint.id),
        kind: DeviceKind::Mic,
        name: endpoint.name.clone(),
        sample_rate: endpoint.sample_rate,
        channels: endpoint.channels.max(1),
    }
}

/// Whether process loopback exists on `build`.
///
/// # Errors
///
/// [`Unavailable::WindowsBuildTooOld`]. There is no fallback: endpoint
/// loopback would record excluded apps.
pub fn loopback_availability(build: u32) -> Result<(), Unavailable> {
    if build < PROCESS_LOOPBACK_MIN_BUILD {
        return Err(Unavailable::WindowsBuildTooOld { build });
    }
    Ok(())
}

/// The supervisor's permission from the privacy store: Windows never prompts
/// a desktop app, so anything but an explicit "off" counts as authorized and
/// a refused activation ([`aftersight_audio::AudioError::PermissionDenied`])
/// catches the rest.
#[must_use]
pub const fn permission(privacy: MicPrivacy) -> MicPermission {
    match privacy {
        MicPrivacy::Allowed => MicPermission::Authorized,
        MicPrivacy::Denied => MicPermission::Denied,
    }
}

/// Microphone privacy from the consent store's `Value` strings: the
/// machine-wide key (`HKLM`), the user's key and the user's `NonPackaged`
/// key (desktop apps). Any `Deny` denies.
#[must_use]
pub fn privacy(values: &[Option<&str>]) -> MicPrivacy {
    if values.iter().flatten().any(|value| value.eq_ignore_ascii_case("deny")) {
        MicPrivacy::Denied
    } else {
        MicPrivacy::Allowed
    }
}

/// The image name of a `NonPackaged` consent-store subkey (a path with `#`
/// for `\`, such as `C:#Program Files#Zoom#bin#Zoom.exe`), lowercased.
#[must_use]
pub fn consent_exe(subkey: &str) -> Option<String> {
    let name = subkey.rsplit(['#', '\\', '/']).next()?.trim();
    (!name.is_empty()).then(|| name.to_lowercase())
}

/// Image names in use now from consent-store entries (subkey,
/// `LastUsedTimeStart`, `LastUsedTimeStop`): started and not stopped.
#[must_use]
pub fn consent_in_use(entries: &[(String, u64, u64)]) -> Vec<String> {
    let mut out: Vec<String> = entries
        .iter()
        .filter(|(_, start, stop)| *start > 0 && *stop == 0)
        .filter_map(|(subkey, _, _)| consent_exe(subkey))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Processes by id.
#[must_use]
pub fn by_pid(processes: &[ProcessEntry]) -> HashMap<u32, &ProcessEntry> {
    processes.iter().map(|entry| (entry.pid, entry)).collect()
}

/// `pid` and its ancestors, nearest first, stopping at a missing parent, a
/// cycle, or [`MAX_DEPTH`].
#[must_use]
pub fn ancestors(pid: u32, table: &HashMap<u32, &ProcessEntry>) -> Vec<u32> {
    let mut chain = vec![pid];
    let mut seen = HashSet::from([pid]);
    let mut current = pid;
    while chain.len() < MAX_DEPTH {
        let Some(parent) = table.get(&current).map(|entry| entry.parent) else {
            break;
        };
        if parent == 0 || !table.contains_key(&parent) || !seen.insert(parent) {
            break;
        }
        chain.push(parent);
        current = parent;
    }
    chain
}

/// Whether `pid` is `root` or below it.
#[must_use]
pub fn in_tree(pid: u32, root: u32, table: &HashMap<u32, &ProcessEntry>) -> bool {
    ancestors(pid, table).contains(&root)
}

/// The top of `pid`'s run of same-image ancestors: the app's root process
/// (Zoom's or Chrome's main process, not its parent shell).
#[must_use]
pub fn app_root(pid: u32, table: &HashMap<u32, &ProcessEntry>) -> u32 {
    let Some(exe) = table.get(&pid).map(|entry| entry.exe.as_str()) else {
        return pid;
    };
    let mut root = pid;
    for ancestor in ancestors(pid, table).into_iter().skip(1) {
        if table.get(&ancestor).is_some_and(|entry| entry.exe == exe) {
            root = ancestor;
        } else {
            break;
        }
    }
    root
}

fn matches_any(exe: &str, ids: &[String]) -> bool {
    ids.iter().any(|id| bundle_matches(exe, &id.to_lowercase()))
}

fn is_own(exe: &str, pid: u32, own_pid: u32) -> bool {
    pid == own_pid || OWN_APP_IDS.iter().any(|id| bundle_matches(exe, id))
}

/// The audio processes of one snapshot: one entry per process with a
/// session, its image name as the bundle id, and whether it plays or records
/// now. The process object is the pid (what loopback trees are rooted at).
#[must_use]
pub fn audio_processes(sessions: &[Session], processes: &[ProcessEntry]) -> Vec<AudioProcess> {
    let table = by_pid(processes);
    let mut out: Vec<AudioProcess> = Vec::new();
    for session in sessions {
        let index = if let Some(index) = out.iter().position(|p| p.object == session.pid) {
            index
        } else {
            out.push(AudioProcess {
                object: session.pid,
                pid: i32::try_from(session.pid).unwrap_or(i32::MAX),
                bundle_id: table.get(&session.pid).map(|entry| entry.exe.clone()),
                running_output: false,
                running_input: false,
            });
            out.len() - 1
        };
        if session.active {
            match session.flow {
                Flow::Render => out[index].running_output = true,
                Flow::Capture => out[index].running_input = true,
            }
        }
    }
    out.sort_by_key(|process| process.object);
    out
}

/// The loopback plan for `scope`. A loopback names one process tree, so:
///
/// - Global: everything except our own tree,
///   `GlobalExcluding([own_pid])`. Excluded apps cannot be left out as well;
///   [`excluded_playing`] pauses the capture while one plays.
/// - Apps (the detected meeting app): only that app's tree, `Only([root])`,
///   rooted at the app's top same-image process. When the app has several
///   roots, the one with a playing session wins, then the lowest pid.
///   `None` while no process of the app runs, or when the app is excluded.
#[must_use]
pub fn tree_plan(
    scope: &SystemScope,
    excluded: &[String],
    snapshot: &SystemSnapshot,
    processes: &[ProcessEntry],
) -> Option<TapPlan> {
    let own_pid = u32::try_from(snapshot.own_pid).unwrap_or(0);
    match scope {
        SystemScope::Global => Some(TapPlan::GlobalExcluding(vec![own_pid])),
        SystemScope::Apps(apps) => {
            let table = by_pid(processes);
            let playing: HashSet<u32> = snapshot
                .processes
                .iter()
                .filter(|process| process.running_output)
                .map(|process| process.object)
                .collect();
            let mut roots: Vec<(bool, u32)> = processes
                .iter()
                .filter(|entry| {
                    matches_any(&entry.exe, apps)
                        && !matches_any(&entry.exe, excluded)
                        && !is_own(&entry.exe, entry.pid, own_pid)
                })
                .map(|entry| {
                    let root = app_root(entry.pid, &table);
                    let plays = playing.iter().any(|pid| in_tree(*pid, root, &table));
                    (!plays, root)
                })
                .collect();
            roots.sort_unstable();
            roots.first().map(|(_, root)| TapPlan::Only(vec![*root]))
        }
    }
}

/// The loopback for a plan.
#[must_use]
pub fn loopback_target(plan: &TapPlan) -> Option<LoopbackTarget> {
    match plan {
        TapPlan::GlobalExcluding(pids) => {
            pids.first().map(|pid| LoopbackTarget { mode: LoopbackMode::Exclude, pid: *pid })
        }
        TapPlan::Only(pids) => {
            pids.first().map(|pid| LoopbackTarget { mode: LoopbackMode::Include, pid: *pid })
        }
    }
}

/// An excluded app is playing (an active render session) in a tree the plan
/// captures. Its own image or any ancestor's counts as the app (a browser's
/// audio comes from a child process).
#[must_use]
pub fn excluded_playing(
    plan: &TapPlan,
    excluded: &[String],
    snapshot: &SystemSnapshot,
    processes: &[ProcessEntry],
) -> bool {
    if excluded.is_empty() {
        return false;
    }
    let table = by_pid(processes);
    let Some(target) = loopback_target(plan) else {
        return false;
    };
    snapshot.processes.iter().filter(|process| process.running_output).any(|process| {
        let chain = ancestors(process.object, &table);
        let excluded_app =
            process.bundle_id.as_deref().is_some_and(|exe| matches_any(exe, excluded))
                || chain.iter().any(|pid| {
                    table.get(pid).is_some_and(|entry| matches_any(&entry.exe, excluded))
                });
        let captured = match target.mode {
            LoopbackMode::Exclude => !chain.contains(&target.pid),
            LoopbackMode::Include => chain.contains(&target.pid),
        };
        excluded_app && captured
    })
}

/// Consent-store users merged into the session view, as processes that
/// record now. Only names no session already shows are added, under a pid
/// that matches no process, so they count as "another app records" without
/// pointing at a real process. Our own image names never count.
#[must_use]
pub fn with_consent_users(
    mut processes: Vec<AudioProcess>,
    in_use: &[String],
    own_pid: u32,
) -> Vec<AudioProcess> {
    for exe in in_use {
        if is_own(exe, u32::MAX, own_pid) {
            continue;
        }
        let shown = processes
            .iter()
            .any(|p| p.running_input && p.bundle_id.as_deref() == Some(exe.as_str()));
        if !shown {
            processes.push(AudioProcess {
                object: 0,
                pid: -1,
                bundle_id: Some(exe.clone()),
                running_output: false,
                running_input: true,
            });
        }
    }
    processes
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: u32 = 4_000;

    fn entry(pid: u32, parent: u32, exe: &str) -> ProcessEntry {
        ProcessEntry { pid, parent, exe: exe.to_owned() }
    }

    /// explorer > zoom (main) > zoom (child); explorer > chrome > chrome
    /// (audio utility); explorer > spotify; services > aftersightd.
    fn desktop() -> Vec<ProcessEntry> {
        vec![
            entry(4, 0, "system"),
            entry(100, 4, "services.exe"),
            entry(OWN, 100, "aftersightd.exe"),
            entry(200, 4, "explorer.exe"),
            entry(300, 200, "zoom.exe"),
            entry(301, 300, "zoom.exe"),
            entry(400, 200, "chrome.exe"),
            entry(401, 400, "chrome.exe"),
            entry(500, 200, "spotify.exe"),
            entry(600, 200, "aftersight-desktop.exe"),
        ]
    }

    fn session(pid: u32, flow: Flow, active: bool) -> Session {
        Session { pid, flow, active }
    }

    fn snapshot(sessions: &[Session]) -> SystemSnapshot {
        SystemSnapshot {
            output: None,
            processes: audio_processes(sessions, &desktop()),
            own_pid: i32::try_from(OWN).unwrap(),
            tap_rate: Some(LOOPBACK_RATE),
        }
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn the_device_id_is_the_sha256_of_the_endpoint_id() {
        let id = "{0.0.1.00000000}.{8c5b1f9e-0000-4000-8000-000000000001}";
        assert_eq!(endpoint_device_id(id), AudioDeviceId::from_uid(id));
        assert_ne!(endpoint_device_id(id), endpoint_device_id("{0.0.1.00000000}.{other}"));
        let info = endpoint_info(&Endpoint {
            id: id.to_owned(),
            name: "Microphone (USB)".to_owned(),
            sample_rate: 48_000,
            channels: 0,
        });
        assert_eq!(info.channels, 1, "a zero channel count is never passed on");
        assert_eq!(info.kind, DeviceKind::Mic);
    }

    #[test]
    fn process_loopback_needs_build_20348() {
        assert_eq!(
            loopback_availability(19_045),
            Err(Unavailable::WindowsBuildTooOld { build: 19_045 })
        );
        assert_eq!(
            loopback_availability(20_347),
            Err(Unavailable::WindowsBuildTooOld { build: 20_347 })
        );
        assert_eq!(loopback_availability(20_348), Ok(()));
        assert_eq!(loopback_availability(22_631), Ok(()));
        assert_eq!(loopback_availability(26_100), Ok(()));
    }

    #[test]
    fn any_deny_in_the_privacy_store_denies_and_absence_allows() {
        assert_eq!(privacy(&[None, None, None]), MicPrivacy::Allowed);
        assert_eq!(privacy(&[Some("Allow"), Some("Allow"), Some("Allow")]), MicPrivacy::Allowed);
        assert_eq!(privacy(&[Some("Allow"), None, Some("Deny")]), MicPrivacy::Denied);
        assert_eq!(privacy(&[Some("Deny"), Some("Allow"), None]), MicPrivacy::Denied);
        assert_eq!(permission(MicPrivacy::Denied), MicPermission::Denied);
        assert_eq!(permission(MicPrivacy::Allowed), MicPermission::Authorized);
        assert!(MIC_PERMISSION_GUIDANCE.contains("Let desktop apps access your microphone"));
        assert_eq!(MIC_PRIVACY_URI, "ms-settings:privacy-microphone");
    }

    #[test]
    fn consent_entries_in_use_are_started_and_not_stopped() {
        let entries = vec![
            ("C:#Program Files#Zoom#bin#Zoom.exe".to_owned(), 133_000, 0),
            ("C:#Windows#System32#SoundRecorder.exe".to_owned(), 133_000, 133_100),
            ("C:#Tools#never.exe".to_owned(), 0, 0),
            ("C:#Users#x#AppData#Local#Discord#app-1#Discord.exe".to_owned(), 133_000, 0),
        ];
        assert_eq!(consent_in_use(&entries), ids(&["discord.exe", "zoom.exe"]));
        assert_eq!(consent_exe("#"), None);
    }

    #[test]
    fn trees_follow_parents_and_stop_at_cycles() {
        let mut processes = desktop();
        let table = by_pid(&processes);
        assert_eq!(ancestors(301, &table), vec![301, 300, 200, 4]);
        assert!(in_tree(301, 300, &table));
        assert!(!in_tree(401, 300, &table));
        assert_eq!(app_root(301, &table), 300);
        assert_eq!(app_root(401, &table), 400);
        assert_eq!(app_root(999, &table), 999);
        // A reused pid makes a loop: the walk ends.
        processes.push(entry(700, 701, "a.exe"));
        processes.push(entry(701, 700, "a.exe"));
        let table = by_pid(&processes);
        assert_eq!(ancestors(700, &table), vec![700, 701]);
        assert_eq!(app_root(700, &table), 701);
    }

    #[test]
    fn sessions_become_audio_processes_by_pid() {
        let processes = audio_processes(
            &[
                session(401, Flow::Render, true),
                session(301, Flow::Capture, true),
                session(301, Flow::Render, false),
                session(500, Flow::Render, false),
            ],
            &desktop(),
        );
        assert_eq!(processes.len(), 3);
        let zoom = processes.iter().find(|p| p.object == 301).unwrap();
        assert!(zoom.running_input && !zoom.running_output);
        assert_eq!(zoom.bundle_id.as_deref(), Some("zoom.exe"));
        let chrome = processes.iter().find(|p| p.object == 401).unwrap();
        assert!(chrome.running_output);
        assert!(!processes.iter().find(|p| p.object == 500).unwrap().running_output);
    }

    #[test]
    fn always_mode_excludes_our_own_tree() {
        let plan =
            tree_plan(&SystemScope::Global, &ids(&["spotify.exe"]), &snapshot(&[]), &desktop());
        assert_eq!(plan, Some(TapPlan::GlobalExcluding(vec![OWN])));
        assert_eq!(
            loopback_target(plan.as_ref().unwrap()),
            Some(LoopbackTarget { mode: LoopbackMode::Exclude, pid: OWN })
        );
    }

    #[test]
    fn meetings_only_includes_the_meeting_apps_root_tree() {
        let scope = SystemScope::Apps(ids(&["zoom.exe"]));
        let plan = tree_plan(&scope, &[], &snapshot(&[]), &desktop());
        assert_eq!(plan, Some(TapPlan::Only(vec![300])), "the main process, not the helper");
        assert_eq!(
            loopback_target(plan.as_ref().unwrap()),
            Some(LoopbackTarget { mode: LoopbackMode::Include, pid: 300 })
        );
        // Not running: nothing to capture yet.
        let teams = SystemScope::Apps(ids(&["ms-teams.exe"]));
        assert_eq!(tree_plan(&teams, &[], &snapshot(&[]), &desktop()), None);
        // An excluded meeting app is never included.
        assert_eq!(tree_plan(&scope, &ids(&["zoom.exe"]), &snapshot(&[]), &desktop()), None);
        // Our own processes never are.
        let own = SystemScope::Apps(ids(&["aftersight-desktop.exe"]));
        assert_eq!(tree_plan(&own, &[], &snapshot(&[]), &desktop()), None);
    }

    #[test]
    fn of_two_app_roots_the_playing_one_is_included() {
        let mut processes = desktop();
        processes.push(entry(800, 200, "chrome.exe"));
        processes.push(entry(801, 800, "chrome.exe"));
        let scope = SystemScope::Apps(ids(&["chrome.exe"]));
        let quiet = SystemSnapshot { processes: Vec::new(), ..snapshot(&[]) };
        assert_eq!(tree_plan(&scope, &[], &quiet, &processes), Some(TapPlan::Only(vec![400])));
        let playing = SystemSnapshot {
            processes: audio_processes(&[session(801, Flow::Render, true)], &processes),
            ..snapshot(&[])
        };
        assert_eq!(tree_plan(&scope, &[], &playing, &processes), Some(TapPlan::Only(vec![800])));
    }

    #[test]
    fn an_excluded_app_playing_outside_our_tree_pauses_always_mode() {
        let excluded = ids(&["spotify.exe"]);
        let plan = TapPlan::GlobalExcluding(vec![OWN]);
        let quiet = snapshot(&[session(500, Flow::Render, false)]);
        assert!(!excluded_playing(&plan, &excluded, &quiet, &desktop()));
        let playing = snapshot(&[session(500, Flow::Render, true)]);
        assert!(excluded_playing(&plan, &excluded, &playing, &desktop()));
        // Case does not matter in settings.
        assert!(excluded_playing(&plan, &ids(&["Spotify.EXE"]), &playing, &desktop()));
        // Another app playing is captured normally.
        let chrome = snapshot(&[session(401, Flow::Render, true)]);
        assert!(!excluded_playing(&plan, &excluded, &chrome, &desktop()));
        // Recording is not playing.
        let recording = snapshot(&[session(500, Flow::Capture, true)]);
        assert!(!excluded_playing(&plan, &excluded, &recording, &desktop()));
        assert!(!excluded_playing(&plan, &[], &playing, &desktop()));
    }

    #[test]
    fn a_browser_excluded_by_its_image_pauses_when_a_child_plays() {
        let plan = TapPlan::GlobalExcluding(vec![OWN]);
        let playing = snapshot(&[session(401, Flow::Render, true)]);
        assert!(excluded_playing(&plan, &ids(&["chrome.exe"]), &playing, &desktop()));
    }

    #[test]
    fn an_included_meeting_tree_pauses_only_for_an_excluded_app_inside_it() {
        let plan = TapPlan::Only(vec![300]);
        // Spotify plays outside the Zoom tree: the loopback cannot hear it.
        let outside = snapshot(&[session(500, Flow::Render, true)]);
        assert!(!excluded_playing(&plan, &ids(&["spotify.exe"]), &outside, &desktop()));
        // An excluded helper inside the included tree is heard: pause.
        let mut processes = desktop();
        processes.push(entry(302, 300, "recorder-plugin.exe"));
        let inside = SystemSnapshot {
            processes: audio_processes(&[session(302, Flow::Render, true)], &processes),
            ..snapshot(&[])
        };
        assert!(excluded_playing(&plan, &ids(&["recorder-plugin.exe"]), &inside, &processes));
    }

    #[test]
    fn consent_users_are_added_once_and_never_our_own() {
        let processes = audio_processes(&[session(301, Flow::Capture, true)], &desktop());
        let merged = with_consent_users(
            processes,
            &ids(&["zoom.exe", "discord.exe", "aftersightd.exe"]),
            OWN,
        );
        let names: Vec<&str> = merged.iter().filter_map(|p| p.bundle_id.as_deref()).collect();
        assert_eq!(names, ["zoom.exe", "discord.exe"], "zoom is already shown by its session");
        let discord =
            merged.iter().find(|p| p.bundle_id.as_deref() == Some("discord.exe")).unwrap();
        assert!(discord.running_input && discord.pid == -1);
    }
}
