//! Accessibility walk, independent of the macOS AX calls.
//!
//! The walk is breadth-first and stops at [`MAX_DEPTH`], [`MAX_NODES`],
//! [`MAX_CHARS`], or the caller's deadline. A stop sets `truncated`. Password
//! values are never requested. A focused secure field sets
//! `contains_secure_field` and the returned text is empty; the gate then
//! drops the frame before any pixels are taken.
//!
//! # Private-window heuristics
//!
//! Markers are the English strings these browsers put on the window. A
//! localized title that does not contain them is a miss, which [ADR 0005](../../../docs/adr/0005-a11y-first-ocr-fallback.md)
//! already accepts.
//!
//! - Safari (`com.apple.Safari`): the window title or description contains
//!   `Private Browsing`, `(Private)`, ` — Private`, ` – Private`, or
//!   ` - Private`. A toolbar badge whose title is exactly `Private Browsing`
//!   counts at depth 0 or 1.
//! - Chrome (`com.google.Chrome`) and Arc (`company.thebrowser.Browser`):
//!   the window title or description contains `(Incognito)`, ` — Incognito`,
//!   ` – Incognito`, or ` - Incognito`. A badge titled exactly `Incognito`
//!   counts at depth 0 or 1. Arc uses Chromium's incognito window, so the
//!   same markers apply. A normal tab whose page title is the word Incognito
//!   does not match, because the browser suffix is absent.
//! - Edge (`com.microsoft.edgemac`): the same shapes as Chrome, with
//!   `InPrivate` in place of `Incognito`.
//! - Firefox (`org.mozilla.firefox`): the window title or description
//!   contains `Private Browsing`. A badge titled exactly `Private Browsing`
//!   counts at depth 0 or 1.
//!
//! The per-window cache hashes child counts and titles, plus whether a secure
//! field is focused. A hit skips the second walk, which is the one that reads
//! `AXValue`. Focusing a password field changes the hash, so a hit cannot
//! hide that field.

use std::collections::{hash_map::DefaultHasher, VecDeque};
use std::hash::{Hash, Hasher};

use aftersight_capture::{AxSnapshot, LocatedText, NodeFrame, ScreenRect, MAX_LOCATED_NODES};

/// Deepest node the walk will enter. The root window is depth 0.
pub const MAX_DEPTH: u32 = 40;

/// Most nodes the walk will visit, including the window.
pub const MAX_NODES: usize = 5_000;

/// Most characters stored in `text_nodes`.
pub const MAX_CHARS: usize = 100_000;

/// `AXUIElementSetMessagingTimeout`. A hung app returns inside this.
pub const AX_MESSAGING_TIMEOUT_SECONDS: f32 = 0.25;

const ROLE_STATIC: &str = "AXStaticText";
const ROLE_FIELD: &str = "AXTextField";
const ROLE_AREA: &str = "AXTextArea";
const ROLE_WEB: &str = "AXWebArea";
const ROLE_CELL: &str = "AXCell";
const ROLE_BUTTON: &str = "AXButton";
const ROLE_SECURE: &str = "AXSecureTextField";

const SAFARI: &str = "com.apple.Safari";
const CHROME: &str = "com.google.Chrome";
const ARC: &str = "company.thebrowser.Browser";
const FIREFOX: &str = "org.mozilla.firefox";
const EDGE: &str = "com.microsoft.edgemac";

const CACHE_LIMIT: usize = 8;

/// Caps for one walk. Production uses the constants above.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WalkLimits {
    /// Inclusive maximum depth. Children of a node at this depth are not visited.
    pub depth: u32,
    /// Inclusive maximum number of visited nodes.
    pub nodes: usize,
    /// Inclusive maximum number of stored characters.
    pub chars: usize,
}

impl WalkLimits {
    /// The production caps: depth 40, 5,000 nodes, 100,000 characters.
    #[must_use]
    pub const fn production() -> Self {
        Self { depth: MAX_DEPTH, nodes: MAX_NODES, chars: MAX_CHARS }
    }
}

