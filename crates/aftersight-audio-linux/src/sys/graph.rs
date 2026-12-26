//! The `aftersight-pipewire` thread: connection, graph mirror, link policy
//! and streams. Everything here runs on that thread except the two
//! `process` callbacks, which run on PipeWire's data thread and touch only
//! what they own (the ring producer, the counters, buffers allocated before
//! the stream connected).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_audio::{AudioError, RingProducer};
use pipewire as pw;
use pw::proxy::ProxyT;
use pw::spa;
use pw::types::ObjectType;

use super::{lock, probe_without_pipewire, Cmd, Shared};
use crate::mix::{f32le_into, is_silent, Mixer, MAX_FRAMES};
use crate::model::{
    ClientProps, Graph, Link, LinkPolicy, MediaClass, Node, OpenRequest, Server, StreamCounters,
};
use crate::rules;

/// `-EPIPE`: the core error PipeWire sends when the connection is lost.
const EPIPE: i32 = 32;
/// `-EPERM` / `-EACCES`: a link the session manager refused.
const EPERM: i32 = 1;
const EACCES: i32 = 13;
/// A stream still not open after this long is destroyed (its requester
/// gave up long ago).
const OPEN_LIMIT: Duration = Duration::from_secs(5);
/// First and longest wait between connection attempts.
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Our node names (see `rules::OWN_NODE_PREFIX`).
const MIC_NODE: &str = "aftersight-mic";
const MIX_NODE: &str = "aftersight-system-audio";

type OpenReply = SyncSender<Result<u64, AudioError>>;
/// Closes waiting for the server's `done` (sync sequence, reply).
type Pending = Rc<RefCell<Vec<(i32, SyncSender<()>)>>>;

/// What outlives one connection.
#[derive(Default)]
struct Persist {
    policy: Option<LinkPolicy>,
    next_id: u64,
}

/// How a session ended.
enum End {
    Quit,
    Retry,
}

/// The thread's body: connect, run, retry after a backoff until told to
/// quit.
pub(super) fn run(
    shared: &Arc<Shared>,
    mut receiver: pw::channel::Receiver<Cmd>,
    ready: &SyncSender<()>,
) {
    pw::init();
    let mut persist = Persist::default();
    let mut backoff = BACKOFF_FIRST;
    loop {
        let (end, back, connected) = session(shared, receiver, &mut persist, ready, backoff);
        receiver = back;
        *lock(&shared.graph) = Graph::default();
        shared.refused.store(false, Ordering::Release);
        match end {
            End::Quit => return,
            End::Retry if connected => backoff = BACKOFF_FIRST,
            End::Retry => backoff = (backoff * 2).min(BACKOFF_MAX),
        }
    }
}

