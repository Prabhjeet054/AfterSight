//! AT-SPI2 walk, independent of D-Bus. The OS layer (`sys::atspi`) fetches
//! the focused frame's subtree breadth-first into an [`AxTree`] (concurrent
//! calls per level, one round trip per property would be too slow), then
//! [`walk`] turns it into text.
//!
//! - **The text of an accessible with role `PASSWORD_TEXT` is never
//!   fetched**: [`wants_text`] is false for it, and the fetcher asks only
//!   when `wants_text` is true. The walk also ignores any text such a node
//!   carries. Its name (the label) may be read. A focused password field
//!   sets `secure_focused`, and the result then holds no text and no URL:
//!   the gate drops the frame before any pixels.
//! - Caps: [`MAX_DEPTH`], [`MAX_NODES`], [`MAX_CHARS`] and the deadline, as
//!   on macOS and Windows; hitting one sets `truncated`.
//! - Text comes from the Text interface of text-like roles and the name of
//!   label-like ones, skipping nodes that are not `showing`.
//! - A known browser's address bar gives the URL and is not added to the
//!   text.
//! - Private windows: a title marker on the frame's name, or a node outside
//!   any document, within the badge depth, whose name is exactly a badge.
//! - Boxes are returned only when the OS layer says screen coordinates are
//!   reliable (X11). On Wayland toolkits do not know where their window is,
//!   so a scrubber hit gets no box and the pipeline withholds the image.

use crate::browsers;
use crate::model::{AppIdentity, Rect};

/// Deepest node the walk enters. The frame is depth 0.
pub const MAX_DEPTH: u32 = 40;
/// Most nodes fetched, including the frame.
pub const MAX_NODES: usize = 5_000;
/// Most characters stored.
pub const MAX_CHARS: usize = 100_000;
/// Most nodes whose box is returned for scrubber hits.
pub const MAX_LOCATED: usize = 200;

/// AT-SPI role numbers (`AtspiRole`, as the `atspi` crate's `Role`).
pub mod roles {
    /// ROLE_FRAME.
    pub const FRAME: u32 = 23;
    /// ROLE_HEADING.
    pub const HEADING: u32 = 83;
    /// ROLE_LABEL.
    pub const LABEL: u32 = 29;
    /// ROLE_LIST_ITEM.
    pub const LIST_ITEM: u32 = 32;
    /// ROLE_MENU_ITEM.
    pub const MENU_ITEM: u32 = 35;
    /// ROLE_PAGE_TAB.
    pub const PAGE_TAB: u32 = 37;
    /// ROLE_PASSWORD_TEXT. Its text is never read.
    pub const PASSWORD_TEXT: u32 = 40;
    /// ROLE_PUSH_BUTTON.
    pub const BUTTON: u32 = 43;
    /// ROLE_TABLE_CELL.
    pub const TABLE_CELL: u32 = 56;
    /// ROLE_COLUMN_HEADER.
    pub const COLUMN_HEADER: u32 = 10;
    /// ROLE_COMBO_BOX. Firefox's address bar (162) is one, with the URL as
    /// its text.
    pub const COMBO_BOX: u32 = 11;
    /// ROLE_TERMINAL.
    pub const TERMINAL: u32 = 60;
    /// ROLE_TEXT.
    pub const TEXT: u32 = 61;
    /// ROLE_WINDOW.
    pub const WINDOW: u32 = 69;
    /// ROLE_PARAGRAPH.
    pub const PARAGRAPH: u32 = 73;
    /// ROLE_APPLICATION.
    pub const APPLICATION: u32 = 75;
    /// ROLE_ENTRY.
    pub const ENTRY: u32 = 79;
    /// ROLE_CAPTION.
    pub const CAPTION: u32 = 81;
    /// ROLE_DOCUMENT_FRAME.
    pub const DOCUMENT_FRAME: u32 = 82;
    /// ROLE_SECTION.
    pub const SECTION: u32 = 85;
    /// ROLE_LINK.
    pub const LINK: u32 = 88;
    /// ROLE_TREE_ITEM.
    pub const TREE_ITEM: u32 = 91;
    /// ROLE_DOCUMENT_SPREADSHEET.
    pub const DOCUMENT_SPREADSHEET: u32 = 92;
    /// ROLE_DOCUMENT_PRESENTATION.
    pub const DOCUMENT_PRESENTATION: u32 = 93;
    /// ROLE_DOCUMENT_TEXT.
    pub const DOCUMENT_TEXT: u32 = 94;
    /// ROLE_DOCUMENT_WEB.
    pub const DOCUMENT_WEB: u32 = 95;
    /// ROLE_DOCUMENT_EMAIL.
    pub const DOCUMENT_EMAIL: u32 = 96;
    /// ROLE_BLOCK_QUOTE.
    pub const BLOCK_QUOTE: u32 = 105;
    /// ROLE_STATIC.
    pub const STATIC: u32 = 116;
}

