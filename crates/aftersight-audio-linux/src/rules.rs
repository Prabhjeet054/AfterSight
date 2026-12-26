//! Every decision of the Linux backend, as pure functions over the model:
//! which nodes are microphones and app streams, what an app is called, which
//! app streams system audio links, who else records, and what to tell the
//! user when there is no PipeWire.

use aftersight_audio::engine::mic::{MicPermission, MicSnapshot};
use aftersight_audio::engine::system::{
    bundle_matches, AudioProcess, OutputDevice, SystemScope, TapPlan, Unavailable,
    NO_AUDIO_SERVER_GUIDANCE, NO_PIPEWIRE_GUIDANCE, OWN_APP_IDS,
};
use aftersight_audio::{AudioDeviceId, AudioDeviceInfo, DeviceKind};

use crate::model::{ClientProps, Graph, LinkPolicy, MediaClass, Node, ProcessEntry, Server};

/// The microphone stream's rate: PipeWire converts the source to it.
pub const MIC_RATE: u32 = 48_000;
/// The microphone stream's channels (PipeWire downmixes).
pub const MIC_CHANNELS: u16 = 1;
/// The graph rate when the `settings` metadata does not say
/// (PipeWire's default `default.clock.rate`).
pub const DEFAULT_GRAPH_RATE: u32 = 48_000;
/// The system-audio capture's channels after the in-process downmix.
pub const SYSTEM_CHANNELS: u16 = 1;
/// `node.name` prefix of our own nodes (`aftersight-mic`,
/// `aftersight-system-audio`): never linked, never a meeting signal.
pub const OWN_NODE_PREFIX: &str = "aftersight";

/// What to tell the user when this process runs in a Flatpak sandbox that
/// cannot reach the PipeWire socket.
pub const FLATPAK_GUIDANCE: &str = "Audio recording needs access to PipeWire, which this sandbox \
does not allow. Grant it with: flatpak override --user --filesystem=xdg-run/pipewire-0 \
com.aftersight.app (or install Aftersight from your distribution's package).";

/// The model's class for a `media.class` value. Only the exact audio
/// classes count: `Audio/Source/Virtual`, `Audio/Duplex` and the like are
/// [`MediaClass::Other`].
#[must_use]
pub fn media_class(value: &str) -> MediaClass {
    match value {
        "Audio/Source" => MediaClass::Source,
        "Audio/Sink" => MediaClass::Sink,
        "Stream/Output/Audio" => MediaClass::StreamOutput,
        "Stream/Input/Audio" => MediaClass::StreamInput,
        _ => MediaClass::Other,
    }
}

/// The node name in a `default.audio.source` / `default.audio.sink` value
/// (`{ "name": "alsa_input.pci-0000_00_1b.0.analog-stereo" }`). Tolerates
/// whitespace and escaped quotes; anything else is `None`.
#[must_use]
pub fn default_name(value: &str) -> Option<String> {
    let key = value.find("\"name\"")?;
    let rest = value[key + "\"name\"".len()..].trim_start().strip_prefix(':')?.trim_start();
    let body = rest.strip_prefix('"')?;
    let mut name = String::new();
    let mut chars = body.chars();
    loop {
        match chars.next()? {
            '"' => break,
            '\\' => name.push(chars.next()?),
            c => name.push(c),
        }
    }
    (!name.is_empty()).then_some(name)
}

/// The graph rate in a `clock.rate` / `clock.force-rate` value. A forced
/// rate (non-zero) wins over the default.
#[must_use]
pub fn clock_rate(rate: Option<&str>, forced: Option<&str>) -> Option<u32> {
    let parse = |value: Option<&str>| {
        value.and_then(|v| v.trim().parse::<u32>().ok()).filter(|r| (8_000..=768_000).contains(r))
    };
    parse(forced).or_else(|| parse(rate))
}

/// A source's device id: SHA-256 of `node.name`, plus `device.serial` when
/// the device has one (two identical USB microphones get different ids; the
/// same one keeps its id across ports when the name changes with it).
#[must_use]
pub fn source_device_id(name: &str, device_serial: Option<&str>) -> AudioDeviceId {
    match device_serial.filter(|serial| !serial.is_empty()) {
        Some(serial) => AudioDeviceId::from_uid(&format!("{name}\u{1f}{serial}")),
        None => AudioDeviceId::from_uid(name),
    }
}