/// One connection (or one backoff wait without a server). Returns the
/// receiver so the next session can attach it again.
fn session(
    shared: &Arc<Shared>,
    receiver: pw::channel::Receiver<Cmd>,
    persist: &mut Persist,
    ready: &SyncSender<()>,
    backoff: Duration,
) -> (End, pw::channel::Receiver<Cmd>, bool) {
    let Ok(mainloop) = pw::main_loop::MainLoopRc::new(None) else {
        std::thread::sleep(backoff);
        return (End::Retry, receiver, false);
    };
    let connection = pw::context::ContextRc::new(&mainloop, None)
        .ok()
        .and_then(|context| context.connect_rc(None).ok().map(|core| (context, core)));
    let Some((_context, core)) = connection else {
        shared.set_server(probe_without_pipewire());
        let _ = ready.try_send(());
        Shared::wake(&shared.mic_wake);
        Shared::wake(&shared.system_wake);
        return idle(&mainloop, receiver, persist, backoff);
    };
    let Ok(registry) = core.get_registry_rc() else {
        return idle(&mainloop, receiver, persist, backoff);
    };
    shared.set_server(Server::PipeWire);
    tracing::info!(sandboxed = shared.sandboxed, "connected to PipeWire");

    let quit = Rc::new(Cell::new(false));
    let state =
        Rc::new(RefCell::new(State::new(core.clone(), Arc::clone(shared), persist.policy.take())));
    let pending: Pending = Rc::new(RefCell::new(Vec::new()));

    let _core_listener = core_listener(&core, &mainloop, &pending, ready.clone());

    // The graph mirror.
    let on_global = Rc::clone(&state);
    let bind_registry = registry.downgrade();
    let on_remove = Rc::clone(&state);
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            let Some(registry) = bind_registry.upgrade() else { return };
            let Ok(mut state) = on_global.try_borrow_mut() else { return };
            state.add_global(&registry, global, &on_global);
        })
        .global_remove(move |id| {
            if let Ok(mut state) = on_remove.try_borrow_mut() {
                state.remove_global(id);
            }
        })
        .register();

    // Requests.
    let on_cmd = Rc::clone(&state);
    let cmd_loop = mainloop.downgrade();
    let cmd_quit = Rc::clone(&quit);
    let cmd_pending = Rc::clone(&pending);
    let cmd_core = core.clone();
    let attached = receiver.attach(mainloop.loop_(), move |cmd: Cmd| {
        if matches!(cmd, Cmd::Quit) {
            cmd_quit.set(true);
            if let Some(mainloop) = cmd_loop.upgrade() {
                mainloop.quit();
            }
        } else {
            handle(cmd, &on_cmd, &cmd_core, &cmd_pending);
        }
    });

    // Streams whose requester gave up.
    let sweep = Rc::clone(&state);
    let timer = mainloop.loop_().add_timer(move |_| {
        let abandoned = sweep.try_borrow_mut().map_or_default(|mut state| state.take_abandoned());
        for stream in abandoned {
            stream.destroy();
        }
    });
    let _ = timer.update_timer(Some(Duration::from_millis(500)), Some(Duration::from_millis(500)));

    mainloop.run();

    // Tear down: our streams and links first, then the proxies.
    let streams = state.try_borrow_mut().map_or_default(|mut state| state.take_all());
    for stream in streams {
        stream.destroy();
    }
    for (_, reply) in pending.borrow_mut().drain(..) {
        let _ = reply.try_send(());
    }
    persist.policy = state.try_borrow_mut().ok().and_then(|mut state| state.policy.take());
    persist.next_id = persist.next_id.max(state.try_borrow().map_or(0, |s| s.next_id));
    let receiver = attached.deattach();
    let end = if quit.get() { End::Quit } else { End::Retry };
    shared.set_server(probe_without_pipewire());
    Shared::wake(&shared.mic_wake);
    Shared::wake(&shared.system_wake);
    (end, receiver, true)
}

/// Quits the loop when the connection is lost; answers closes waiting
/// for the server's `done`.
///
/// `ready` is answered after two round trips: the first returns the
/// registry's globals, the second the metadata values and node infos of
/// what the first bound. Until then the graph is not worth reading.
fn core_listener(
    core: &pw::core::CoreRc,
    mainloop: &pw::main_loop::MainLoopRc,
    pending: &Pending,
    ready: SyncSender<()>,
) -> pw::core::Listener {
    let lost_loop = mainloop.downgrade();
    let done_pending = Rc::clone(pending);
    let first = core.sync(0).map(|seq| seq.seq()).ok();
    let initial: Rc<Cell<(Option<i32>, u8)>> = Rc::new(Cell::new((first, 2)));
    if first.is_none() {
        let _ = ready.try_send(());
    }
    let again = core.downgrade();
    core.add_listener_local()
        .error(move |id, _seq, res, _message| {
            if id == 0 && res == -EPIPE {
                tracing::warn!("the PipeWire connection was lost");
                if let Some(mainloop) = lost_loop.upgrade() {
                    mainloop.quit();
                }
            }
        })
        .done(move |id, seq| {
            if id == 0 {
                if let (Some(want), rounds) = initial.get() {
                    if want == seq.seq() {
                        let next = (rounds > 1)
                            .then(|| again.upgrade())
                            .flatten()
                            .and_then(|core| core.sync(0).ok())
                            .map(|seq| seq.seq());
                        initial.set((next, rounds.saturating_sub(1)));
                        if next.is_none() {
                            let _ = ready.try_send(());
                        }
                    }
                }
                done_pending.borrow_mut().retain(|(want, reply)| {
                    if *want == seq.seq() {
                        let _ = reply.try_send(());
                        false
                    } else {
                        true
                    }
                });
            }
        })
        .register()
}

