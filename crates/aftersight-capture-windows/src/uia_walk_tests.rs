//! Tests for the UI Automation walk over a fixture tree.

use std::cell::Cell;
use std::rc::Rc;

use crate::model::Rect;
use crate::uia_walk::{ids, walk, UiaNode, WalkLimits, WalkMeta};

/// A fixture element. `value()` on a password element panics: the walk
/// must never ask.
#[derive(Clone)]
struct Node(Rc<Data>);

struct Data {
    kind: i32,
    name: String,
    automation_id: String,
    value: Option<String>,
    password: bool,
    focus: bool,
    offscreen: bool,
    rect: Option<Rect>,
    children: Vec<Node>,
    value_reads: Rc<Cell<u32>>,
}

fn node(kind: i32, name: &str) -> Data {
    Data {
        kind,
        name: name.to_owned(),
        automation_id: String::new(),
        value: None,
        password: false,
        focus: false,
        offscreen: false,
        rect: None,
        children: Vec::new(),
        value_reads: Rc::new(Cell::new(0)),
    }
}

impl Data {
    fn value(mut self, value: &str) -> Self {
        self.value = Some(value.to_owned());
        self
    }
    fn id(mut self, id: &str) -> Self {
        self.automation_id = id.to_owned();
        self
    }
    fn password(mut self) -> Self {
        self.password = true;
        self
    }
    fn focused(mut self) -> Self {
        self.focus = true;
        self
    }
    fn offscreen(mut self) -> Self {
        self.offscreen = true;
        self
    }
    fn at(mut self, left: i32, top: i32) -> Self {
        self.rect = Some(Rect { left, top, right: left + 100, bottom: top + 20 });
        self
    }
    fn with(mut self, children: Vec<Node>) -> Self {
        self.children = children;
        self
    }
    fn done(self) -> Node {
        Node(Rc::new(self))
    }
}

impl UiaNode for Node {
    fn control_type(&self) -> i32 {
        self.0.kind
    }
    fn name(&self) -> String {
        self.0.name.clone()
    }
    fn automation_id(&self) -> String {
        self.0.automation_id.clone()
    }
    fn is_password(&self) -> bool {
        self.0.password
    }
    fn has_focus(&self) -> bool {
        self.0.focus
    }
    fn offscreen(&self) -> bool {
        self.0.offscreen
    }
    fn rect(&self) -> Option<Rect> {
        self.0.rect
    }
    fn children(&self) -> Vec<Self> {
        self.0.children.clone()
    }
    fn value(&self) -> Option<String> {
        assert!(!self.0.password, "the walk asked a password element for its value");
        self.0.value_reads.set(self.0.value_reads.get() + 1);
        self.0.value.clone()
    }
}

fn meta<'a>(app_id: &'a str, title: &'a str) -> WalkMeta<'a> {
    WalkMeta { app_id, title, browser_major: None, limits: WalkLimits::production() }
}

fn window(children: Vec<Node>) -> Node {
    node(ids::WINDOW, "Window").with(children).done()
}

#[test]
fn text_comes_from_names_and_editable_values_and_skips_offscreen() {
    let root = window(vec![
        node(ids::TEXT, "Hello").done(),
        node(ids::EDIT, "Label").value("typed text").done(),
        node(ids::TEXT, "scrolled away").offscreen().done(),
        node(ids::PANE, "a pane name is not text").done(),
        node(ids::TEXT, "Hello").done(),
    ]);
    let walked = walk(&root, &meta("notepad.exe", "Doc"), || false, None);
    assert_eq!(walked.text_nodes, ["Hello", "typed text", "Hello"]);
    assert!(!walked.truncated && !walked.secure_focused && !walked.private_window);
}

#[test]
fn a_password_value_is_never_read_and_a_focused_one_empties_the_snapshot() {
    let unfocused = window(vec![
        node(ids::EDIT, "Password").password().value("hunter2-canary").done(),
        node(ids::TEXT, "Sign in").done(),
    ]);
    let walked = walk(&unfocused, &meta("app.exe", ""), || false, None);
    assert!(!walked.secure_focused);
    assert_eq!(walked.text_nodes, ["Sign in"], "the label is not even taken");

    let focused = window(vec![
        node(ids::TEXT, "Sign in").done(),
        node(ids::EDIT, "Password").password().focused().value("hunter2-canary").done(),
    ]);
    let walked = walk(&focused, &meta("chrome.exe", ""), || false, Some(&|_| vec![0]));
    assert!(walked.secure_focused);
    assert!(walked.text_nodes.is_empty() && walked.url.is_none() && walked.frames.is_empty());
}

