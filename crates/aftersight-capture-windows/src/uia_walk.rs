//! UI Automation walk, independent of the Windows calls (the `win::uia`
//! module supplies the nodes from one `CacheRequest`).
//!
//! - Breadth-first from the foreground window. Stops at [`MAX_DEPTH`],
//!   [`MAX_NODES`], [`MAX_CHARS`] or the deadline, and then sets `truncated`
//!   (the same caps as the macOS walk).
//! - **An element with `IsPassword` is never asked for its value.** Its Name
//!   (the label, such as "Password") may be read; its Value never is. A
//!   focused password element sets `secure_focused`, and the result then
//!   holds no text and no URL: the gate drops the frame before any pixels.
//! - Text comes from the Name of text-like elements and the Value of
//!   editable ones (Edit, ComboBox, Document), skipping offscreen elements.
//! - A known browser's address bar (from `data/browsers.json`) gives the URL
//!   and is not added to the text.
//! - Private windows: a title marker on the window title or the window
//!   element's Name, or an element outside any Document, within the badge
//!   depth, whose Name is exactly a private badge.
//! - Boxes come from the cached `BoundingRectangle` (physical pixels under
//!   per-monitor DPI awareness v2), so locating a hit costs no extra call.

use std::collections::VecDeque;

use crate::browsers;
use crate::model::Rect;

/// Deepest node the walk enters. The window is depth 0.
pub const MAX_DEPTH: u32 = 40;
/// Most nodes visited, including the window.
pub const MAX_NODES: usize = 5_000;
/// Most characters stored.
pub const MAX_CHARS: usize = 100_000;
/// Most elements whose box is returned for scrubber hits (as
/// `aftersight_capture::MAX_LOCATED_NODES`).
pub const MAX_LOCATED: usize = 200;

/// UIA control type ids (`UIA_*ControlTypeId`).
pub mod ids {
    /// Button.
    pub const BUTTON: i32 = 50000;
    /// ComboBox.
    pub const COMBO_BOX: i32 = 50003;
    /// Edit.
    pub const EDIT: i32 = 50004;
    /// Hyperlink.
    pub const HYPERLINK: i32 = 50005;
    /// ListItem.
    pub const LIST_ITEM: i32 = 50007;
    /// MenuItem.
    pub const MENU_ITEM: i32 = 50011;
    /// TabItem.
    pub const TAB_ITEM: i32 = 50019;
    /// Text.
    pub const TEXT: i32 = 50020;
    /// TreeItem.
    pub const TREE_ITEM: i32 = 50024;
    /// DataItem.
    pub const DATA_ITEM: i32 = 50029;
    /// Document.
    pub const DOCUMENT: i32 = 50030;
    /// Window.
    pub const WINDOW: i32 = 50032;
    /// Pane.
    pub const PANE: i32 = 50033;
    /// HeaderItem.
    pub const HEADER_ITEM: i32 = 50035;
}

/// The id of a control type named in the data file.
#[must_use]
pub fn control_type(name: &str) -> Option<i32> {
    Some(match name {
        "Button" => ids::BUTTON,
        "ComboBox" => ids::COMBO_BOX,
        "Edit" => ids::EDIT,
        "Hyperlink" => ids::HYPERLINK,
        "ListItem" => ids::LIST_ITEM,
        "MenuItem" => ids::MENU_ITEM,
        "TabItem" => ids::TAB_ITEM,
        "Text" => ids::TEXT,
        "TreeItem" => ids::TREE_ITEM,
        "DataItem" => ids::DATA_ITEM,
        "Document" => ids::DOCUMENT,
        "Window" => ids::WINDOW,
        "Pane" => ids::PANE,
        "HeaderItem" => ids::HEADER_ITEM,
        _ => return None,
    })
}

/// Caps for one walk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WalkLimits {
    /// Children of a node at this depth are not visited.
    pub depth: u32,
    /// Most nodes visited.
    pub nodes: usize,
    /// Most characters stored.
    pub chars: usize,
}

impl WalkLimits {
    /// Depth 40, 5,000 nodes, 100,000 characters.
    #[must_use]
    pub const fn production() -> Self {
        Self { depth: MAX_DEPTH, nodes: MAX_NODES, chars: MAX_CHARS }
    }
}

/// One UI Automation element. Every method but [`value`](Self::value)
/// reads the cache filled by one `CacheRequest`.
pub trait UiaNode: Clone {
    /// `ControlType`.
    fn control_type(&self) -> i32;
    /// `Name`. Empty when absent.
    fn name(&self) -> String;
    /// `AutomationId`. Empty when absent.
    fn automation_id(&self) -> String;
    /// `IsPassword`.
    fn is_password(&self) -> bool;
    /// `HasKeyboardFocus`.
    fn has_focus(&self) -> bool;
    /// `IsOffscreen`.
    fn offscreen(&self) -> bool;
    /// `BoundingRectangle`, physical pixels. `None` when empty.
    fn rect(&self) -> Option<Rect>;
    /// Cached children.
    fn children(&self) -> Vec<Self>;
    /// `ValuePattern.CurrentValue`, a live call. **The walk never calls this
    /// on an element whose `is_password` is true.**
    fn value(&self) -> Option<String>;
}