/// A role named in the data file (lowercase, AT-SPI role names with `-`
/// or `_`).
#[must_use]
pub fn role_by_name(name: &str) -> Option<u32> {
    Some(match name.replace('_', "-").as_str() {
        "entry" => roles::ENTRY,
        "combo-box" => roles::COMBO_BOX,
        "text" => roles::TEXT,
        "password-text" => roles::PASSWORD_TEXT,
        "push-button" | "button" => roles::BUTTON,
        "label" => roles::LABEL,
        "link" => roles::LINK,
        "page-tab" => roles::PAGE_TAB,
        "frame" => roles::FRAME,
        "document-web" => roles::DOCUMENT_WEB,
        "static" => roles::STATIC,
        _ => return None,
    })
}

/// True for roles whose Text interface is their visible text. **False for
/// `PASSWORD_TEXT`**: the fetcher never asks such a node for text.
#[must_use]
pub const fn wants_text(role: u32) -> bool {
    matches!(
        role,
        roles::TEXT
            | roles::ENTRY
            | roles::COMBO_BOX
            | roles::PARAGRAPH
            | roles::HEADING
            | roles::LABEL
            | roles::LINK
            | roles::LIST_ITEM
            | roles::TABLE_CELL
            | roles::TREE_ITEM
            | roles::CAPTION
            | roles::BLOCK_QUOTE
            | roles::STATIC
            | roles::SECTION
            | roles::TERMINAL
            | roles::DOCUMENT_TEXT
    )
}

/// Roles whose name is visible text when they have no Text interface.
const fn takes_name(role: u32) -> bool {
    matches!(
        role,
        roles::LABEL
            | roles::LINK
            | roles::LIST_ITEM
            | roles::TREE_ITEM
            | roles::PAGE_TAB
            | roles::TABLE_CELL
            | roles::COLUMN_HEADER
            | roles::HEADING
            | roles::STATIC
    )
}

/// Roles that start a document: badges are not looked for inside one.
const fn is_document(role: u32) -> bool {
    matches!(
        role,
        roles::DOCUMENT_WEB
            | roles::DOCUMENT_FRAME
            | roles::DOCUMENT_TEXT
            | roles::DOCUMENT_EMAIL
            | roles::DOCUMENT_SPREADSHEET
            | roles::DOCUMENT_PRESENTATION
    )
}

/// Caps for one fetch and walk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WalkLimits {
    /// Children of a node at this depth are not fetched.
    pub depth: u32,
    /// Most nodes fetched.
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