#[test]
fn the_address_bar_is_the_url_not_text() {
    let root = window(vec![
        node(ids::EDIT, "").id("urlbar-input").value("https://example.org/a").done(),
        node(ids::DOCUMENT, "Example").with(vec![node(ids::TEXT, "Body").done()]).done(),
    ]);
    let walked = walk(&root, &meta("firefox.exe", "Example — Mozilla Firefox"), || false, None);
    assert_eq!(walked.url.as_deref(), Some("https://example.org/a"));
    assert!(!walked.text_nodes.iter().any(|text| text.contains("example.org")));
    assert!(walked.text_nodes.contains(&"Body".to_owned()));
}

#[test]
fn private_windows_are_detected_by_title_window_name_or_toolbar_badge() {
    let plain = || window(vec![node(ids::TEXT, "page").done()]);
    assert!(
        walk(
            &plain(),
            &meta("msedge.exe", "New tab - [InPrivate] - Microsoft Edge"),
            || false,
            None
        )
        .private_window
    );
    let named = node(ids::WINDOW, "New Tab - Google Chrome (Incognito)").done();
    assert!(
        walk(&named, &meta("chrome.exe", "New Tab - Google Chrome"), || false, None).private_window
    );
    let badge =
        window(vec![node(ids::PANE, "").with(vec![node(ids::BUTTON, "Incognito").done()]).done()]);
    assert!(walk(&badge, &meta("chrome.exe", ""), || false, None).private_window);
    // The same word inside page content is not a badge.
    let page = window(vec![node(ids::DOCUMENT, "")
        .with(vec![node(ids::BUTTON, "Incognito").done()])
        .done()]);
    assert!(!walk(&page, &meta("chrome.exe", ""), || false, None).private_window);
    // A non-browser never matches browser markers.
    assert!(
        !walk(&plain(), &meta("notepad.exe", "[InPrivate] notes"), || false, None).private_window
    );
}

#[test]
fn caps_and_the_deadline_truncate() {
    let wide = window((0..50).map(|n| node(ids::TEXT, &format!("t{n}")).done()).collect());
    let limits = WalkLimits { depth: 40, nodes: 10, chars: 100_000 };
    let walked = walk(&wide, &WalkMeta { limits, ..meta("a.exe", "") }, || false, None);
    assert!(walked.truncated);
    assert_eq!(walked.text_nodes.len(), 9, "the window plus nine children");

    let deep = (0..5).fold(node(ids::TEXT, "leaf").done(), |child, _| {
        node(ids::PANE, "").with(vec![child]).done()
    });
    let limits = WalkLimits { depth: 2, nodes: 5_000, chars: 100_000 };
    let walked = walk(&deep, &WalkMeta { limits, ..meta("a.exe", "") }, || false, None);
    assert!(walked.truncated && walked.text_nodes.is_empty());

    let long =
        window(vec![node(ids::TEXT, &"é".repeat(40)).done(), node(ids::TEXT, "more").done()]);
    let limits = WalkLimits { depth: 40, nodes: 5_000, chars: 31 };
    let walked = walk(&long, &WalkMeta { limits, ..meta("a.exe", "") }, || false, None);
    assert!(walked.truncated);
    assert_eq!(walked.text_nodes.len(), 1);
    assert!(walked.text_nodes[0].len() <= 31 && walked.text_nodes[0].chars().all(|c| c == 'é'));

    let walked = walk(&wide, &meta("a.exe", ""), || true, None);
    assert!(walked.truncated && walked.text_nodes.is_empty());
}

#[test]
fn hit_entries_get_their_cached_boxes() {
    let root = window(vec![
        node(ids::TEXT, "safe").at(0, 0).done(),
        node(ids::TEXT, "card 4111 1111 1111 1111").at(10, 40).done(),
        node(ids::TEXT, "no box").done(),
    ]);
    let walked = walk(&root, &meta("a.exe", ""), || false, Some(&|_| vec![1, 2]));
    assert_eq!(walked.frames, vec![(1, Rect { left: 10, top: 40, right: 110, bottom: 60 })]);
}