/// App and window identity for one walk.
pub struct WalkMeta<'a> {
    /// Bundle id. Private-window rules are selected from this.
    pub bundle_id: &'a str,
    /// Display name stored on the snapshot.
    pub app_name: &'a str,
    /// Process id. Combined with `window_token` as the cache key.
    pub pid: i32,
    /// Stable token for this window, such as `CFHash` of the element.
    pub window_token: u64,
    /// Caps. A test can lower them.
    pub limits: WalkLimits,
}

/// One accessibility node. `value` is not called for a secure field.
pub trait AxNode: Clone {
    /// `AXRole`.
    fn role(&self) -> &str;
    /// `AXSubrole`. Empty when the element has none.
    fn subrole(&self) -> &str;
    /// `AXFocused`.
    fn focused(&self) -> bool;
    /// `AXHidden`. A hidden node and its children are skipped.
    fn hidden(&self) -> bool;
    /// `AXTitle`. Empty when absent.
    fn title(&self) -> &str;
    /// `AXDescription`. Empty when absent.
    fn description(&self) -> &str;
    /// `AXIdentifier`. Empty when absent.
    fn identifier(&self) -> &str;
    /// `AXValue`. Callers skip this for secure fields.
    fn value(&self) -> &str;
    /// `AXURL` when the element exposes one.
    fn url(&self) -> Option<&str>;
    /// The element stopped answering before this read finished.
    fn failed(&self) -> bool;
    /// Number of `AXChildren`.
    fn child_count(&self) -> usize;
    /// Child `index`, if it is still available.
    fn child(&self, index: usize) -> Option<Self>;
    /// `AXPosition` and `AXSize`, in global points with a top-left origin.
    /// Read only for nodes whose text holds a scrubber hit (ADR 0028).
    fn frame(&self) -> Option<ScreenRect> {
        None
    }
}

/// Previous walks, keyed by process and window.
#[derive(Default)]
pub struct TreeCache {
    slots: VecDeque<CacheSlot>,
}

struct CacheSlot {
    pid: i32,
    window: u64,
    stamp: u64,
    snapshot: AxSnapshot,
}

impl TreeCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self { slots: VecDeque::new() }
    }

    fn find(&self, pid: i32, window: u64, stamp: u64) -> Option<AxSnapshot> {
        self.slots.iter().find_map(|slot| {
            (slot.pid == pid && slot.window == window && slot.stamp == stamp)
                .then(|| slot.snapshot.clone())
        })
    }

    fn insert(&mut self, pid: i32, window: u64, stamp: u64, snapshot: AxSnapshot) {
        self.slots.retain(|slot| !(slot.pid == pid && slot.window == window));
        if self.slots.len() >= CACHE_LIMIT {
            self.slots.pop_front();
        }
        self.slots.push_back(CacheSlot { pid, window, stamp, snapshot });
    }
}

struct Walked {
    text: Vec<String>,
    url: Option<String>,
    secure_focused: bool,
    private_window: bool,
    truncated: bool,
    stamp: u64,
    title: String,
}

/// Picks the text entries that hold a scrubber hit.
pub type HitPicker<'a> = &'a dyn Fn(&[String]) -> Vec<usize>;

/// Walk `window`. A matching cache entry skips the value walk.
#[cfg(test)]
pub fn capture_tree<N: AxNode>(
    window: &N,
    meta: &WalkMeta<'_>,
    expired: impl Fn() -> bool,
    cache: &mut TreeCache,
) -> AxSnapshot {
    capture_inner(window, meta, &expired, cache, None).snapshot
}

/// [`capture_tree`] plus the frames of text entries `hits` selects
/// (ADR 0028). `hits` gets the text entries and returns the indexes that hold
/// a scrubber hit.
///
/// At most [`MAX_LOCATED_NODES`] elements are asked for a frame, and none
/// after `expired` turns true. A hit entry without a frame stays unplaced; the
/// pipeline then stores that frame without its image. A walk with a hit is
/// never served from or stored in the cache: a window can move without
/// changing its tree.
pub fn capture_located<N: AxNode>(
    window: &N,
    meta: &WalkMeta<'_>,
    expired: impl Fn() -> bool,
    cache: &mut TreeCache,
    hits: HitPicker<'_>,
) -> LocatedText {
    capture_inner(window, meta, &expired, cache, Some(hits))
}