/// Runs one request on the connected loop.
fn handle(cmd: Cmd, state: &Rc<RefCell<State>>, core: &pw::core::CoreRc, pending: &Pending) {
    match cmd {
        Cmd::Quit => {}
        Cmd::Policy(policy) => {
            if let Ok(mut state) = state.try_borrow_mut() {
                state.policy = Some(policy);
                state.reconcile();
            }
        }
        Cmd::Open { request, sink, counters, reply } => {
            let Ok(mut state) = state.try_borrow_mut() else {
                let _ = reply.try_send(Err(AudioError::Device("the PipeWire thread is busy")));
                return;
            };
            state.open(&request, sink, counters, reply);
        }
        Cmd::Close { id, reply } => {
            let closed = state.try_borrow_mut().ok().and_then(|mut state| state.take_stream(id));
            // Disconnected outside the borrow: disconnecting emits the
            // stream's state change synchronously.
            if let Some(stream) = closed {
                stream.destroy();
            }
            // Answered once the server has processed everything before
            // the sync: the node is gone from the graph.
            match core.sync(0) {
                Ok(seq) => pending.borrow_mut().push((seq.seq(), reply)),
                Err(_) => {
                    let _ = reply.try_send(());
                }
            }
        }
    }
}

/// No server: answer requests (opens fail, closes succeed, policies are
/// kept) until the backoff ends.
fn idle(
    mainloop: &pw::main_loop::MainLoopRc,
    receiver: pw::channel::Receiver<Cmd>,
    persist: &mut Persist,
    backoff: Duration,
) -> (End, pw::channel::Receiver<Cmd>, bool) {
    let quit = Rc::new(Cell::new(false));
    let policy: Rc<RefCell<Option<LinkPolicy>>> = Rc::new(RefCell::new(persist.policy.take()));
    let cmd_loop = mainloop.downgrade();
    let cmd_quit = Rc::clone(&quit);
    let cmd_policy = Rc::clone(&policy);
    let attached = receiver.attach(mainloop.loop_(), move |cmd: Cmd| match cmd {
        Cmd::Quit => {
            cmd_quit.set(true);
            if let Some(mainloop) = cmd_loop.upgrade() {
                mainloop.quit();
            }
        }
        Cmd::Policy(new) => *cmd_policy.borrow_mut() = Some(new),
        Cmd::Open { reply, .. } => {
            let _ = reply.try_send(Err(AudioError::Device("no PipeWire server")));
        }
        Cmd::Close { reply, .. } => {
            let _ = reply.try_send(());
        }
    });
    let timer_loop = mainloop.downgrade();
    let timer = mainloop.loop_().add_timer(move |_| {
        if let Some(mainloop) = timer_loop.upgrade() {
            mainloop.quit();
        }
    });
    let _ = timer.update_timer(Some(backoff), None);
    mainloop.run();
    persist.policy = policy.borrow_mut().take();
    let end = if quit.get() { End::Quit } else { End::Retry };
    (end, attached.deattach(), false)
}

// ---------------------------------------------------------------------------
// The graph mirror
// ---------------------------------------------------------------------------

struct NodeRec {
    node: Node,
    client: Option<u32>,
    device: Option<u32>,
    props: ClientProps,
    desktop_id: Option<String>,
    _proxy: pw::node::Node,
    _listener: pw::node::NodeListener,
}

struct PortRec {
    node: u32,
    output: bool,
    monitor: bool,
    channel: String,
}

struct ClientRec {
    props: ClientProps,
    pid: Option<u32>,
}

/// A link we created to the system-audio capture.
struct OurLink {
    proxy: pw::link::Link,
    _listener: pw::proxy::ProxyListener,
}

/// One of our streams. Dropped only after [`StreamRec::destroy`].
pub(super) struct StreamRec {
    stream: pw::stream::StreamRc,
    listener: Option<pw::stream::StreamListener<()>>,
    reply: Rc<RefCell<Option<OpenReply>>>,
    abandoned: Rc<Cell<bool>>,
    opened: Instant,
    mix: bool,
}

impl StreamRec {
    /// Disconnects (the data thread stops calling `process` before this
    /// returns) and destroys the stream: its node leaves the graph.
    fn destroy(mut self) {
        let _ = self.stream.disconnect();
        drop(self.listener.take());
        // A requester still waiting is told the open failed.
        if let Some(reply) = self.reply.borrow_mut().take() {
            let _ = reply.try_send(Err(AudioError::Device("the stream was closed")));
        }
    }
}