/// One fetched accessible.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AxNode {
    /// AT-SPI role number.
    pub role: u32,
    /// Accessible name (for a password field: its label, never its text).
    pub name: String,
    /// `AccessibleId` (Firefox: the DOM id). Empty when absent.
    pub accessible_id: String,
    /// `STATE_FOCUSED`.
    pub focused: bool,
    /// `STATE_SHOWING`.
    pub showing: bool,
    /// Screen extents, only when the OS layer trusts them.
    pub rect: Option<Rect>,
    /// Text interface contents. Always `None` when `role` is
    /// `PASSWORD_TEXT` (never fetched) or `wants_text(role)` is false.
    pub text: Option<String>,
    /// Indices of fetched children.
    pub children: Vec<usize>,
    /// Depth below the frame.
    pub depth: u32,
}

/// A fetched subtree; `nodes[0]` is the frame.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AxTree {
    /// Nodes in breadth-first order.
    pub nodes: Vec<AxNode>,
    /// A cap or the deadline stopped the fetch.
    pub truncated: bool,
}

/// The window being walked.
#[derive(Clone, Debug)]
pub struct WalkMeta<'a> {
    /// The focused app; selects the browser rules.
    pub app: &'a AppIdentity,
    /// The frame's accessible name.
    pub title: &'a str,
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
    /// The address bar's text. `None` when `secure_focused`.
    pub url: Option<String>,
    /// A password field has focus.
    pub secure_focused: bool,
    /// A private-window marker or badge matched.
    pub private_window: bool,
    /// A cap or the deadline stopped the fetch or the walk.
    pub truncated: bool,
    /// `(text entry, box)` for entries a hit picker chose.
    pub frames: Vec<(usize, Rect)>,
}

/// Walks `tree`. `hits` picks entries whose boxes are returned.
#[must_use]
pub fn walk(tree: &AxTree, meta: &WalkMeta<'_>, hits: Option<HitPicker<'_>>) -> Walked {
    let browser = browsers::browser(meta.app);
    let badge_depth = browsers::badge_depth();
    let frame_name = tree.nodes.first().map_or("", |frame| frame.name.as_str());
    let mut out = Walked {
        truncated: tree.truncated,
        private_window: browser.is_some_and(|rules| {
            rules.private_title(meta.title) || rules.private_title(frame_name)
        }),
        ..Walked::default()
    };
    // Whether each node sits inside a document, by index (parents precede
    // children in breadth-first order).
    let mut in_document = vec![false; tree.nodes.len()];
    let mut chars = 0_usize;
    let mut owners: Vec<Option<Rect>> = Vec::new();
    let mut hidden_url: Option<String> = None;
    for (index, node) in tree.nodes.iter().enumerate() {
        let inside = in_document[index];
        for &child in &node.children {
            if let Some(slot) = in_document.get_mut(child) {
                *slot = inside || is_document(node.role);
            }
        }
        let password = node.role == roles::PASSWORD_TEXT;
        if password && node.focused {
            out.secure_focused = true;
        }
        if let Some(rules) = browser {
            if !inside && node.depth <= badge_depth && rules.private_badge(&node.name) {
                out.private_window = true;
            }
        }
        let address_bar = !password
            && browser.is_some_and(|rules| {
                rules.is_address_bar(node.role, &node.accessible_id, &node.name)
            });
        if address_bar {
            // The showing address bar is the current tab's; a hidden one
            // (a background tab's or a closed popup's) only if no other.
            let url =
                node.text.clone().map(|text| text.trim().to_owned()).filter(|t| !t.is_empty());
            if node.showing {
                if out.url.is_none() {
                    out.url = url;
                }
            } else if hidden_url.is_none() {
                hidden_url = url;
            }
            continue;
        }
        if password || !node.showing {
            continue;
        }
        if chars >= meta.limits.chars {
            out.truncated = true;
            continue;
        }
        let text = if wants_text(node.role) {
            node.text.clone().filter(|text| !clean(text).is_empty())
        } else {
            None
        }
        .or_else(|| takes_name(node.role).then(|| node.name.clone()));
        let Some(full) = text.map(|text| clean(&text)).filter(|text| !text.is_empty()) else {
            continue;
        };
        let text = clip(&full, meta.limits.chars - chars);
        let clipped = text.len() < full.len();
        if !text.is_empty() && out.text_nodes.last() != Some(&text) {
            chars += text.len();
            out.text_nodes.push(text);
            owners.push(node.rect);
        }
        if clipped {
            out.truncated = true;
            chars = meta.limits.chars;
        }
    }
    if out.url.is_none() {
        out.url = hidden_url;
    }
    if out.secure_focused {
        out.text_nodes.clear();
        out.url = None;
        return out;
    }
    if let Some(hits) = hits {
        if !out.text_nodes.is_empty() {
            for entry in hits(&out.text_nodes) {
                if out.frames.len() >= MAX_LOCATED {
                    break;
                }
                if let Some(Some(rect)) = owners.get(entry) {
                    out.frames.push((entry, *rect));
                }
            }
        }
    }
    out
}