fn capture_inner<N: AxNode>(
    window: &N,
    meta: &WalkMeta<'_>,
    expired: &impl Fn() -> bool,
    cache: &mut TreeCache,
    hits: Option<HitPicker<'_>>,
) -> LocatedText {
    let unlocated = |snapshot| LocatedText { snapshot, frames: Vec::new() };
    let (probed, _) = walk(window.clone(), meta, expired, false);
    if !probed.truncated {
        if let Some(hit) = cache.find(meta.pid, meta.window_token, probed.stamp) {
            return unlocated(hit);
        }
    }
    if probed.secure_focused {
        let snapshot = snapshot_of(meta, &probed.title, Vec::new(), None, &probed);
        if !probed.truncated {
            cache.insert(meta.pid, meta.window_token, probed.stamp, snapshot.clone());
        }
        return unlocated(snapshot);
    }
    let (read, owners) = walk(window.clone(), meta, expired, true);
    let text = if read.secure_focused { Vec::new() } else { read.text.clone() };
    let url = if read.secure_focused { None } else { read.url.clone() };
    let snapshot = snapshot_of(meta, &read.title, text, url, &read);
    let hit_entries = match hits {
        Some(hits) if !snapshot.text_nodes.is_empty() => hits(&snapshot.text_nodes),
        _ => Vec::new(),
    };
    if hit_entries.is_empty() {
        if !read.truncated && !probed.truncated {
            cache.insert(meta.pid, meta.window_token, probed.stamp, snapshot.clone());
        }
        return unlocated(snapshot);
    }
    let frames = locate(&owners, &hit_entries, expired);
    LocatedText { snapshot, frames }
}

/// Reads the frame of each element that produced a hit entry, at most
/// [`MAX_LOCATED_NODES`] elements, stopping when `expired`.
fn locate<N: AxNode>(
    owners: &[Owner<N>],
    hit_entries: &[usize],
    expired: &impl Fn() -> bool,
) -> Vec<NodeFrame> {
    let mut frames = Vec::new();
    let mut asked = 0_usize;
    for owner in owners {
        let entries = owner.first..owner.first + owner.count;
        if !hit_entries.iter().any(|entry| entries.contains(entry)) {
            continue;
        }
        if asked >= MAX_LOCATED_NODES || expired() {
            break;
        }
        asked += 1;
        if let Some(rect) = owner.node.frame() {
            frames.extend(entries.map(|node| NodeFrame { node, rect }));
        }
    }
    frames
}

/// The element that produced `count` text entries starting at `first`.
struct Owner<N> {
    node: N,
    first: usize,
    count: usize,
}

fn snapshot_of(
    meta: &WalkMeta<'_>,
    title: &str,
    text: Vec<String>,
    url: Option<String>,
    walked: &Walked,
) -> AxSnapshot {
    AxSnapshot {
        bundle_id: meta.bundle_id.to_owned(),
        app_name: meta.app_name.to_owned(),
        window_title: (!title.is_empty()).then(|| title.to_owned()),
        url,
        text_nodes: text,
        contains_secure_field: walked.secure_focused,
        is_private_window: walked.private_window,
        truncated: walked.truncated,
    }
}

fn walk<N: AxNode>(
    window: N,
    meta: &WalkMeta<'_>,
    expired: &impl Fn() -> bool,
    read_values: bool,
) -> (Walked, Vec<Owner<N>>) {
    let mut owners = Vec::new();
    let mut walked = Walked {
        text: Vec::new(),
        url: None,
        secure_focused: false,
        private_window: false,
        truncated: false,
        stamp: 0,
        title: String::new(),
    };
    let mut queue = VecDeque::new();
    queue.push_back((window, 0_u32));
    let mut seen = 0_usize;
    while let Some((node, depth)) = queue.pop_front() {
        if expired() {
            walked.truncated = true;
            break;
        }
        if seen >= meta.limits.nodes {
            walked.truncated = true;
            break;
        }
        seen += 1;
        if node.failed() {
            walked.truncated = true;
            break;
        }
        if depth == 0 {
            node.title().clone_into(&mut walked.title);
        }
        if node.hidden() {
            continue;
        }
        let secure = is_secure(node.role(), node.subrole());
        walked.stamp =
            mix(walked.stamp, node.child_count(), node.title(), secure && node.focused());
        if secure && node.focused() {
            walked.secure_focused = true;
        }
        if private_signal(meta.bundle_id, node.title(), node.description(), depth) {
            walked.private_window = true;
        }
        if secure {
            continue;
        }
        if read_values {
            consider_url(&mut walked, &node);
            let first = walked.text.len();
            collect_text(&mut walked, &node, meta.limits.chars);
            let count = walked.text.len() - first;
            if count > 0 {
                owners.push(Owner { node: node.clone(), first, count });
            }
        }
        if walked.text.iter().map(|item| item.chars().count()).sum::<usize>() >= meta.limits.chars
            && read_values
        {
            walked.truncated = true;
            break;
        }
        if depth >= meta.limits.depth {
            if node.child_count() > 0 {
                walked.truncated = true;
            }
            continue;
        }
        let room = meta.limits.nodes.saturating_sub(seen.saturating_add(queue.len()));
        if node.child_count() > room {
            walked.truncated = true;
        }
        for index in 0..node.child_count().min(room) {
            if let Some(child) = node.child(index) {
                queue.push_back((child, depth.saturating_add(1)));
            }
        }
    }
    (walked, owners)
}