struct Metadata {
    _proxy: pw::metadata::Metadata,
    _listener: pw::metadata::MetadataListener,
}

struct State {
    core: pw::core::CoreRc,
    shared: Arc<Shared>,
    nodes: HashMap<u32, NodeRec>,
    ports: HashMap<u32, PortRec>,
    links: HashMap<u32, Link>,
    clients: HashMap<u32, ClientRec>,
    devices: HashMap<u32, Option<String>>,
    metadata: Vec<Metadata>,
    default_source: Option<String>,
    default_sink: Option<String>,
    clock_rate: Option<String>,
    force_rate: Option<String>,
    streams: HashMap<u64, StreamRec>,
    mix: Option<u64>,
    our_links: HashMap<(u32, u32), OurLink>,
    policy: Option<LinkPolicy>,
    next_id: u64,
    published: Graph,
}

fn prop(dict: Option<&spa::utils::dict::DictRef>, key: &str) -> Option<String> {
    dict.and_then(|dict| dict.get(key)).map(str::to_owned)
}

fn prop_u32(dict: Option<&spa::utils::dict::DictRef>, key: &str) -> Option<u32> {
    dict.and_then(|dict| dict.get(key)).and_then(|value| value.trim().parse().ok())
}

impl State {
    fn new(core: pw::core::CoreRc, shared: Arc<Shared>, policy: Option<LinkPolicy>) -> Self {
        Self {
            core,
            shared,
            nodes: HashMap::new(),
            ports: HashMap::new(),
            links: HashMap::new(),
            clients: HashMap::new(),
            devices: HashMap::new(),
            metadata: Vec::new(),
            default_source: None,
            default_sink: None,
            clock_rate: None,
            force_rate: None,
            streams: HashMap::new(),
            mix: None,
            our_links: HashMap::new(),
            policy,
            next_id: 1,
            published: Graph::default(),
        }
    }

    fn add_global(
        &mut self,
        registry: &pw::registry::RegistryRc,
        global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
        this: &Rc<RefCell<Self>>,
    ) {
        let props = global.props;
        match global.type_ {
            ObjectType::Node => self.add_node(registry, global, this),
            ObjectType::Port => {
                let Some(node) = prop_u32(props, "node.id") else { return };
                self.ports.insert(
                    global.id,
                    PortRec {
                        node,
                        output: prop(props, "port.direction").as_deref() == Some("out"),
                        monitor: prop(props, "port.monitor").as_deref() == Some("true"),
                        channel: prop(props, "audio.channel").unwrap_or_default(),
                    },
                );
                self.reconcile();
            }
            ObjectType::Link => {
                let (Some(output_node), Some(input_node)) =
                    (prop_u32(props, "link.output.node"), prop_u32(props, "link.input.node"))
                else {
                    return;
                };
                self.links.insert(global.id, Link { output_node, input_node });
                self.publish();
            }
            ObjectType::Client => {
                let pid = prop_u32(props, "application.process.id")
                    .or_else(|| prop_u32(props, "pipewire.sec.pid"));
                self.clients.insert(global.id, ClientRec { props: client_props(props), pid });
                self.publish();
            }
            ObjectType::Device => {
                self.devices.insert(global.id, prop(props, "device.serial"));
            }
            ObjectType::Metadata => self.add_metadata(registry, global, this),
            _ => {}
        }
    }

    fn add_node(
        &mut self,
        registry: &pw::registry::RegistryRc,
        global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
        this: &Rc<RefCell<Self>>,
    ) {
        let (id, props) = (global.id, global.props);
        let class = rules::media_class(&prop(props, "media.class").unwrap_or_default());
        if class == MediaClass::Other {
            return;
        }
        let Ok(proxy) = registry.bind::<pw::node::Node, _>(global) else { return };
        let on_info = Rc::downgrade(this);
        let listener = proxy
            .add_listener_local()
            .info(move |info| {
                let running = matches!(info.state(), pw::node::NodeState::Running);
                let Some(state) = on_info.upgrade() else { return };
                let Ok(mut state) = state.try_borrow_mut() else { return };
                if let Some(rec) = state.nodes.get_mut(&id) {
                    if rec.node.running != running {
                        rec.node.running = running;
                        state.publish();
                    }
                }
            })
            .register();
        let pid = prop_u32(props, "application.process.id");
        let desktop_id = pid
            .and_then(super::procs::desktop_cgroup)
            .and_then(|cgroup| rules::desktop_id_from_cgroup(&cgroup));
        let node = Node {
            id,
            serial: prop(props, "object.serial").and_then(|serial| serial.parse().ok()),
            name: prop(props, "node.name").unwrap_or_default(),
            description: prop(props, "node.description")
                .or_else(|| prop(props, "node.nick"))
                .unwrap_or_default(),
            class,
            pid,
            ..Node::default()
        };
        self.nodes.insert(
            id,
            NodeRec {
                node,
                client: prop_u32(props, "client.id"),
                device: prop_u32(props, "device.id"),
                props: client_props(props),
                desktop_id,
                _proxy: proxy,
                _listener: listener,
            },
        );
        self.publish();
        self.reconcile();
    }