/// A source node as the engine lists it: at the stream's rate, mono (what
/// PipeWire delivers to us, whatever the hardware runs at).
#[must_use]
pub fn source_info(node: &Node) -> AudioDeviceInfo {
    AudioDeviceInfo {
        uid_hash: source_device_id(&node.name, node.device_serial.as_deref()),
        kind: DeviceKind::Mic,
        name: if node.description.is_empty() {
            node.name.clone()
        } else {
            node.description.clone()
        },
        sample_rate: MIC_RATE,
        channels: MIC_CHANNELS,
    }
}

/// The default source: the node the `default` metadata names, else the
/// only source when there is just one. `None` with several and no metadata
/// (the session manager decides; we do not guess).
#[must_use]
pub fn default_source(graph: &Graph) -> Option<&Node> {
    let sources = || graph.nodes.iter().filter(|node| node.class == MediaClass::Source);
    if let Some(name) = &graph.default_source {
        return sources().find(|node| node.name == *name);
    }
    let mut all = sources();
    let first = all.next();
    if all.next().is_some() {
        None
    } else {
        first
    }
}

/// The default sink, the same way.
#[must_use]
pub fn default_sink(graph: &Graph) -> Option<&Node> {
    let sinks = || graph.nodes.iter().filter(|node| node.class == MediaClass::Sink);
    match &graph.default_sink {
        Some(name) => sinks().find(|node| node.name == *name).or_else(|| sinks().next()),
        None => sinks().next(),
    }
}

/// Input streams linked to `source`, ours excluded or not.
fn recording_from<'g>(graph: &'g Graph, source: &'g Node) -> impl Iterator<Item = &'g Node> + 'g {
    graph.nodes.iter().filter(move |node| {
        node.class == MediaClass::StreamInput
            && graph
                .links
                .iter()
                .any(|link| link.output_node == source.id && link.input_node == node.id)
    })
}

/// The microphone supervisor's view of the graph. Permission is always
/// granted: the desktop has no microphone permission for host apps (a
/// refused stream is reported when it opens).
#[must_use]
pub fn mic_snapshot(graph: &Graph) -> MicSnapshot {
    let devices = graph
        .nodes
        .iter()
        .filter(|node| node.class == MediaClass::Source)
        .map(source_info)
        .collect();
    let default = default_source(graph);
    MicSnapshot {
        permission: MicPermission::Authorized,
        devices,
        default_input: default
            .map(|node| source_device_id(&node.name, node.device_serial.as_deref())),
        default_input_running: default
            .map(|source| recording_from(graph, source).any(|stream| stream.running)),
    }
}

/// Lowercase, trimmed, a path's file name only, at most 255 bytes of the
/// id alphabet; `None` when nothing is left.
fn clean_id(raw: &str) -> Option<String> {
    let base = raw.trim().rsplit('/').next().unwrap_or("");
    let id: String = base
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric() || ".-_".contains(*c))
        .take(255)
        .collect();
    (!id.is_empty()).then_some(id)
}

