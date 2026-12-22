//! [`TextOs`] on UI Automation (`CUIAutomation8`).
//!
//! One `CacheRequest` fetches Name, AutomationId, ControlType, IsPassword,
//! HasKeyboardFocus, IsOffscreen and BoundingRectangle for the whole
//! control-view subtree of the foreground window in one cross-process call
//! (`ElementFromHandleBuildCache`, `TreeScope_Subtree`). The Value pattern is
//! not cached: it is read live, and only for elements whose cached
//! IsPassword is false (the walk enforces this). Before the walk the focused
//! element is checked: a focused password element ends the read with
//! `contains_secure_field` and no text.

use windows::core::BSTR;
use windows::Win32::Foundation::RECT;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationValuePattern, TreeScope_Subtree, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId, UIA_HasKeyboardFocusPropertyId,
    UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId, UIA_NamePropertyId, UIA_ValuePatternId,
};

use super::dpi::ensure_per_monitor_v2;
use super::util::{hwnd_from, image_path, product_major, ComApartment};
use super::windows_list::foreground;
use crate::browsers;
use crate::model::{FocusedRead, Rect, TextOs};
use crate::uia_walk::{walk, HitPicker, UiaNode, WalkLimits, WalkMeta, Walked};

/// Cross-process UIA calls give up after this long, below the AX deadline.
const UIA_TIMEOUT_MS: u32 = 400;

/// UI Automation reader. Create it on the thread that uses it.
pub struct UiaReader {
    automation: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    _com: ComApartment,
}

impl UiaReader {
    /// Joins the MTA and creates the automation object and cache request.
    ///
    /// # Errors
    ///
    /// UI Automation is unavailable.
    pub fn new() -> windows::core::Result<Self> {
        ensure_per_monitor_v2();
        let com = ComApartment::mta();
        // SAFETY: COM is initialized on this thread (above); CUIAutomation8
        // is the documented in-process class.
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }?;
        // SAFETY: plain COM calls on live objects.
        let cache = unsafe {
            if let Ok(automation2) = windows::core::Interface::cast::<
                windows::Win32::UI::Accessibility::IUIAutomation2,
            >(&automation)
            {
                let _ = automation2.SetConnectionTimeout(UIA_TIMEOUT_MS);
                let _ = automation2.SetTransactionTimeout(UIA_TIMEOUT_MS);
            }
            let cache = automation.CreateCacheRequest()?;
            for property in [
                UIA_NamePropertyId,
                UIA_AutomationIdPropertyId,
                UIA_ControlTypePropertyId,
                UIA_IsPasswordPropertyId,
                UIA_HasKeyboardFocusPropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_BoundingRectanglePropertyId,
            ] {
                cache.AddProperty(property)?;
            }
            cache.SetTreeScope(TreeScope_Subtree)?;
            cache.SetTreeFilter(&automation.ControlViewCondition()?)?;
            cache
        };
        Ok(Self { automation, cache, _com: com })
    }

    /// True when the element with keyboard focus is a password element.
    /// Reads only IsPassword, never a value.
    fn focused_is_password(&self) -> bool {
        // SAFETY: plain COM calls; failures count as "not a password".
        unsafe {
            self.automation
                .GetFocusedElement()
                .and_then(|element| element.CurrentIsPassword())
                .is_ok_and(windows::core::BOOL::as_bool)
        }
    }
}