    fn add_metadata(
        &mut self,
        registry: &pw::registry::RegistryRc,
        global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
        this: &Rc<RefCell<Self>>,
    ) {
        let name = prop(global.props, "metadata.name");
        let settings = match name.as_deref() {
            Some("default") => false,
            Some("settings") => true,
            _ => return,
        };
        let Ok(proxy) = registry.bind::<pw::metadata::Metadata, _>(global) else { return };
        let on_property = Rc::downgrade(this);
        let listener = proxy
            .add_listener_local()
            .property(move |subject, key, _type, value| {
                let Some(state) = on_property.upgrade() else { return 0 };
                let Ok(mut state) = state.try_borrow_mut() else { return 0 };
                if subject != 0 {
                    return 0;
                }
                let value = value.map(str::to_owned);
                match (settings, key) {
                    (false, None) => {
                        state.default_source = None;
                        state.default_sink = None;
                    }
                    (false, Some("default.audio.source")) => {
                        state.default_source = value.as_deref().and_then(rules::default_name);
                    }
                    (false, Some("default.audio.sink")) => {
                        state.default_sink = value.as_deref().and_then(rules::default_name);
                    }
                    (true, None) => {
                        state.clock_rate = None;
                        state.force_rate = None;
                    }
                    (true, Some("clock.rate")) => state.clock_rate = value,
                    (true, Some("clock.force-rate")) => state.force_rate = value,
                    _ => return 0,
                }
                state.publish();
                0
            })
            .register();
        self.metadata.push(Metadata { _proxy: proxy, _listener: listener });
    }

    fn remove_global(&mut self, id: u32) {
        if self.nodes.remove(&id).is_some() {
            self.ports.retain(|_, port| port.node != id);
            self.publish();
            self.reconcile();
        } else if self.ports.remove(&id).is_some() {
            self.our_links.retain(|(output, input), _| *output != id && *input != id);
            self.reconcile();
        } else if self.links.remove(&id).is_some() || self.clients.remove(&id).is_some() {
            self.publish();
        } else {
            self.devices.remove(&id);
        }
    }

    /// The node as the rules see it: app ids from the node's own
    /// properties, then its client's, plus the scope's desktop id.
    fn model(&self, rec: &NodeRec) -> Node {
        let client = rec.client.and_then(|id| self.clients.get(&id));
        let merged = ClientProps {
            binary: rec
                .props
                .binary
                .clone()
                .or_else(|| client.and_then(|c| c.props.binary.clone())),
            name: rec.props.name.clone().or_else(|| client.and_then(|c| c.props.name.clone())),
            portal_app_id: rec
                .props
                .portal_app_id
                .clone()
                .or_else(|| client.and_then(|c| c.props.portal_app_id.clone())),
            app_id: rec
                .props
                .app_id
                .clone()
                .or_else(|| client.and_then(|c| c.props.app_id.clone())),
        };
        let mut node = rec.node.clone();
        node.pid = node.pid.or_else(|| client.and_then(|c| c.pid));
        let desktop_id = rec.desktop_id.clone().or_else(|| {
            node.pid
                .and_then(super::procs::desktop_cgroup)
                .and_then(|cgroup| rules::desktop_id_from_cgroup(&cgroup))
        });
        if matches!(node.class, MediaClass::StreamInput | MediaClass::StreamOutput) {
            node.app_ids = rules::app_ids(&merged, desktop_id.as_deref());
        }
        node.device_serial = rec.device.and_then(|id| self.devices.get(&id).cloned().flatten());
        node
    }

