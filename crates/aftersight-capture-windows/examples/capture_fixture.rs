//! A Win32 window for the live Windows capture tests (`tests/live_windows.rs`).
//!
//! ```text
//! capture_fixture --title T --color RRGGBB [--x X --y Y --w W --h H]
//!                 [--text TEXT] [--password CANARY] [--focus text|password]
//!                 [--font PX] [--affinity]
//! ```
//!
//! - The client area is filled with `--color`.
//! - `--text` adds a plain edit control; `--password` adds an `ES_PASSWORD`
//!   edit holding the canary. `ES_PASSWORD` is the control a WinForms
//!   `TextBox` with `UseSystemPasswordChar` creates, and UI Automation
//!   reports it as `IsPassword`, as it does a WPF `PasswordBox`.
//! - `--affinity` sets `WDA_EXCLUDEFROMCAPTURE`, as the desktop app does
//!   through Tauri's `set_content_protected(true)`.
//! - Per-monitor DPI aware v2: every coordinate is in physical pixels.
//!
//! Once shown it prints one line and keeps running until killed:
//! `ready hwnd=H pid=P window=L,T,R,B text=L,T,R,B password=L,T,R,B`
//! (screen rectangles; `-` for a control it does not have).

#[cfg(not(windows))]
fn main() {
    eprintln!("capture_fixture runs on Windows only");
}

#[cfg(windows)]
fn main() {
    if let Err(why) = fixture::run() {
        eprintln!("capture_fixture: {why}");
        std::process::exit(2);
    }
}