/// A stream node's app ids, lowercase, best first, without duplicates: the
/// desktop id of the client's systemd scope (set by the launcher, not by
/// the app), the portal's app id (set by the session manager for sandboxed
/// apps), `application.id`, the executable name, `application.name`. The
/// meeting list matches any of them; excluded apps match any of them.
#[must_use]
pub fn app_ids(props: &ClientProps, scope_desktop_id: Option<&str>) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for raw in [
        scope_desktop_id,
        props.portal_app_id.as_deref(),
        props.app_id.as_deref(),
        props.binary.as_deref(),
        props.name.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(id) = clean_id(raw) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

/// The desktop id in a cgroup v2 path
/// (`0::/user.slice/.../app-gnome-org.gnome.TextEditor-1234.scope`).
///
/// Keep in step with `aftersight_capture_linux::sys::procs::desktop_id_from_cgroup`
/// (same cases in the tests); the audio side lowercases it later.
#[must_use]
pub fn desktop_id_from_cgroup(cgroup: &str) -> Option<String> {
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let unit = path.rsplit('/').next()?;
    let stem = unit.strip_suffix(".scope").or_else(|| unit.strip_suffix(".service"))?;
    let rest = stem.strip_prefix("app-")?;
    let rest = ["gnome-", "flatpak-", "dbus\\x2d:1.2-"]
        .iter()
        .find_map(|prefix| rest.strip_prefix(prefix))
        .unwrap_or(rest);
    let rest = rest.split('@').next().unwrap_or(rest);
    let id = match rest.rsplit_once('-') {
        Some((head, tail))
            if !head.is_empty()
                && tail.chars().all(|c| c.is_ascii_alphanumeric())
                && tail.chars().any(|c| c.is_ascii_digit()) =>
        {
            head
        }
        _ => rest,
    };
    let id = id.replace("\\x2d", "-");
    (!id.is_empty() && id.contains('.')).then_some(id)
}

/// Whether `node` is one of ours: our process, our app ids, or our node
/// names.
#[must_use]
pub fn is_own(node: &Node, own_pid: u32) -> bool {
    node.pid == Some(own_pid)
        || node.name.starts_with(OWN_NODE_PREFIX)
        || node.app_ids.iter().any(|id| OWN_APP_IDS.iter().any(|own| bundle_matches(id, own)))
}

fn matches_any(app_ids: &[String], wanted: &[String]) -> bool {
    app_ids.iter().any(|id| wanted.iter().any(|want| bundle_matches(id, want)))
}

/// Whether the system-audio capture links `node`. Only app playback
/// streams; never ours; never an excluded app's; in `meetings_only` only the
/// meeting app's. A stream with no app id at all is linked only in `always`.
#[must_use]
pub fn should_link(node: &Node, policy: &LinkPolicy) -> bool {
    if node.class != MediaClass::StreamOutput || is_own(node, policy.own_pid) {
        return false;
    }
    if matches_any(&node.app_ids, &policy.excluded) {
        return false;
    }
    match &policy.only {
        None => true,
        Some(apps) => matches_any(&node.app_ids, apps),
    }
}

/// The link policy for a supervisor scope.
///
/// Ids are lowercased like node ids: settings keep them as the desktop
/// names them (`com.spotify.Client`).
#[must_use]
pub fn policy(scope: &SystemScope, excluded: &[String], own_pid: u32) -> LinkPolicy {
    let lower = |ids: &[String]| ids.iter().map(|id| id.to_lowercase()).collect::<Vec<_>>();
    LinkPolicy {
        only: match scope {
            SystemScope::Global => None,
            SystemScope::Apps(apps) => Some(lower(apps)),
        },
        excluded: lower(excluded),
        own_pid,
    }
}

/// The supervisor's plan for a scope. Links follow registry events in the
/// OS layer, so the plan does not name streams: it is stable while the
/// scope is (`GlobalExcluding([])` for `always`, `Only([])` for
/// `meetings_only`), and a new or ended app stream never restarts the
/// capture. `None` when `meetings_only` has no meeting app running or
/// playing (nothing to link yet).
#[must_use]
pub fn plan(policy: &LinkPolicy, graph: &Graph, processes: &[ProcessEntry]) -> Option<TapPlan> {
    let Some(apps) = &policy.only else {
        return Some(TapPlan::GlobalExcluding(Vec::new()));
    };
    let streams = graph.nodes.iter().any(|node| should_link(node, policy));
    let running = processes.iter().any(|process| {
        process.pid != policy.own_pid
            && matches_any(&process.ids, apps)
            && !matches_any(&process.ids, &policy.excluded)
    });
    (streams || running).then(|| TapPlan::Only(Vec::new()))
}

/// The app streams `policy` links now (node ids, sorted).
#[must_use]
pub fn linked_nodes(graph: &Graph, policy: &LinkPolicy) -> Vec<u32> {
    let mut ids: Vec<u32> =
        graph.nodes.iter().filter(|node| should_link(node, policy)).map(|node| node.id).collect();
    ids.sort_unstable();
    ids
}

/// The system-audio capture's input channels, in port order.
pub const CAPTURE_CHANNELS: [&str; 2] = ["FL", "FR"];

/// Which of the capture's input channels an app's output port feeds, by
/// its `audio.channel`. Mono and centre go to both sides; rear and side to
/// their side; LFE and unknown positions are not linked (an unmapped `AUX`
/// port goes left so a multichannel app is still heard).
#[must_use]
pub fn channel_targets(channel: &str) -> &'static [&'static str] {
    match channel {
        "MONO" | "FC" | "RC" | "TC" | "TFC" => &["FL", "FR"],
        "FL" | "RL" | "SL" | "FLC" | "TFL" | "TRL" | "AUX0" => &["FL"],
        "FR" | "RR" | "SR" | "FRC" | "TFR" | "TRR" | "AUX1" => &["FR"],
        _ => &[],
    }
}

