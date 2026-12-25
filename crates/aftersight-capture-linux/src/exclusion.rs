//! Which state keeps a capture from happening. Never capture-then-mask
//! (ADR 0045, S2).
//!
//! **X11**
//!
//! - Window mode (default) grabs only the focused window by id (XComposite),
//!   so no other window's pixels can be in the frame; it is refused when the
//!   focused window belongs to an excluded app or is a private browser window.
//! - Monitor mode grabs the root window, so it is refused when **any**
//!   on-screen window of an excluded app, or any private browser window,
//!   intersects the monitor, whatever its stacking position.
//!
//! **Wayland (portal)**
//!
//! A portal stream is a whole monitor and cannot leave a window out, and an
//! app cannot list other apps' windows (GNOME has no foreign-toplevel
//! protocol). So, for every monitor:
//!
//! 1. Refused when the focused app is excluded.
//! 2. When `skip_while_excluded_visible` is on (default): refused while an
//!    excluded app has a window AT-SPI or the compositor reports as shown,
//!    or a private browser window is shown.
//! 3. An excluded app that is **running** but that the source cannot see
//!    (not on the accessibility bus, or no source at all) is *blind*. A
//!    blind excluded app might be focused whenever no covered app is, so
//!    then the capture is refused whatever the setting (rule 1 cannot be
//!    checked). With the setting on, a blind excluded app refuses every
//!    capture, because it might be visible.
//!
//! On GNOME the source is AT-SPI, which sees only apps with accessibility
//! support and no window positions. With the setting off, an excluded app
//! visible behind a covered, focused app can be captured; that limit is
//! documented in PLATFORM_SUPPORT.md.

use crate::model::{AppIdentity, AppsView, Rect, WindowInfo};

/// True when any of `app`'s ids is in `excluded` (case-insensitive; a
/// trailing `.desktop` on an entry is ignored).
#[must_use]
pub fn is_excluded(app: &AppIdentity, excluded: &[String]) -> bool {
    app.ids.iter().any(|id| {
        excluded.iter().any(|entry| {
            let entry = entry.trim();
            let entry = entry.strip_suffix(".desktop").unwrap_or(entry);
            !entry.is_empty() && entry.eq_ignore_ascii_case(id)
        })
    })
}

/// X11 monitor mode: an excluded app's on-screen window, or a private
/// browser window, intersects `monitor`.
#[must_use]
pub fn x11_refuses_monitor(windows: &[WindowInfo], monitor: &Rect, excluded: &[String]) -> bool {
    windows.iter().any(|window| {
        window.on_screen()
            && window.rect.intersects(monitor)
            && (window.private || is_excluded(&window.app, excluded))
    })
}

/// Why a Wayland capture is refused, for logs and tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaylandRefusal {
    /// Rule 1.
    FocusedExcluded,
    /// Rule 2, an excluded app.
    ExcludedVisible,
    /// Rule 2, a private browser window.
    PrivateVisible,
    /// Rule 3.
    ExcludedRunningUnknownFocus,
}