/// Trims, and drops U+FFFC (the embedded-object character AT-SPI puts in a
/// container's text where each child sits).
fn clean(text: &str) -> String {
    text.replace('\u{fffc}', " ").split_whitespace().collect::<Vec<_>>().join(" ")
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

#[cfg(test)]
mod tests {
    use super::{roles, walk, wants_text, AxNode, AxTree, WalkLimits, WalkMeta};
    use crate::model::{AppIdentity, Rect};

    fn node(role: u32, name: &str, text: Option<&str>, depth: u32) -> AxNode {
        AxNode {
            role,
            name: name.to_owned(),
            showing: true,
            text: text.map(str::to_owned),
            depth,
            rect: Some(Rect::at(10, 10, 100, 20)),
            ..AxNode::default()
        }
    }

    fn tree(mut nodes: Vec<AxNode>) -> AxTree {
        // A flat tree: everything is a child of the frame.
        let children = (1..nodes.len()).collect();
        nodes[0].children = children;
        AxTree { nodes, truncated: false }
    }

    fn app(id: &str) -> AppIdentity {
        AppIdentity::new(1, [id.to_owned()], String::new())
    }

    fn meta<'a>(app: &'a AppIdentity, title: &'a str) -> WalkMeta<'a> {
        WalkMeta { app, title, limits: WalkLimits::production() }
    }

    #[test]
    fn password_text_is_never_wanted_and_a_focused_one_empties_the_read() {
        assert!(!wants_text(roles::PASSWORD_TEXT));
        assert!(wants_text(roles::ENTRY) && wants_text(roles::PARAGRAPH));
        let gedit = app("org.gnome.texteditor");
        // Even if a broken fetcher put text on a password node, it is ignored.
        let mut password = node(roles::PASSWORD_TEXT, "Password", Some("hunter2-canary"), 1);
        let unfocused = walk(
            &tree(vec![
                node(roles::FRAME, "Login", None, 0),
                node(roles::LABEL, "User", None, 1),
                password.clone(),
            ]),
            &meta(&gedit, "Login"),
            None,
        );
        assert_eq!(unfocused.text_nodes, vec!["User"]);
        assert!(!unfocused.secure_focused);
        password.focused = true;
        let focused = walk(
            &tree(vec![
                node(roles::FRAME, "Login", None, 0),
                node(roles::LABEL, "User", None, 1),
                password,
            ]),
            &meta(&gedit, "Login"),
            None,
        );
        assert!(focused.secure_focused && focused.text_nodes.is_empty() && focused.url.is_none());
    }

    #[test]
    fn the_showing_address_bar_wins_over_a_hidden_one() {
        let firefox = app("firefox");
        let bar = |url: &str, showing: bool| {
            let mut bar =
                node(roles::COMBO_BOX, "Search with Google or enter address", Some(url), 2);
            bar.showing = showing;
            bar
        };
        let frame = || node(roles::FRAME, "Osprey — Mozilla Firefox", None, 0);
        let meta = meta(&firefox, "Osprey — Mozilla Firefox");
        let read = walk(
            &tree(vec![
                frame(),
                bar("https://background.example/", false),
                bar("file:///osprey.html", true),
            ]),
            &meta,
            None,
        );
        assert_eq!(read.url.as_deref(), Some("file:///osprey.html"));
        let only_hidden =
            walk(&tree(vec![frame(), bar("https://background.example/", false)]), &meta, None);
        assert_eq!(only_hidden.url.as_deref(), Some("https://background.example/"));
    }

    #[test]
    fn text_names_urls_and_hidden_nodes() {
        let firefox = app("firefox");
        let mut urlbar = node(roles::ENTRY, "Search", Some("https://example.org/"), 2);
        urlbar.accessible_id = "urlbar-input".to_owned();
        let mut hidden = node(roles::PARAGRAPH, "", Some("offscreen"), 3);
        hidden.showing = false;
        let read = walk(
            &tree(vec![
                node(roles::FRAME, "Example — Mozilla Firefox", None, 0),
                urlbar,
                node(roles::PARAGRAPH, "", Some("Hello\u{fffc} world "), 3),
                node(roles::PAGE_TAB, "Example", None, 2),
                node(roles::BUTTON, "Reload", None, 2),
                hidden,
            ]),
            &meta(&firefox, "Example — Mozilla Firefox"),
            None,
        );
        assert_eq!(read.url.as_deref(), Some("https://example.org/"));
        assert_eq!(read.text_nodes, vec!["Hello world", "Example"]);
        assert!(!read.private_window);
    }

    #[test]
    fn private_windows_by_title_or_badge_outside_documents() {
        let chrome = app("google-chrome");
        let titled = walk(
            &tree(vec![node(roles::FRAME, "", None, 0)]),
            &meta(&chrome, "New Tab - Google Chrome (Incognito)"),
            None,
        );
        assert!(titled.private_window);
        let mut document = node(roles::DOCUMENT_WEB, "", None, 1);
        document.children = vec![2];
        let in_page = AxTree {
            nodes: vec![
                AxNode { children: vec![1], ..node(roles::FRAME, "Tips", None, 0) },
                document,
                node(roles::LABEL, "Incognito", None, 2),
            ],
            truncated: false,
        };
        assert!(
            !walk(&in_page, &meta(&chrome, "Tips"), None).private_window,
            "a page saying Incognito"
        );
        let badge = walk(
            &tree(vec![
                node(roles::FRAME, "Tab", None, 0),
                node(roles::BUTTON, "Incognito", None, 2),
            ]),
            &meta(&chrome, "Tab"),
            None,
        );
        assert!(badge.private_window);
    }

    #[test]
    fn caps_truncate_and_hits_get_boxes_only_when_known() {
        let editor = app("org.gnome.texteditor");
        let mut no_box = node(roles::PARAGRAPH, "", Some("card 4111"), 1);
        no_box.rect = None;
        let read = walk(
            &tree(vec![
                node(roles::FRAME, "", None, 0),
                node(roles::PARAGRAPH, "", Some("secret one"), 1),
                no_box,
            ]),
            &meta(&editor, ""),
            Some(&|nodes: &[String]| (0..nodes.len()).collect()),
        );
        assert_eq!(
            read.frames,
            vec![(0, Rect::at(10, 10, 100, 20))],
            "the unboxed hit gets no box"
        );
        let long = "x".repeat(50);
        let capped = walk(
            &tree(vec![
                node(roles::FRAME, "", None, 0),
                node(roles::PARAGRAPH, "", Some(&long), 1),
                node(roles::PARAGRAPH, "", Some("after"), 1),
            ]),
            &WalkMeta {
                app: &editor,
                title: "",
                limits: WalkLimits { depth: 40, nodes: 100, chars: 20 },
            },
            None,
        );
        assert!(capped.truncated);
        assert_eq!(capped.text_nodes, vec!["x".repeat(20)]);
    }
}