    /// Publishes the graph and wakes whichever supervisor a change concerns.
    fn publish(&mut self) {
        let mut nodes: Vec<Node> = self.nodes.values().map(|rec| self.model(rec)).collect();
        nodes.sort_by_key(|node| node.id);
        let mut links: Vec<Link> = self.links.values().copied().collect();
        links.sort_by_key(|link| (link.output_node, link.input_node));
        let graph = Graph {
            nodes,
            links,
            default_source: self.default_source.clone(),
            default_sink: self.default_sink.clone(),
            clock_rate: rules::clock_rate(self.clock_rate.as_deref(), self.force_rate.as_deref()),
        };
        if graph == self.published {
            return;
        }
        let ids = |graph: &Graph, class: MediaClass| -> Vec<u32> {
            graph.nodes.iter().filter(|node| node.class == class).map(|node| node.id).collect()
        };
        let mic_changed = graph.default_source != self.published.default_source
            || ids(&graph, MediaClass::Source) != ids(&self.published, MediaClass::Source);
        let system_changed = graph.default_sink != self.published.default_sink
            || graph.clock_rate != self.published.clock_rate
            || ids(&graph, MediaClass::StreamOutput)
                != ids(&self.published, MediaClass::StreamOutput)
            || ids(&graph, MediaClass::Sink) != ids(&self.published, MediaClass::Sink);
        *lock(&self.shared.graph) = graph.clone();
        self.published = graph;
        if mic_changed {
            Shared::wake(&self.shared.mic_wake);
        }
        if system_changed {
            Shared::wake(&self.shared.system_wake);
        }
    }

    /// Makes our links match the policy: app output ports to the capture's
    /// input ports for every stream the policy links, nothing else.
    fn reconcile(&mut self) {
        let capture = self.mix.and_then(|id| self.streams.get(&id)).map(|rec| rec.stream.node_id());
        let (Some(capture), Some(policy)) =
            (capture.filter(|id| *id != u32::MAX), self.policy.clone())
        else {
            for (_, link) in self.our_links.drain() {
                let _ = self.core.destroy_object(link.proxy);
            }
            return;
        };
        let inputs: HashMap<&str, u32> = self
            .ports
            .iter()
            .filter(|(_, port)| port.node == capture && !port.output)
            .map(|(id, port)| (port.channel.as_str(), *id))
            .collect();
        let linked: HashSet<u32> = self
            .nodes
            .values()
            .map(|rec| self.model(rec))
            .filter(|node| rules::should_link(node, &policy))
            .map(|node| node.id)
            .collect();
        let mut wanted: HashMap<(u32, u32), u32> = HashMap::new();
        for (port_id, port) in &self.ports {
            if !port.output || port.monitor || !linked.contains(&port.node) {
                continue;
            }
            for channel in rules::channel_targets(&port.channel) {
                if let Some(input) = inputs.get(channel) {
                    wanted.insert((*port_id, *input), port.node);
                }
            }
        }
        // Unlink first: capturing less is never held back.
        let core = self.core.clone();
        let stale: Vec<(u32, u32)> =
            self.our_links.keys().filter(|key| !wanted.contains_key(key)).copied().collect();
        for key in stale {
            if let Some(link) = self.our_links.remove(&key) {
                let _ = core.destroy_object(link.proxy);
            }
        }
        for ((output, input), node) in wanted {
            if self.our_links.contains_key(&(output, input)) {
                continue;
            }
            let mut props = pw::properties::PropertiesBox::new();
            props.insert("link.output.node", node.to_string());
            props.insert("link.output.port", output.to_string());
            props.insert("link.input.node", capture.to_string());
            props.insert("link.input.port", input.to_string());
            props.insert("object.linger", "false");
            if let Ok(proxy) = core.create_object::<pw::link::Link>("link-factory", &props) {
                let shared = Arc::clone(&self.shared);
                let listener = proxy
                    .upcast_ref()
                    .add_listener_local()
                    .error(move |_seq, res, _message| {
                        if res == -EPERM || res == -EACCES {
                            tracing::warn!("the session manager refused a link to an app's audio");
                            shared.refused.store(true, Ordering::Release);
                            Shared::wake(&shared.system_wake);
                        } else {
                            tracing::debug!(res, "a link to an app's audio failed");
                        }
                    })
                    .register();
                self.our_links.insert((output, input), OurLink { proxy, _listener: listener });
            } else {
                tracing::warn!("could not ask PipeWire for a link");
            }
        }
    }