/// The output the supervisor watches: the default sink (identity only; app
/// streams are captured wherever they play).
#[must_use]
pub fn output(graph: &Graph) -> Option<OutputDevice> {
    default_sink(graph).map(|sink| OutputDevice {
        uid_hash: source_device_id(&sink.name, sink.device_serial.as_deref()),
        sample_rate: graph_rate(graph),
    })
}

/// The graph rate (what the capture runs at).
#[must_use]
pub fn graph_rate(graph: &Graph) -> u32 {
    graph.clock_rate.unwrap_or(DEFAULT_GRAPH_RATE)
}

/// App streams as audio processes, one entry per app id (the meeting list
/// matches any of a stream's ids; consumers dedup). Playback streams are
/// `running_output` while running; recording streams are `running_input`
/// while running and linked to the default source. Ours are listed (with
/// our pid) so consumers can skip them the usual way.
#[must_use]
pub fn audio_processes(graph: &Graph) -> Vec<AudioProcess> {
    let source = default_source(graph);
    let on_default = |node: &Node| {
        source.is_some_and(|source| {
            graph
                .links
                .iter()
                .any(|link| link.output_node == source.id && link.input_node == node.id)
        })
    };
    let mut out = Vec::new();
    for node in &graph.nodes {
        let (running_output, running_input) = match node.class {
            MediaClass::StreamOutput => (node.running, false),
            MediaClass::StreamInput => (false, node.running && on_default(node)),
            _ => continue,
        };
        let pid = node.pid.and_then(|pid| i32::try_from(pid).ok()).unwrap_or(0);
        let ids: Vec<Option<String>> = if node.app_ids.is_empty() {
            vec![None]
        } else {
            node.app_ids.iter().cloned().map(Some).collect()
        };
        for bundle_id in ids {
            out.push(AudioProcess {
                object: node.id,
                pid,
                bundle_id,
                running_output,
                running_input,
            });
        }
    }
    out
}

/// Whether someone records from the default source now (any input stream
/// linked to it is running), for the meeting signals. Our own streams are
/// filtered later by pid.
#[must_use]
pub fn default_input_running(graph: &Graph) -> Option<bool> {
    default_source(graph).map(|source| recording_from(graph, source).any(|stream| stream.running))
}

/// System audio's availability.
///
/// # Errors
///
/// No `PipeWire` server ([`Unavailable::NoPipeWire`]), or links to other
/// apps refused by the session manager ([`Unavailable::AppAudioRefused`]).
pub fn availability(server: Server, links_refused: bool) -> Result<(), Unavailable> {
    match server {
        Server::PipeWire if links_refused => Err(Unavailable::AppAudioRefused),
        Server::PipeWire => Ok(()),
        Server::PulseAudioOnly => Err(Unavailable::NoPipeWire { pulseaudio: true }),
        Server::None => Err(Unavailable::NoPipeWire { pulseaudio: false }),
    }
}

/// What to tell the user when audio cannot start for lack of a server.
/// `None` with a `PipeWire` server.
#[must_use]
pub const fn server_guidance(server: Server, sandboxed: bool) -> Option<&'static str> {
    match server {
        Server::PipeWire => None,
        _ if sandboxed => Some(FLATPAK_GUIDANCE),
        Server::PulseAudioOnly => Some(NO_PIPEWIRE_GUIDANCE),
        Server::None => Some(NO_AUDIO_SERVER_GUIDANCE),
    }
}