/// The Wayland rule above. `excluded` already holds our own app ids.
#[must_use]
pub fn wayland_refusal(
    view: &AppsView,
    excluded: &[String],
    skip_while_excluded_visible: bool,
) -> Option<WaylandRefusal> {
    if view.focused.iter().chain(&view.maybe_focused).any(|app| is_excluded(app, excluded)) {
        return Some(WaylandRefusal::FocusedExcluded);
    }
    let blind =
        view.running.iter().any(|app| is_excluded(app, excluded) && !view.coverage.sees(app));
    if view.focused.is_none() && blind {
        return Some(WaylandRefusal::ExcludedRunningUnknownFocus);
    }
    if skip_while_excluded_visible {
        if view.private_visible {
            return Some(WaylandRefusal::PrivateVisible);
        }
        if blind || view.visible.iter().any(|app| is_excluded(app, excluded)) {
            return Some(WaylandRefusal::ExcludedVisible);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{is_excluded, wayland_refusal, x11_refuses_monitor, WaylandRefusal};
    use crate::model::{AppIdentity, AppsView, Coverage, Rect, WindowInfo};

    fn app(ids: &[&str]) -> AppIdentity {
        // Distinct pids per app, as on a real system.
        let pid = ids.first().map_or(1, |id| 1000 + u32::try_from(id.len()).unwrap_or(0));
        AppIdentity::new(pid, ids.iter().map(|id| (*id).to_owned()), String::new())
    }

    fn list(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn any_spelling_of_the_app_matches_an_entry() {
        let keepass = app(&["org.keepassxc.KeePassXC", "keepassxc"]);
        assert!(is_excluded(&keepass, &list(&["org.keepassxc.keepassxc"])));
        assert!(is_excluded(&keepass, &list(&["KeePassXC"])));
        assert!(is_excluded(&keepass, &list(&["org.keepassxc.KeePassXC.desktop"])));
        assert!(!is_excluded(&keepass, &list(&["keepassxc.exe", ""])));
        assert!(!is_excluded(&AppIdentity::default(), &list(&[""])), "unknown matches nothing");
    }

    fn window(ids: &[&str], left: i32, viewable: bool, hidden: bool, private: bool) -> WindowInfo {
        WindowInfo {
            id: 1,
            app: app(ids),
            rect: Rect::at(left, 0, 500, 400),
            viewable,
            hidden,
            private,
            ..WindowInfo::default()
        }
    }

    #[test]
    fn x11_monitor_mode_refuses_any_shown_excluded_or_private_window_on_the_monitor() {
        let excluded = list(&["keepassxc"]);
        let primary = Rect::at(0, 0, 1920, 1080);
        let right = Rect::at(1920, 0, 1920, 1080);
        let behind = [
            window(&["gedit"], 0, true, false, false),
            window(&["keepassxc"], 100, true, false, false),
        ];
        assert!(x11_refuses_monitor(&behind, &primary, &excluded));
        let straddle = [window(&["keepassxc"], 1700, true, false, false)];
        assert!(x11_refuses_monitor(&straddle, &primary, &excluded));
        assert!(x11_refuses_monitor(&straddle, &right, &excluded));
        assert!(!x11_refuses_monitor(
            &[window(&["keepassxc"], 2000, true, false, false)],
            &primary,
            &excluded
        ));
        for (viewable, hidden) in [(false, false), (true, true)] {
            assert!(!x11_refuses_monitor(
                &[window(&["keepassxc"], 0, viewable, hidden, false)],
                &primary,
                &excluded
            ));
        }
        assert!(x11_refuses_monitor(
            &[window(&["firefox"], 0, true, false, true)],
            &primary,
            &excluded
        ));
    }

    #[test]
    fn wayland_refuses_a_focused_or_visible_excluded_app_and_falls_back_to_running() {
        let excluded = list(&["keepassxc"]);
        let keepass = app(&["keepassxc"]);
        let gedit = app(&["org.gnome.texteditor"]);
        let all = Coverage::All;
        let focused = AppsView {
            focused: Some(keepass.clone()),
            coverage: all.clone(),
            ..AppsView::default()
        };
        assert_eq!(
            wayland_refusal(&focused, &excluded, false),
            Some(WaylandRefusal::FocusedExcluded)
        );

        let visible = AppsView {
            focused: Some(gedit.clone()),
            visible: vec![gedit.clone(), keepass.clone()],
            coverage: all.clone(),
            ..AppsView::default()
        };
        assert_eq!(
            wayland_refusal(&visible, &excluded, true),
            Some(WaylandRefusal::ExcludedVisible)
        );
        assert_eq!(wayland_refusal(&visible, &excluded, false), None, "setting off: focus only");

        let private = AppsView {
            focused: Some(gedit.clone()),
            coverage: all.clone(),
            private_visible: true,
            ..AppsView::default()
        };
        assert_eq!(
            wayland_refusal(&private, &excluded, true),
            Some(WaylandRefusal::PrivateVisible)
        );

        // Nothing known: running excluded app refuses even with the setting off.
        let blind =
            AppsView { running: vec![gedit.clone(), keepass.clone()], ..AppsView::default() };
        assert_eq!(
            wayland_refusal(&blind, &excluded, false),
            Some(WaylandRefusal::ExcludedRunningUnknownFocus)
        );
        let blind_clear = AppsView { running: vec![gedit.clone()], ..AppsView::default() };
        assert_eq!(wayland_refusal(&blind_clear, &excluded, true), None);

        // Focus known but no visibility: running stands in for visible.
        let focus_only = AppsView {
            focused: Some(gedit.clone()),
            running: vec![keepass.clone()],
            ..AppsView::default()
        };
        assert_eq!(
            wayland_refusal(&focus_only, &excluded, true),
            Some(WaylandRefusal::ExcludedVisible)
        );
        assert_eq!(wayland_refusal(&focus_only, &excluded, false), None);

        // AT-SPI coverage: KeePassXC (Qt, IsEnabled off) is not on the bus.
        let partial = Coverage::Observed(vec![gedit.clone()]);
        let unseen = AppsView {
            focused: Some(gedit.clone()),
            visible: vec![gedit.clone()],
            coverage: partial,
            running: vec![gedit.clone(), keepass.clone()],
            ..AppsView::default()
        };
        assert_eq!(
            wayland_refusal(&unseen, &excluded, true),
            Some(WaylandRefusal::ExcludedVisible),
            "unseen counts as visible"
        );
        assert_eq!(
            wayland_refusal(&unseen, &excluded, false),
            None,
            "setting off: a covered app has focus"
        );
        // No covered app is active: the unseen one may be focused.
        let unseen_focus = AppsView { focused: None, ..unseen.clone() };
        assert_eq!(
            wayland_refusal(&unseen_focus, &excluded, false),
            Some(WaylandRefusal::ExcludedRunningUnknownFocus)
        );
        // Covered and not shown: no refusal, even with the setting on.
        let seen_hidden = AppsView {
            coverage: Coverage::Observed(vec![gedit.clone(), keepass.clone()]),
            ..unseen
        };
        assert_eq!(wayland_refusal(&seen_hidden, &excluded, true), None);
        // Ambiguous focus (KDE's on-screen keyboard also claims `active`):
        // an excluded claimant counts as focused, setting off or on.
        let ambiguous = AppsView {
            maybe_focused: vec![app(&["plasma-keyboard"]), keepass.clone()],
            coverage: Coverage::Observed(vec![app(&["plasma-keyboard"]), keepass.clone()]),
            ..AppsView::default()
        };
        assert_eq!(
            wayland_refusal(&ambiguous, &excluded, false),
            Some(WaylandRefusal::FocusedExcluded)
        );
        // Full coverage and nothing focused (the desktop): nothing blind.
        let desktop =
            AppsView { coverage: all, running: vec![gedit, keepass], ..AppsView::default() };
        assert_eq!(wayland_refusal(&desktop, &excluded, true), None);
    }
}