    // -- streams --------------------------------------------------------------

    fn open(
        &mut self,
        request: &OpenRequest,
        sink: RingProducer,
        counters: Arc<StreamCounters>,
        reply: OpenReply,
    ) {
        let id = self.next_id;
        self.next_id += 1;
        let mix = matches!(request, OpenRequest::Mix { .. });
        if mix && self.mix.is_some() {
            let _ = reply.try_send(Err(AudioError::Device("system audio is already open")));
            return;
        }
        match self.create_stream(id, request, sink, counters, reply) {
            Ok(rec) => {
                self.streams.insert(id, rec);
                if mix {
                    self.mix = Some(id);
                }
            }
            Err((reply, error)) => {
                let _ = reply.try_send(Err(error));
            }
        }
    }

    #[allow(clippy::too_many_lines)] // One stream's setup, in order.
    fn create_stream(
        &self,
        id: u64,
        request: &OpenRequest,
        mut sink: RingProducer,
        counters: Arc<StreamCounters>,
        reply: OpenReply,
    ) -> Result<StreamRec, (OpenReply, AudioError)> {
        let (rate, channels, mix) = match request {
            OpenRequest::Mic { sample_rate, channels, .. } => {
                (*sample_rate, u32::from(*channels).max(1), false)
            }
            OpenRequest::Mix { sample_rate } => (*sample_rate, 2, true),
        };
        let mut props = pw::properties::PropertiesBox::new();
        props.insert("media.type", "Audio");
        props.insert("media.category", "Capture");
        props.insert("application.name", "Aftersight");
        props.insert("node.dont-reconnect", "true");
        match request {
            OpenRequest::Mic { node, .. } => {
                props.insert("media.role", "Communication");
                props.insert("node.name", MIC_NODE);
                props.insert("node.description", "Aftersight microphone");
                props.insert("target.object", node.as_str());
                props.insert("node.dont-fallback", "true");
            }
            OpenRequest::Mix { .. } => {
                props.insert("media.role", "Production");
                props.insert("node.name", MIX_NODE);
                props.insert("node.description", "Aftersight system audio");
                // The session manager never connects it; we link app
                // streams to it ourselves.
                props.insert("node.autoconnect", "false");
            }
        }
        let name = if mix { MIX_NODE } else { MIC_NODE };
        let Ok(stream) = pw::stream::StreamRc::new(self.core.clone(), name, props) else {
            return Err((reply, AudioError::Device("could not create a PipeWire stream")));
        };
        let reply_slot: Rc<RefCell<Option<OpenReply>>> = Rc::new(RefCell::new(Some(reply)));
        let abandoned = Rc::new(Cell::new(false));
        let on_state_reply = Rc::clone(&reply_slot);
        let on_state_abandoned = Rc::clone(&abandoned);
        // Allocated here, on this thread, before the data thread runs.
        let mut decoded = vec![0.0_f32; MAX_FRAMES * channels as usize];
        let mut downmix = Mixer::new(channels as usize);
        let frame_channels = u64::from(channels);
        let builder =
            stream.add_local_listener_with_user_data(()).state_changed(move |_, (), _old, new| {
                use pw::stream::StreamState;
                let answer = match &new {
                    StreamState::Paused | StreamState::Streaming => Some(Ok(id)),
                    StreamState::Error(message) => Some(Err(open_error(message))),
                    StreamState::Unconnected | StreamState::Connecting => None,
                };
                if let Some(answer) = answer {
                    if let Some(reply) = on_state_reply.borrow_mut().take() {
                        if let Err(TrySendError::Disconnected(_) | TrySendError::Full(_)) =
                            reply.try_send(answer)
                        {
                            on_state_abandoned.set(true);
                        }
                    }
                }
                if matches!(new, StreamState::Error(_)) {
                    tracing::warn!("a PipeWire capture stream failed");
                }
            });
        // The data thread: decode, mix, push, count. Nothing else.
        let builder = if mix {
            builder.process(move |stream, ()| {
                let Some(mut buffer) = stream.dequeue_buffer() else { return };
                let Some(data) = buffer.datas_mut().first_mut() else { return };
                let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let Some(bytes) = data.data() else { return };
                let end = offset.saturating_add(size).min(bytes.len());
                let count = f32le_into(&bytes[offset.min(end)..end], &mut decoded);
                let mixed = downmix.mix(&decoded[..count]);
                sink.push(mixed.samples);
                counters.count(mixed.samples.len() as u64, mixed.silent);
            })
        } else {
            builder.process(move |stream, ()| {
                let Some(mut buffer) = stream.dequeue_buffer() else { return };
                let Some(data) = buffer.datas_mut().first_mut() else { return };
                let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let Some(bytes) = data.data() else { return };
                let end = offset.saturating_add(size).min(bytes.len());
                let count = f32le_into(&bytes[offset.min(end)..end], &mut decoded);
                let samples = &decoded[..count];
                sink.push(samples);
                counters.count(count as u64 / frame_channels, is_silent(samples));
            })
        };
        let Ok(listener) = builder.register() else {
            let reply = reply_slot.borrow_mut().take();
            return Err((
                reply.unwrap_or_else(dead_reply),
                AudioError::Device("could not listen to a stream"),
            ));
        };
        let Some(format) = format_pod(rate, channels) else {
            let reply = reply_slot.borrow_mut().take();
            return Err((
                reply.unwrap_or_else(dead_reply),
                AudioError::Format("could not describe the format"),
            ));
        };
        let Some(pod) = spa::pod::Pod::from_bytes(&format) else {
            let reply = reply_slot.borrow_mut().take();
            return Err((
                reply.unwrap_or_else(dead_reply),
                AudioError::Format("could not describe the format"),
            ));
        };
        let mut flags = pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS
            | pw::stream::StreamFlags::DONT_RECONNECT;
        if !mix {
            flags |= pw::stream::StreamFlags::AUTOCONNECT;
        }
        if stream.connect(spa::utils::Direction::Input, None, flags, &mut [pod]).is_err() {
            let reply = reply_slot.borrow_mut().take();
            return Err((
                reply.unwrap_or_else(dead_reply),
                AudioError::Device("could not connect a stream"),
            ));
        }
        Ok(StreamRec {
            stream,
            listener: Some(listener),
            reply: reply_slot,
            abandoned,
            opened: Instant::now(),
            mix,
        })
    }