/// The ids of running processes for the meeting signals, sorted and
/// deduplicated.
#[must_use]
pub fn running_ids(processes: &[ProcessEntry]) -> Vec<String> {
    let mut ids: Vec<String> = processes.iter().flat_map(|p| p.ids.iter().cloned()).collect();
    ids.sort();
    ids.dedup();
    ids
}

/// A process's ids from its cgroup and executable: the scope's desktop id
/// (lowercase), then the executable name.
#[must_use]
pub fn process_ids(cgroup: Option<&str>, exe: Option<&str>) -> Vec<String> {
    let desktop = cgroup.and_then(desktop_id_from_cgroup);
    app_ids(
        &ClientProps { binary: exe.map(str::to_owned), ..ClientProps::default() },
        desktop.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Link;

    fn node(id: u32, class: MediaClass, name: &str) -> Node {
        Node { id, class, name: name.to_owned(), ..Node::default() }
    }

    fn app(id: u32, class: MediaClass, pid: u32, ids: &[&str], running: bool) -> Node {
        Node {
            id,
            class,
            name: format!("app-{id}"),
            pid: Some(pid),
            app_ids: ids.iter().map(|s| (*s).to_owned()).collect(),
            running,
            ..Node::default()
        }
    }

    fn strings(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| (*s).to_owned()).collect()
    }

    fn desktop() -> Graph {
        Graph {
            nodes: vec![
                Node {
                    description: "Built-in Mic".to_owned(),
                    ..node(40, MediaClass::Source, "alsa_input.mic")
                },
                Node {
                    device_serial: Some("ABC123".to_owned()),
                    ..node(41, MediaClass::Source, "alsa_input.usb")
                },
                node(50, MediaClass::Sink, "alsa_output.speakers"),
                app(60, MediaClass::StreamOutput, 600, &["us.zoom.zoom", "zoom"], true),
                app(61, MediaClass::StreamOutput, 610, &["org.mozilla.firefox", "firefox"], true),
                app(62, MediaClass::StreamOutput, 620, &["com.spotify.client", "spotify"], false),
                app(63, MediaClass::StreamInput, 600, &["us.zoom.zoom", "zoom"], true),
                app(64, MediaClass::StreamOutput, 999, &["aftersightd"], true),
                Node {
                    name: "aftersight-mic".to_owned(),
                    ..app(65, MediaClass::StreamInput, 999, &[], true)
                },
                app(66, MediaClass::StreamOutput, 660, &[], true),
            ],
            links: vec![
                Link { output_node: 40, input_node: 63 },
                Link { output_node: 40, input_node: 65 },
                Link { output_node: 60, input_node: 50 },
            ],
            default_source: Some("alsa_input.mic".to_owned()),
            default_sink: Some("alsa_output.speakers".to_owned()),
            clock_rate: Some(48_000),
        }
    }

    #[test]
    fn only_the_exact_audio_classes_count() {
        assert_eq!(media_class("Audio/Source"), MediaClass::Source);
        assert_eq!(media_class("Audio/Sink"), MediaClass::Sink);
        assert_eq!(media_class("Stream/Output/Audio"), MediaClass::StreamOutput);
        assert_eq!(media_class("Stream/Input/Audio"), MediaClass::StreamInput);
        for other in
            ["Audio/Source/Virtual", "Audio/Duplex", "Video/Source", "Stream/Output/Video", ""]
        {
            assert_eq!(media_class(other), MediaClass::Other, "{other}");
        }
    }

    #[test]
    fn default_metadata_values_give_the_node_name() {
        assert_eq!(default_name(r#"{"name":"alsa_input.mic"}"#).as_deref(), Some("alsa_input.mic"));
        assert_eq!(default_name(r#"{ "name" : "a\"b" }"#).as_deref(), Some("a\"b"));
        for bad in ["", "{}", r#"{"name":""}"#, r#"{"name":"unterminated"#, r#"{"name":5}"#] {
            assert_eq!(default_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_forced_clock_rate_wins_and_nonsense_is_ignored() {
        assert_eq!(clock_rate(Some("48000"), None), Some(48_000));
        assert_eq!(clock_rate(Some("48000"), Some("44100")), Some(44_100));
        assert_eq!(clock_rate(Some("48000"), Some("0")), Some(48_000));
        assert_eq!(clock_rate(Some("1"), None), None);
        assert_eq!(clock_rate(None, Some("x")), None);
    }

    #[test]
    fn device_ids_hash_the_name_and_the_serial() {
        let plain = source_device_id("alsa_input.usb", None);
        assert_eq!(plain, AudioDeviceId::from_uid("alsa_input.usb"));
        assert_eq!(source_device_id("alsa_input.usb", Some("")), plain);
        let a = source_device_id("alsa_input.usb", Some("A"));
        let b = source_device_id("alsa_input.usb", Some("B"));
        assert_ne!(a, b);
        assert_ne!(a, plain);
        assert_eq!(a, AudioDeviceId::from_uid("alsa_input.usb\u{1f}A"));
    }

    #[test]
    fn the_mic_snapshot_lists_sources_and_reads_the_default() {
        let graph = desktop();
        let snapshot = mic_snapshot(&graph);
        assert_eq!(snapshot.permission, MicPermission::Authorized);
        assert_eq!(snapshot.devices.len(), 2);
        assert_eq!(snapshot.devices[0].name, "Built-in Mic");
        assert_eq!(snapshot.devices[1].name, "alsa_input.usb");
        assert!(snapshot.devices.iter().all(|d| d.sample_rate == MIC_RATE && d.channels == 1));
        assert_eq!(snapshot.default_input, Some(source_device_id("alsa_input.mic", None)));
        assert_eq!(snapshot.default_input_running, Some(true));

        // The default moves to the USB microphone: its id includes the serial.
        let moved = Graph { default_source: Some("alsa_input.usb".to_owned()), ..graph.clone() };
        let snapshot = mic_snapshot(&moved);
        assert_eq!(
            snapshot.default_input,
            Some(source_device_id("alsa_input.usb", Some("ABC123")))
        );
        assert_eq!(snapshot.default_input_running, Some(false));

        // Several sources and no metadata: no default (no guess).
        let unknown = Graph { default_source: None, ..graph.clone() };
        assert_eq!(mic_snapshot(&unknown).default_input, None);
        // A default naming a source that is gone: none either.
        let gone = Graph { default_source: Some("unplugged".to_owned()), ..graph };
        assert_eq!(mic_snapshot(&gone).default_input, None);
    }

    #[test]
    fn app_ids_are_lowercase_best_first_and_unique() {
        let props = ClientProps {
            binary: Some("/usr/lib/firefox/firefox".to_owned()),
            name: Some("Firefox".to_owned()),
            portal_app_id: Some("org.mozilla.firefox".to_owned()),
            app_id: Some("org.mozilla.firefox".to_owned()),
        };
        assert_eq!(
            app_ids(&props, Some("org.mozilla.firefox")),
            strings(&["org.mozilla.firefox", "firefox"])
        );
        let zoom = ClientProps {
            binary: Some("zoom".to_owned()),
            name: Some("ZOOM VoiceEngine".to_owned()),
            ..ClientProps::default()
        };
        assert_eq!(app_ids(&zoom, None), strings(&["zoom", "zoomvoiceengine"]));
        assert_eq!(app_ids(&ClientProps::default(), None), Vec::<String>::new());
        let blank = ClientProps { name: Some("  ".to_owned()), ..ClientProps::default() };
        assert_eq!(app_ids(&blank, None), Vec::<String>::new());
    }

    #[test]
    fn scope_names_give_the_desktop_id() {
        // The capture-linux cases, kept in step.
        let cases = [
            ("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-org.gnome.TextEditor-4211.scope", Some("org.gnome.TextEditor")),
            ("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.keepassxc.KeePassXC-91.scope", Some("org.keepassxc.KeePassXC")),
            ("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole@a1b2c3.service", Some("org.kde.konsole")),
            ("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-firefox-3301.scope", None),
            ("0::/user.slice/user-1000.slice/session-2.scope", None),
            ("garbage", None),
        ];
        for (cgroup, want) in cases {
            assert_eq!(desktop_id_from_cgroup(cgroup).as_deref(), want, "{cgroup}");
        }
        assert_eq!(
            process_ids(Some(cases[1].0), Some("/app/bin/keepassxc")),
            strings(&["org.keepassxc.keepassxc", "keepassxc"])
        );
    }

    #[test]
    fn always_links_every_app_stream_but_ours_and_excluded_ones() {
        let graph = desktop();
        let policy = policy(&SystemScope::Global, &strings(&["com.spotify.client"]), 999);
        // Zoom, Firefox and the anonymous stream; not Spotify (excluded), not
        // our streams, not recording streams or devices.
        assert_eq!(linked_nodes(&graph, &policy), vec![60, 61, 66]);
        assert_eq!(plan(&policy, &graph, &[]), Some(TapPlan::GlobalExcluding(Vec::new())));
        // Excluding by any of a stream's ids (the executable name here).
        let by_exe = LinkPolicy { excluded: strings(&["firefox"]), ..policy };
        assert_eq!(linked_nodes(&graph, &by_exe), vec![60, 62, 66]);
        // Settings may hold mixed case: matched like the lowercase node ids.
        let mixed = super::policy(&SystemScope::Global, &strings(&["Com.Spotify.Client"]), 999);
        assert_eq!(mixed.excluded, strings(&["com.spotify.client"]));
        assert_eq!(linked_nodes(&graph, &mixed), vec![60, 61, 66]);
    }

    #[test]
    fn meetings_only_links_only_the_meeting_apps_streams() {
        let graph = desktop();
        let zoom = policy(&SystemScope::Apps(strings(&["us.zoom"])), &[], 999);
        assert_eq!(linked_nodes(&graph, &zoom), vec![60]);
        assert_eq!(plan(&zoom, &graph, &[]), Some(TapPlan::Only(Vec::new())));
        // Excluded wins over the meeting scope.
        let excluded = LinkPolicy { excluded: strings(&["zoom"]), ..zoom.clone() };
        assert_eq!(linked_nodes(&graph, &excluded), Vec::<u32>::new());
        assert_eq!(plan(&excluded, &graph, &[]), None);
        // A meeting app that runs but does not play yet keeps the capture
        // open, so its stream is linked when it appears.
        let teams = policy(&SystemScope::Apps(strings(&["teams-for-linux"])), &[], 999);
        assert_eq!(plan(&teams, &graph, &[]), None);
        let running = [ProcessEntry { pid: 700, ids: strings(&["teams-for-linux"]) }];
        assert_eq!(plan(&teams, &graph, &running), Some(TapPlan::Only(Vec::new())));
        // Our own process never counts.
        let own = [ProcessEntry { pid: 999, ids: strings(&["teams-for-linux"]) }];
        assert_eq!(plan(&teams, &graph, &own), None);
    }

    #[test]
    fn plans_do_not_change_when_streams_come_and_go() {
        let mut graph = desktop();
        let policy = policy(&SystemScope::Global, &[], 999);
        let before = plan(&policy, &graph, &[]);
        graph.nodes.push(app(70, MediaClass::StreamOutput, 700, &["vlc"], true));
        assert_eq!(plan(&policy, &graph, &[]), before);
        assert!(linked_nodes(&graph, &policy).contains(&70));
    }

    #[test]
    fn our_own_streams_are_known_by_pid_id_or_name() {
        let graph = desktop();
        let own = |id: u32| graph.nodes.iter().find(|n| n.id == id).is_some_and(|n| is_own(n, 999));
        assert!(own(64) && own(65));
        assert!(!own(60));
        let named = node(80, MediaClass::StreamOutput, "aftersight-system-audio");
        assert!(is_own(&named, 1));
        let by_id = app(81, MediaClass::StreamOutput, 5, &["com.aftersight.app"], true);
        assert!(is_own(&by_id, 1));
    }

    #[test]
    fn recording_streams_on_the_default_source_are_mic_users() {
        let graph = desktop();
        let processes = audio_processes(&graph);
        let zoom_in: Vec<_> = processes.iter().filter(|p| p.object == 63).collect();
        assert_eq!(zoom_in.len(), 2, "one entry per app id");
        assert!(zoom_in.iter().all(|p| p.running_input && !p.running_output && p.pid == 600));
        assert!(processes.iter().any(|p| p.object == 65 && p.running_input && p.pid == 999));
        assert!(processes.iter().any(|p| p.object == 66 && p.bundle_id.is_none()));
        assert_eq!(default_input_running(&graph), Some(true));

        // A recording stream on another source is not using the default.
        let mut other = graph.clone();
        other.links = vec![Link { output_node: 41, input_node: 63 }];
        assert!(audio_processes(&other).iter().all(|p| !p.running_input));
        assert_eq!(default_input_running(&other), Some(false));
        // A paused (linked, not running) stream is not recording.
        let mut idle = graph;
        for node in &mut idle.nodes {
            if node.class == MediaClass::StreamInput {
                node.running = false;
            }
        }
        assert_eq!(default_input_running(&idle), Some(false));
    }

    #[test]
    fn no_pipewire_is_unavailable_with_guidance() {
        assert_eq!(availability(Server::PipeWire, false), Ok(()));
        assert_eq!(availability(Server::PipeWire, true), Err(Unavailable::AppAudioRefused));
        assert_eq!(
            availability(Server::PulseAudioOnly, false),
            Err(Unavailable::NoPipeWire { pulseaudio: true })
        );
        assert_eq!(
            availability(Server::None, false),
            Err(Unavailable::NoPipeWire { pulseaudio: false })
        );
        assert_eq!(server_guidance(Server::PipeWire, true), None);
        assert!(server_guidance(Server::PulseAudioOnly, false)
            .is_some_and(|g| g.contains("pipewire-pulse")));
        assert!(server_guidance(Server::None, false).is_some_and(|g| g.contains("pipewire")));
        assert!(server_guidance(Server::PulseAudioOnly, true)
            .is_some_and(|g| g.contains("xdg-run/pipewire-0")));
    }

    #[test]
    fn the_output_is_the_default_sink_at_the_graph_rate() {
        let graph = desktop();
        let out = output(&graph).expect("a sink");
        assert_eq!(out.uid_hash, source_device_id("alsa_output.speakers", None));
        assert_eq!(out.sample_rate, 48_000);
        let forced = Graph { clock_rate: Some(44_100), ..graph.clone() };
        assert_eq!(output(&forced).map(|o| o.sample_rate), Some(44_100));
        let none = Graph { nodes: Vec::new(), ..graph };
        assert_eq!(output(&none), None);
    }

    #[test]
    fn app_channels_map_onto_the_stereo_capture() {
        assert_eq!(channel_targets("MONO"), ["FL", "FR"]);
        assert_eq!(channel_targets("FL"), ["FL"]);
        assert_eq!(channel_targets("FR"), ["FR"]);
        assert_eq!(channel_targets("FC"), ["FL", "FR"]);
        assert_eq!(channel_targets("RL"), ["FL"]);
        assert_eq!(channel_targets("SR"), ["FR"]);
        assert_eq!(channel_targets("LFE"), [] as [&str; 0]);
        assert_eq!(channel_targets(""), [] as [&str; 0]);
        for target in ["MONO", "FL", "FR", "FC", "RL", "RR", "SL", "SR", "AUX0", "AUX1"] {
            assert!(channel_targets(target).iter().all(|ch| CAPTURE_CHANNELS.contains(ch)));
        }
    }

    #[test]
    fn running_ids_are_sorted_and_unique() {
        let processes = [
            ProcessEntry { pid: 1, ids: strings(&["zoom"]) },
            ProcessEntry { pid: 2, ids: strings(&["org.mozilla.firefox", "firefox"]) },
            ProcessEntry { pid: 3, ids: strings(&["zoom"]) },
        ];
        assert_eq!(running_ids(&processes), strings(&["firefox", "org.mozilla.firefox", "zoom"]));
    }
}