#[cfg(windows)]
#[allow(unsafe_code, clippy::undocumented_unsafe_blocks)]
mod fixture {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicIsize, Ordering};

    use windows::core::{w, HSTRING};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::Graphics::Gdi::{
        CreateFontW, CreateSolidBrush, UpdateWindow, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
        DEFAULT_PITCH, FW_NORMAL, NONANTIALIASED_QUALITY, OUT_DEFAULT_PRECIS,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetWindowRect,
        PostQuitMessage, RegisterClassW, SendMessageW, SetForegroundWindow,
        SetWindowDisplayAffinity, ShowWindow, TranslateMessage, ES_AUTOHSCROLL, ES_PASSWORD, HMENU,
        MSG, SW_SHOW, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_DESTROY,
        WM_SETFOCUS, WM_SETFONT, WNDCLASSW, WS_BORDER, WS_CHILD, WS_EX_CLIENTEDGE,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    /// The edit that gets the focus whenever the window does.
    static FOCUS: AtomicIsize = AtomicIsize::new(0);

    struct Args {
        title: String,
        color: u32,
        rect: (i32, i32, i32, i32),
        text: Option<String>,
        password: Option<String>,
        focus_password: bool,
        font: i32,
        affinity: bool,
    }

    fn parse() -> Result<Args, String> {
        let mut args = Args {
            title: "Aftersight fixture".to_owned(),
            color: 0x00_80_FF,
            rect: (100, 100, 640, 400),
            text: None,
            password: None,
            focus_password: false,
            font: 28,
            affinity: false,
        };
        let mut list = std::env::args().skip(1);
        let number = |value: Option<String>| -> Result<i32, String> {
            value.ok_or("a value is missing")?.parse().map_err(|_| "not a number".to_owned())
        };
        while let Some(flag) = list.next() {
            match flag.as_str() {
                "--title" => args.title = list.next().ok_or("--title needs a value")?,
                "--color" => {
                    let hex = list.next().ok_or("--color needs RRGGBB")?;
                    args.color = u32::from_str_radix(&hex, 16).map_err(|_| "bad --color")?;
                }
                "--x" => args.rect.0 = number(list.next())?,
                "--y" => args.rect.1 = number(list.next())?,
                "--w" => args.rect.2 = number(list.next())?,
                "--h" => args.rect.3 = number(list.next())?,
                "--font" => args.font = number(list.next())?,
                "--text" => args.text = list.next(),
                "--password" => args.password = list.next(),
                "--focus" => args.focus_password = list.next().as_deref() == Some("password"),
                "--affinity" => args.affinity = true,
                other => return Err(format!("unknown argument {other}")),
            }
        }
        Ok(args)
    }

    extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_SETFOCUS => {
                let edit = FOCUS.load(Ordering::Relaxed);
                if edit != 0 {
                    let _ = unsafe { SetFocus(Some(HWND(edit as *mut _))) };
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn screen_rect(hwnd: HWND) -> String {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &raw mut rect) }.is_err() {
            return "-".to_owned();
        }
        format!("{},{},{},{}", rect.left, rect.top, rect.right, rect.bottom)
    }

    /// The window without its invisible resize borders, as the capture
    /// adapter measures it (`DWMWA_EXTENDED_FRAME_BOUNDS`).
    fn frame_rect(hwnd: HWND) -> String {
        let mut rect = RECT::default();
        let read = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                std::ptr::from_mut(&mut rect).cast(),
                u32::try_from(size_of::<RECT>()).unwrap_or(0),
            )
        };
        if read.is_err() {
            return screen_rect(hwnd);
        }
        format!("{},{},{},{}", rect.left, rect.top, rect.right, rect.bottom)
    }

    fn edit(
        parent: HWND,
        id: isize,
        value: &str,
        password: bool,
        rect: (i32, i32, i32, i32),
        font: isize,
    ) -> Result<HWND, String> {
        let mut style = WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        if password {
            style |= WINDOW_STYLE(ES_PASSWORD as u32);
        }
        let instance = unsafe { GetModuleHandleW(None) }.map_err(|_| "no module handle")?;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_CLIENTEDGE,
                w!("EDIT"),
                &HSTRING::from(value),
                style,
                rect.0,
                rect.1,
                rect.2,
                rect.3,
                Some(parent),
                Some(HMENU(id as *mut _)),
                Some(instance.into()),
                None,
            )
        }
        .map_err(|_| "the edit control could not be created")?;
        unsafe { SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font as usize)), Some(LPARAM(1))) };
        Ok(hwnd)
    }

    pub(super) fn run() -> Result<(), String> {
        let args = parse()?;
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let instance = unsafe { GetModuleHandleW(None) }.map_err(|_| "no module handle")?;
        // COLORREF is 0x00BBGGRR.
        let (r, g, b) = ((args.color >> 16) & 0xFF, (args.color >> 8) & 0xFF, args.color & 0xFF);
        let brush = unsafe { CreateSolidBrush(COLORREF((b << 16) | (g << 8) | r)) };
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("AftersightCaptureFixture"),
            hbrBackground: brush,
            ..Default::default()
        };
        if unsafe { RegisterClassW(&raw const class) } == 0 {
            return Err("the window class could not be registered".to_owned());
        }
        let (x, y, width, height) = args.rect;
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("AftersightCaptureFixture"),
                &HSTRING::from(args.title.as_str()),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x,
                y,
                width,
                height,
                None,
                None,
                Some(instance.into()),
                None,
            )
        }
        .map_err(|_| "the window could not be created")?;
        if args.affinity {
            unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }
                .map_err(|_| "SetWindowDisplayAffinity failed (Windows 10 2004 or later)")?;
        }
        let font = unsafe {
            CreateFontW(
                args.font,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                NONANTIALIASED_QUALITY,
                DEFAULT_PITCH.0.into(),
                w!("Consolas"),
            )
        };
        let line = args.font * 2;
        let inner = width - 80;
        let text = match &args.text {
            Some(value) => {
                Some(edit(hwnd, 1, value, false, (30, 40, inner, line), font.0 as isize)?)
            }
            None => None,
        };
        let password = match &args.password {
            Some(value) => {
                Some(edit(hwnd, 2, value, true, (30, 40 + line * 2, inner, line), font.0 as isize)?)
            }
            None => None,
        };
        let focus = if args.focus_password { password.or(text) } else { text.or(password) };
        if let Some(focus) = focus {
            FOCUS.store(focus.0 as isize, Ordering::Relaxed);
        }
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = UpdateWindow(hwnd);
            let _ = SetForegroundWindow(hwnd);
            if let Some(focus) = focus {
                let _ = SetFocus(Some(focus));
            }
        }
        let rect_of = |control: Option<HWND>| control.map_or_else(|| "-".to_owned(), screen_rect);
        println!(
            "ready hwnd={} pid={} window={} text={} password={}",
            hwnd.0 as usize,
            std::process::id(),
            frame_rect(hwnd),
            rect_of(text),
            rect_of(password),
        );
        let _ = std::io::stdout().flush();
        let mut msg = MSG::default();
        while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }
        Ok(())
    }
}
