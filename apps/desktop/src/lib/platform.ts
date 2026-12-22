// Which OS the app runs on, for wording only: which settings page to name,
// which button label to show. Never a privacy decision; the daemon enforces
// those. WebView2 (Windows) user agents carry "Windows NT"; WKWebView does not.

export const IS_WINDOWS: boolean =
  typeof navigator !== "undefined" && /\bWindows NT\b/.test(navigator.userAgent);

/** The OS settings app, as its own UI names it. */
export const SETTINGS_APP: string = IS_WINDOWS ? "Settings" : "System Settings";