/// The window being walked.
#[derive(Clone, Debug)]
pub struct WalkMeta<'a> {
    /// Lowercase image name; selects the browser rules.
    pub app_id: &'a str,
    /// `GetWindowText` of the foreground window.
    pub title: &'a str,
    /// The browser's product major version, when known.
    pub browser_major: Option<u32>,
    /// Caps.
    pub limits: WalkLimits,
}

/// Picks the text entries holding a scrubber hit.
pub type HitPicker<'a> = &'a dyn Fn(&[String]) -> Vec<usize>;

/// What one walk read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Walked {
    /// Text entries, in walk order. Empty when `secure_focused`.
    pub text_nodes: Vec<String>,
    /// The address bar's value. `None` when `secure_focused`.
    pub url: Option<String>,
    /// A password element has keyboard focus.
    pub secure_focused: bool,
    /// A private-window marker or badge matched.
    pub private_window: bool,
    /// A cap or the deadline stopped the walk.
    pub truncated: bool,
    /// `(text entry, box)` for entries a hit picker chose.
    pub frames: Vec<(usize, Rect)>,
}

/// Walks `root`. `hits` picks entries whose boxes are returned.
pub fn walk<N: UiaNode>(
    root: &N,
    meta: &WalkMeta<'_>,
    expired: impl Fn() -> bool,
    hits: Option<HitPicker<'_>>,
) -> Walked {
    let browser = browsers::browser(meta.app_id);
    let badge_depth = browsers::badge_depth();
    let mut out = Walked {
        private_window: browser.is_some_and(|rules| {
            rules.private_title(meta.title) || rules.private_title(&root.name())
        }),
        ..Walked::default()
    };
    let mut chars = 0_usize;
    let mut seen = 0_usize;
    // (text entry index, box) for every entry, to answer `hits`.
    let mut owners: Vec<Option<Rect>> = Vec::new();
    let mut queue: VecDeque<(N, u32, bool)> = VecDeque::new();
    queue.push_back((root.clone(), 0, false));
    while let Some((node, depth, in_document)) = queue.pop_front() {
        if expired() || seen >= meta.limits.nodes {
            out.truncated = true;
            break;
        }
        seen += 1;
        let kind = node.control_type();
        let password = node.is_password();
        if password && node.has_focus() {
            out.secure_focused = true;
        }
        let name = node.name();
        if let Some(rules) = browser {
            if !in_document && depth <= badge_depth && rules.private_badge(&name) {
                out.private_window = true;
            }
        }
        let address_bar = !password
            && browser.is_some_and(|rules| {
                rules.is_address_bar(meta.browser_major, kind, &node.automation_id(), &name)
            });
        if address_bar {
            if out.url.is_none() {
                out.url = node.value().filter(|value| !value.is_empty());
            }
        } else if chars >= meta.limits.chars {
            out.truncated = true;
        } else if !node.offscreen() {
            let text = if password {
                None
            } else if takes_value(kind) {
                node.value()
            } else if takes_name(kind) {
                Some(name)
            } else {
                None
            };
            if let Some(full) = text.map(|text| text.trim().to_owned()).filter(|t| !t.is_empty()) {
                let text = clip(&full, meta.limits.chars - chars);
                let clipped = text.len() < full.len();
                if !text.is_empty() && out.text_nodes.last() != Some(&text) {
                    chars += text.len();
                    out.text_nodes.push(text);
                    owners.push(node.rect());
                }
                if clipped {
                    // The budget is spent: nothing after a clipped entry.
                    out.truncated = true;
                    chars = meta.limits.chars;
                }
            }
        }
        if depth < meta.limits.depth {
            let inside = in_document || kind == ids::DOCUMENT;
            for child in node.children() {
                queue.push_back((child, depth + 1, inside));
            }
        } else if !node.children().is_empty() {
            out.truncated = true;
        }
    }
    if out.secure_focused {
        out.text_nodes.clear();
        out.url = None;
        return out;
    }
    if let Some(hits) = hits {
        if !out.text_nodes.is_empty() {
            let mut located = 0_usize;
            for entry in hits(&out.text_nodes) {
                if located >= MAX_LOCATED || expired() {
                    break;
                }
                if let Some(Some(rect)) = owners.get(entry) {
                    located += 1;
                    out.frames.push((entry, *rect));
                }
            }
        }
    }
    out
}

/// Editable controls whose Value is their text.
const fn takes_value(kind: i32) -> bool {
    matches!(kind, ids::EDIT | ids::COMBO_BOX | ids::DOCUMENT)
}

/// Controls whose Name is visible text.
const fn takes_name(kind: i32) -> bool {
    matches!(
        kind,
        ids::TEXT
            | ids::HYPERLINK
            | ids::LIST_ITEM
            | ids::TREE_ITEM
            | ids::TAB_ITEM
            | ids::DATA_ITEM
            | ids::HEADER_ITEM
    )
}

/// The longest prefix of `text` with at most `room` bytes, on a char boundary.
fn clip(text: &str, room: usize) -> String {
    if text.len() <= room {
        return text.to_owned();
    }
    let mut end = room;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}