fn consider_url<N: AxNode>(walked: &mut Walked, node: &N) {
    if node.role() == ROLE_WEB {
        if let Some(url) = node.url().filter(|url| is_url(url)) {
            walked.url = Some(url.to_owned());
            return;
        }
    }
    if walked.url.is_some() || !is_address_bar(node.description(), node.identifier()) {
        return;
    }
    let value = node.value();
    if is_url(value) {
        walked.url = Some(value.trim().to_owned());
    }
}

fn collect_text<N: AxNode>(walked: &mut Walked, node: &N, max_chars: usize) {
    if !text_role(node.role()) {
        return;
    }
    if node.role() == ROLE_BUTTON {
        push_text(&mut walked.text, &mut walked.truncated, node.title(), max_chars);
        return;
    }
    let mut parts = Vec::new();
    if node.role() != ROLE_WEB {
        parts.push(node.value());
    }
    parts.push(node.title());
    parts.push(node.description());
    let mut previous = "";
    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() || trimmed == previous {
            continue;
        }
        previous = trimmed;
        push_text(&mut walked.text, &mut walked.truncated, trimmed, max_chars);
    }
}

fn push_text(text: &mut Vec<String>, truncated: &mut bool, value: &str, max_chars: usize) {
    if value.is_empty() {
        return;
    }
    let used: usize = text.iter().map(|item| item.chars().count()).sum();
    if used >= max_chars {
        *truncated = true;
        return;
    }
    let count = value.chars().count();
    if used.saturating_add(count) > max_chars {
        let keep = max_chars - used;
        let end = value.char_indices().nth(keep).map_or(value.len(), |(index, _)| index);
        text.push(value[..end].to_owned());
        *truncated = true;
        return;
    }
    text.push(value.to_owned());
}

fn text_role(role: &str) -> bool {
    matches!(role, ROLE_STATIC | ROLE_FIELD | ROLE_AREA | ROLE_WEB | ROLE_CELL | ROLE_BUTTON)
}

pub(crate) fn is_secure(role: &str, subrole: &str) -> bool {
    role == ROLE_SECURE || subrole == ROLE_SECURE
}

fn mix(stamp: u64, child_count: usize, title: &str, focused_secure: bool) -> u64 {
    let mut hasher = DefaultHasher::new();
    stamp.hash(&mut hasher);
    child_count.hash(&mut hasher);
    title.hash(&mut hasher);
    focused_secure.hash(&mut hasher);
    hasher.finish()
}

/// True when this browser window should be treated as private or incognito.
#[must_use]
pub fn private_signal(bundle: &str, title: &str, description: &str, depth: u32) -> bool {
    if depth == 0 && (window_private(bundle, title) || window_private(bundle, description)) {
        return true;
    }
    depth <= 1 && (exact_badge(bundle, title) || exact_badge(bundle, description))
}

fn window_private(bundle: &str, text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if matches!(bundle, SAFARI | FIREFOX) && lower.contains("private browsing") {
        return true;
    }
    if bundle == SAFARI && (has_suffix(&lower, "private") || lower.contains("(private)")) {
        return true;
    }
    if matches!(bundle, CHROME | ARC) && incognito_marker(&lower, "incognito") {
        return true;
    }
    if bundle == EDGE && incognito_marker(&lower, "inprivate") {
        return true;
    }
    false
}