    fn take_stream(&mut self, id: u64) -> Option<StreamRec> {
        let rec = self.streams.remove(&id)?;
        if rec.mix {
            self.mix = None;
            // Links go before the node.
            self.reconcile();
        }
        Some(rec)
    }

    fn take_abandoned(&mut self) -> Vec<StreamRec> {
        let gone: Vec<u64> = self
            .streams
            .iter()
            .filter(|(_, rec)| {
                rec.abandoned.get()
                    || (rec.reply.borrow().is_some() && rec.opened.elapsed() > OPEN_LIMIT)
            })
            .map(|(id, _)| *id)
            .collect();
        gone.into_iter().filter_map(|id| self.take_stream(id)).collect()
    }

    fn take_all(&mut self) -> Vec<StreamRec> {
        let ids: Vec<u64> = self.streams.keys().copied().collect();
        ids.into_iter().filter_map(|id| self.take_stream(id)).collect()
    }
}

/// A reply channel nobody reads (a requester already answered).
fn dead_reply() -> OpenReply {
    std::sync::mpsc::sync_channel(1).0
}

fn open_error(message: &str) -> AudioError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("permission") || lower.contains("denied") || lower.contains("not allowed") {
        AudioError::PermissionDenied
    } else {
        AudioError::Device("PipeWire refused the stream")
    }
}

fn client_props(props: Option<&spa::utils::dict::DictRef>) -> ClientProps {
    ClientProps {
        binary: prop(props, "application.process.binary"),
        name: prop(props, "application.name"),
        portal_app_id: prop(props, "pipewire.access.portal.app_id"),
        app_id: prop(props, "application.id"),
    }
}

/// An `EnumFormat` pod: F32LE at `rate` with `channels` (mono, or FL+FR).
fn format_pod(rate: u32, channels: u32) -> Option<Vec<u8>> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(rate);
    info.set_channels(channels);
    let mut position = [0_u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    if channels == 1 {
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    } else {
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    }
    info.set_position(position);
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .ok()
    .map(|(cursor, _)| cursor.into_inner())
}