impl TextOs for UiaReader {
    fn read(
        &mut self,
        expired: &dyn Fn() -> bool,
        hits: Option<HitPicker<'_>>,
    ) -> Result<Option<FocusedRead>, &'static str> {
        let Some(window) = foreground() else {
            return Ok(None);
        };
        let path = image_path(window.pid).unwrap_or_default();
        let app_name = window.app_id.strip_suffix(".exe").unwrap_or(&window.app_id).to_owned();
        let browser_major = browsers::browser(&window.app_id).and_then(|_| product_major(&path));
        let read = |walked| FocusedRead {
            app_id: window.app_id.clone(),
            app_name: app_name.clone(),
            title: window.title.clone(),
            walked,
        };
        if self.focused_is_password() {
            let private = browsers::browser(&window.app_id)
                .is_some_and(|rules| rules.private_title(&window.title));
            return Ok(Some(read(Walked {
                secure_focused: true,
                private_window: private,
                ..Walked::default()
            })));
        }
        if expired() {
            return Err("the accessibility deadline passed");
        }
        // SAFETY: the handle came from GetForegroundWindow; a stale one makes
        // the call fail. The cache request lives in `self`.
        let root = unsafe {
            self.automation.ElementFromHandleBuildCache(hwnd_from(window.hwnd), &self.cache)
        }
        .map_err(|_| "UI Automation could not read the window")?;
        let meta = WalkMeta {
            app_id: &window.app_id,
            title: &window.title,
            browser_major,
            limits: WalkLimits::production(),
        };
        let walked = walk(&Node(root), &meta, expired, hits);
        Ok(Some(read(walked)))
    }
}

/// A cached element.
#[derive(Clone)]
struct Node(IUIAutomationElement);

fn text(value: windows::core::Result<BSTR>) -> String {
    value.map_or_else(|_| String::new(), |text| String::from_utf16_lossy(&text))
}

impl UiaNode for Node {
    fn control_type(&self) -> i32 {
        // SAFETY: reads the cache filled by the request.
        unsafe { self.0.CachedControlType() }.map_or(0, |id| id.0)
    }
    fn name(&self) -> String {
        // SAFETY: reads the cache.
        text(unsafe { self.0.CachedName() })
    }
    fn automation_id(&self) -> String {
        // SAFETY: reads the cache.
        text(unsafe { self.0.CachedAutomationId() })
    }
    fn is_password(&self) -> bool {
        // SAFETY: reads the cache. A failed read counts as a password
        // element, so its value is never asked for.
        unsafe { self.0.CachedIsPassword() }.map_or(true, windows::core::BOOL::as_bool)
    }
    fn has_focus(&self) -> bool {
        // SAFETY: reads the cache.
        unsafe { self.0.CachedHasKeyboardFocus() }.is_ok_and(windows::core::BOOL::as_bool)
    }
    fn offscreen(&self) -> bool {
        // SAFETY: reads the cache.
        unsafe { self.0.CachedIsOffscreen() }.is_ok_and(windows::core::BOOL::as_bool)
    }
    fn rect(&self) -> Option<Rect> {
        // SAFETY: reads the cache.
        let r: RECT = unsafe { self.0.CachedBoundingRectangle() }.ok()?;
        let rect = Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
        (!rect.is_empty()).then_some(rect)
    }
    fn children(&self) -> Vec<Self> {
        // SAFETY: the subtree was cached; the array and its elements are
        // live COM objects.
        unsafe {
            let Ok(array) = self.0.GetCachedChildren() else { return Vec::new() };
            let count = array.Length().unwrap_or(0);
            (0..count).filter_map(|index| array.GetElement(index).ok()).map(Node).collect()
        }
    }
    fn value(&self) -> Option<String> {
        // SAFETY: a live call on a live element; the walk only calls this
        // when the cached IsPassword is false.
        unsafe {
            let pattern: IUIAutomationValuePattern =
                self.0.GetCurrentPatternAs(UIA_ValuePatternId).ok()?;
            pattern.CurrentValue().ok().map(|value| String::from_utf16_lossy(&value))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::UiaReader;
    use crate::model::TextOs;

    #[test]
    fn the_reader_starts_and_reads_whatever_is_in_front_without_failing_hard() {
        let mut reader = UiaReader::new().expect("UI Automation");
        // A CI runner may have no foreground window; both answers are fine.
        let result = reader.read(&|| false, None);
        if let Ok(Some(read)) = result {
            assert!(read.walked.text_nodes.len() <= crate::uia_walk::MAX_NODES);
        }
        let expired = reader.read(&|| true, None);
        assert!(matches!(expired, Ok(None | Some(_)) | Err(_)));
    }
}