fn has_suffix(lower: &str, word: &str) -> bool {
    lower.contains(&format!(" — {word}"))
        || lower.contains(&format!(" – {word}"))
        || lower.contains(&format!(" - {word}"))
}

fn incognito_marker(lower: &str, word: &str) -> bool {
    lower.contains(&format!("({word})")) || has_suffix(lower, word)
}

fn exact_badge(bundle: &str, text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("Private Browsing") {
        return matches!(bundle, SAFARI | FIREFOX);
    }
    if trimmed.eq_ignore_ascii_case("Incognito") {
        return matches!(bundle, CHROME | ARC);
    }
    trimmed.eq_ignore_ascii_case("InPrivate") && bundle == EDGE
}

fn is_address_bar(description: &str, identifier: &str) -> bool {
    const DESCRIPTIONS: &[&str] =
        &["address and search", "address bar", "url bar", "enter address", "location bar"];
    const IDENTIFIERS: &[&str] = &["urlbar-input", "urlbar", "address_field"];
    let description = description.to_ascii_lowercase();
    let identifier = identifier.to_ascii_lowercase();
    DESCRIPTIONS.iter().any(|marker| description.contains(marker))
        || IDENTIFIERS.iter().any(|marker| identifier.contains(marker))
}

fn is_url(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return false;
    }
    if value.contains("://") || value.starts_with("about:") {
        return true;
    }
    let host = value.split('/').next().unwrap_or(value);
    host.contains('.')
        && host.chars().any(|c| c.is_ascii_alphabetic())
        && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::{
        capture_located, capture_tree, is_secure, private_signal, TreeCache, WalkLimits, WalkMeta,
        ARC, CHROME, EDGE, FIREFOX, MAX_CHARS, MAX_DEPTH, MAX_NODES, ROLE_BUTTON, ROLE_CELL,
        ROLE_FIELD, ROLE_SECURE, ROLE_STATIC, SAFARI,
    };

    #[derive(Clone)]
    struct Node {
        tree: Rc<Vec<Raw>>,
        index: usize,
    }

    struct Raw {
        role: &'static str,
        subrole: &'static str,
        title: &'static str,
        description: &'static str,
        identifier: &'static str,
        value: &'static str,
        url: Option<&'static str>,
        focused: bool,
        hidden: bool,
        failed: bool,
        value_reads: Option<Rc<Cell<u32>>>,
        frame: Option<aftersight_capture::ScreenRect>,
        frame_reads: Option<Rc<Cell<u32>>>,
        children: Vec<usize>,
    }

    impl Node {
        fn raw(&self) -> &Raw {
            &self.tree[self.index]
        }
    }

    impl super::AxNode for Node {
        fn role(&self) -> &str {
            self.raw().role
        }
        fn subrole(&self) -> &str {
            self.raw().subrole
        }
        fn focused(&self) -> bool {
            self.raw().focused
        }
        fn hidden(&self) -> bool {
            self.raw().hidden
        }
        fn title(&self) -> &str {
            self.raw().title
        }
        fn description(&self) -> &str {
            self.raw().description
        }
        fn identifier(&self) -> &str {
            self.raw().identifier
        }
        fn value(&self) -> &str {
            if let Some(reads) = &self.raw().value_reads {
                reads.set(reads.get().saturating_add(1));
            }
            self.raw().value
        }
        fn url(&self) -> Option<&str> {
            self.raw().url
        }
        fn failed(&self) -> bool {
            self.raw().failed
        }
        fn child_count(&self) -> usize {
            self.raw().children.len()
        }
        fn child(&self, index: usize) -> Option<Self> {
            self.raw()
                .children
                .get(index)
                .map(|child| Self { tree: Rc::clone(&self.tree), index: *child })
        }
        fn frame(&self) -> Option<aftersight_capture::ScreenRect> {
            if let Some(reads) = &self.raw().frame_reads {
                reads.set(reads.get().saturating_add(1));
            }
            self.raw().frame
        }
    }

    fn raw(role: &'static str) -> Raw {
        Raw {
            role,
            subrole: "",
            title: "",
            description: "",
            identifier: "",
            value: "",
            url: None,
            focused: false,
            hidden: false,
            failed: false,
            value_reads: None,
            frame: None,
            frame_reads: None,
            children: Vec::new(),
        }
    }

    fn meta(bundle: &str, limits: WalkLimits) -> WalkMeta<'_> {
        WalkMeta { bundle_id: bundle, app_name: "App", pid: 7, window_token: 11, limits }
    }

    fn run(nodes: Vec<Raw>, bundle: &str, limits: WalkLimits) -> aftersight_capture::AxSnapshot {
        let tree = Rc::new(nodes);
        let root = Node { tree, index: 0 };
        capture_tree(&root, &meta(bundle, limits), || false, &mut TreeCache::new())
    }

    #[test]
    fn production_caps_match_the_budget() {
        let limits = WalkLimits::production();
        assert_eq!(limits.depth, MAX_DEPTH);
        assert_eq!(limits.nodes, MAX_NODES);
        assert_eq!(limits.chars, MAX_CHARS);
        assert_eq!(MAX_DEPTH, 40);
        assert_eq!(MAX_NODES, 5_000);
        assert_eq!(MAX_CHARS, 100_000);
    }

    fn at(x: f64) -> aftersight_capture::ScreenRect {
        aftersight_capture::ScreenRect { x, y: 10.0, width: 30.0, height: 12.0 }
    }

    const KEY: &str = concat!("sk", "_live_", "Q8wFakeAsRedactTest2026x");

    /// A window of `texts.len()` static texts, each with a frame at x = index.
    fn located_tree(texts: &[&'static str], reads: &Rc<Cell<u32>>) -> Vec<Raw> {
        let mut window = raw("AXWindow");
        window.children = (1..=texts.len()).collect();
        let mut nodes = vec![window];
        for (index, text) in texts.iter().enumerate() {
            let mut label = raw(ROLE_STATIC);
            label.value = text;
            label.frame = Some(at(f64::from(u32::try_from(index).expect("index"))));
            label.frame_reads = Some(Rc::clone(reads));
            nodes.push(label);
        }
        nodes
    }

    fn hits(nodes: &[String]) -> Vec<usize> {
        aftersight_capture::hit_nodes(nodes, aftersight_config::ScrubLevel::Standard)
    }

    #[test]
    fn frames_are_read_only_for_hit_nodes() {
        let reads = Rc::new(Cell::new(0));
        let tree = Rc::new(located_tree(&["Invoices", KEY, "Total"], &reads));
        let root = Node { tree, index: 0 };
        let meta = meta("com.example.Notes", WalkLimits::production());
        let mut cache = TreeCache::new();
        let located = capture_located(&root, &meta, || false, &mut cache, &hits);
        assert_eq!(located.snapshot.text_nodes.len(), 3);
        assert_eq!(located.frames.len(), 1);
        assert_eq!(located.frames[0].node, 1);
        assert_eq!(located.frames[0].rect, at(1.0));
        assert_eq!(reads.get(), 1, "only the hit element is asked for a frame");
        // A walk with a hit is not cached: the window may move without
        // changing its tree, so the next walk reads the frame again.
        let again = capture_located(&root, &meta, || false, &mut cache, &hits);
        assert_eq!(again.frames.len(), 1);
        assert_eq!(reads.get(), 2);
        // A clean walk reads no frame.
        let clean = Rc::new(located_tree(&["Invoices", "Total"], &reads));
        let located = capture_located(
            &Node { tree: clean, index: 0 },
            &meta,
            || false,
            &mut TreeCache::new(),
            &hits,
        );
        assert_eq!(located.frames.len(), 0);
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn frame_reads_stop_at_the_cap_and_the_deadline() {
        let reads = Rc::new(Cell::new(0));
        let texts: Vec<&'static str> = vec![KEY; aftersight_capture::MAX_LOCATED_NODES + 5];
        let tree = Rc::new(located_tree(&texts, &reads));
        let root = Node { tree, index: 0 };
        let meta = meta("com.example.Notes", WalkLimits::production());
        let located = capture_located(&root, &meta, || false, &mut TreeCache::new(), &hits);
        assert_eq!(located.frames.len(), aftersight_capture::MAX_LOCATED_NODES);
        assert_eq!(reads.get(), u32::try_from(aftersight_capture::MAX_LOCATED_NODES).expect("cap"));
        // The deadline passes ten frame reads after the two walks (one check
        // per visited node each): the rest stay unplaced, and the pipeline
        // then drops the image.
        let calls = Cell::new(0_usize);
        let walks = 2 * (texts.len() + 1);
        let expired = || {
            calls.set(calls.get() + 1);
            calls.get() > walks + 10
        };
        let before = reads.get();
        let late = capture_located(&root, &meta, expired, &mut TreeCache::new(), &hits);
        assert_eq!(late.frames.len(), 10);
        assert_eq!(reads.get() - before, 10);
    }

    #[test]
    fn collects_text_roles_and_skips_the_rest() {
        let reads = Rc::new(Cell::new(0));
        let mut secure = raw(ROLE_SECURE);
        secure.value = "hunter2";
        secure.value_reads = Some(Rc::clone(&reads));
        let mut field = raw(ROLE_FIELD);
        field.value = "typed";
        field.title = "name";
        let mut button = raw(ROLE_BUTTON);
        button.title = "Save";
        button.value = "1";
        let mut hidden = raw(ROLE_STATIC);
        hidden.value = "hidden-text";
        hidden.hidden = true;
        let mut page = raw(ROLE_STATIC);
        page.value = "page";
        let mut web = raw("AXWebArea");
        web.children = vec![6];
        let mut window = raw("AXWindow");
        window.title = "Notes";
        window.children = vec![1, 2, 3, 4, 5, 7, 8, 9, 10, 11];
        let mut group = raw("AXGroup");
        group.title = "group-title";
        let mut label = raw(ROLE_STATIC);
        label.value = "label";
        let mut area = raw("AXTextArea");
        area.value = "body";
        let mut cell = raw(ROLE_CELL);
        cell.value = "row";
        let mut image = raw("AXImage");
        image.description = "pic";
        let snapshot = run(
            vec![window, group, label, field, area, button, page, web, secure, hidden, cell, image],
            "com.example.Notes",
            WalkLimits::production(),
        );
        assert_eq!(
            snapshot.text_nodes,
            vec!["label", "typed", "name", "body", "Save", "row", "page"]
        );
        assert!(!snapshot.contains_secure_field);
        assert_eq!(reads.get(), 0);
        assert_eq!(snapshot.window_title.as_deref(), Some("Notes"));
        assert!(!snapshot.truncated);
    }

    #[test]
    fn subrole_secure_is_never_read() {
        assert!(is_secure(ROLE_FIELD, ROLE_SECURE));
        let reads = Rc::new(Cell::new(0));
        let mut field = raw(ROLE_FIELD);
        field.subrole = ROLE_SECURE;
        field.value = "secret";
        field.focused = true;
        field.value_reads = Some(Rc::clone(&reads));
        let mut window = raw("AXWindow");
        window.children = vec![1];
        let mut sibling = raw(ROLE_STATIC);
        sibling.value = "username";
        window.children = vec![1, 2];
        let snapshot =
            run(vec![window, field, sibling], "com.example.App", WalkLimits::production());
        assert!(snapshot.contains_secure_field);
        assert_eq!(snapshot.text_nodes, Vec::<String>::new());
        assert_eq!(reads.get(), 0);
    }

    #[test]
    fn depth_node_and_char_limits_truncate() {
        let mut deep = raw(ROLE_STATIC);
        deep.value = "deep";
        let mut group = raw("AXGroup");
        group.children = vec![2];
        let mut window = raw("AXWindow");
        window.children = vec![1];
        let limits = WalkLimits { depth: 1, nodes: 50, chars: 100 };
        let snapshot = run(vec![window, group, deep], "com.example.App", limits);
        assert!(snapshot.truncated);
        assert_eq!(snapshot.text_nodes, Vec::<String>::new());

        let mut window = raw("AXWindow");
        window.children = vec![1, 2, 3];
        let mut a = raw(ROLE_STATIC);
        a.value = "a";
        let mut b = raw(ROLE_STATIC);
        b.value = "b";
        let mut c = raw(ROLE_STATIC);
        c.value = "c";
        let limits = WalkLimits { depth: 5, nodes: 2, chars: 100 };
        let snapshot = run(vec![window, a, b, c], "com.example.App", limits);
        assert!(snapshot.truncated);
        assert_eq!(snapshot.text_nodes, vec!["a"]);

        let mut window = raw("AXWindow");
        window.children = vec![1];
        let mut wide = raw(ROLE_STATIC);
        wide.value = "abcdef";
        let limits = WalkLimits { depth: 5, nodes: 10, chars: 4 };
        let snapshot = run(vec![window, wide], "com.example.App", limits);
        assert!(snapshot.truncated);
        assert_eq!(snapshot.text_nodes, vec!["abcd"]);
    }

    #[test]
    fn a_passed_deadline_marks_the_walk_truncated() {
        let mut label = raw(ROLE_STATIC);
        label.value = "late";
        let mut window = raw("AXWindow");
        window.children = vec![1];
        let tree = Rc::new(vec![window, label]);
        let root = Node { tree, index: 0 };
        let snapshot = capture_tree(
            &root,
            &meta("com.example.App", WalkLimits::production()),
            || true,
            &mut TreeCache::new(),
        );
        assert!(snapshot.truncated);
        assert_eq!(snapshot.text_nodes, Vec::<String>::new());
    }

    #[test]
    fn browser_urls_prefer_the_web_area() {
        let mut address = raw(ROLE_FIELD);
        address.description = "Address and search bar";
        address.value = "https://typed.example/bar";
        let mut web = raw("AXWebArea");
        web.url = Some("https://example.com/a");
        let mut window = raw("AXWindow");
        window.children = vec![1, 2];
        let snapshot = run(vec![window, address, web], CHROME, WalkLimits::production());
        assert_eq!(snapshot.url.as_deref(), Some("https://example.com/a"));

        let mut address = raw(ROLE_FIELD);
        address.identifier = "urlbar-input";
        address.value = "example.com/path";
        let mut window = raw("AXWindow");
        window.children = vec![1];
        let snapshot = run(vec![window, address], FIREFOX, WalkLimits::production());
        assert_eq!(snapshot.url.as_deref(), Some("example.com/path"));
    }

    #[test]
    fn private_markers_are_per_browser() {
        assert!(private_signal(SAFARI, "Inbox — Private", "", 0));
        assert!(private_signal(SAFARI, "Private Browsing", "", 1));
        assert!(!private_signal(SAFARI, "My Private Notes", "", 0));
        assert!(private_signal(CHROME, "New Tab - Google Chrome (Incognito)", "", 0));
        assert!(private_signal(ARC, "", "Incognito", 1));
        assert!(!private_signal(CHROME, "Incognito - Google Chrome", "", 0));
        assert!(private_signal(EDGE, "New tab (InPrivate)", "", 0));
        assert!(private_signal(FIREFOX, "Mozilla Firefox Private Browsing", "", 0));
        assert!(!private_signal("com.example.Notes", "Inbox — Private", "", 0));

        let mut window = raw("AXWindow");
        window.title = "Mail — Private";
        let snapshot = run(vec![window], SAFARI, WalkLimits::production());
        assert!(snapshot.is_private_window);
    }

    #[test]
    fn an_unchanged_tree_does_not_read_values_again() {
        let reads = Rc::new(Cell::new(0));
        let mut label = raw(ROLE_STATIC);
        label.value = "same";
        label.value_reads = Some(Rc::clone(&reads));
        let mut window = raw("AXWindow");
        window.title = "Notes";
        window.children = vec![1];
        let tree = Rc::new(vec![window, label]);
        let root = Node { tree, index: 0 };
        let mut cache = TreeCache::new();
        let limits = WalkLimits::production();
        let first = capture_tree(&root, &meta("com.example.Notes", limits), || false, &mut cache);
        let after_first = reads.get();
        let second = capture_tree(&root, &meta("com.example.Notes", limits), || false, &mut cache);
        assert_eq!(first.text_nodes, vec!["same"]);
        assert_eq!(second.text_nodes, vec!["same"]);
        assert_eq!(reads.get(), after_first);
        assert!(after_first >= 1);
    }
}
