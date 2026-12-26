//! Current keyboard layout and IME mode of the foreground window.
use crate::util::text;
use crate::Post;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{self, Sender};
use std::time::Duration;
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Globalization::*;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::Ime::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Set by the shell while one of its own text fields has keyboard focus.
pub static TRACK_OWN: AtomicBool = AtomicBool::new(false);

const IMC_GETCONVERSIONMODE: usize = 0x0001;
const IMC_SETCONVERSIONMODE: usize = 0x0002;
const IMC_GETOPENSTATUS: usize = 0x0005;
const IMC_SETOPENSTATUS: usize = 0x0006;
const CMODE_NATIVE: usize = 0x0001;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub hkl: isize,
    pub short: String,
    pub name: String,
    pub is_ime: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ime {
    pub hkl: isize,
    /// Compact label shown on the bar (`中`, `英`, `EN`, `DE`, …).
    pub badge: String,
    /// Full name for tooltips and screen readers.
    pub detail: String,
    pub is_ime: bool,
    pub native: bool,
    pub layouts: Vec<Layout>,
}

fn primary_lang(hkl: isize) -> u16 {
    (hkl as usize & 0x3FF) as u16
}

fn lang_id(hkl: isize) -> u16 {
    (hkl as usize & 0xFFFF) as u16
}

fn is_cjk_ime(hkl: isize) -> bool {
    matches!(primary_lang(hkl), 0x04 | 0x11 | 0x12)
}

fn locale_info(lcid: u32, lctype: u32) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetLocaleInfoW(lcid, lctype, Some(&mut buf)) };
    if n > 0 {
        text(&buf[..(n as usize).min(buf.len())])
    } else {
        String::new()
    }
}

fn short_code(hkl: isize) -> String {
    match primary_lang(hkl) {
        0x04 => "中".into(),
        0x11 => "あ".into(),
        0x12 => "가".into(),
        _ => {
            let s = locale_info(lang_id(hkl) as u32, LOCALE_SISO639LANGNAME);
            if s.is_empty() {
                format!("{:02X}", primary_lang(hkl))
            } else {
                s.to_uppercase()
            }
        }
    }
}

fn display_name(hkl: isize) -> String {
    let lcid = lang_id(hkl) as u32;
    let name = locale_info(lcid, LOCALE_SLOCALIZEDDISPLAYNAME);
    if !name.is_empty() {
        return name;
    }
    let nat = locale_info(lcid, LOCALE_SNATIVELANGUAGENAME);
    if !nat.is_empty() {
        return nat;
    }
    short_code(hkl)
}

fn badge_for(hkl: isize, native: bool) -> String {
    match primary_lang(hkl) {
        0x04 => if native { "中" } else { "英" }.into(),
        0x11 => if native { "あ" } else { "A" }.into(),
        0x12 => if native { "가" } else { "A" }.into(),
        _ => short_code(hkl),
    }
}

fn detail_for(hkl: isize, native: bool) -> String {
    let name = display_name(hkl);
    if is_cjk_ime(hkl) {
        format!("{name} · {}", badge_for(hkl, native))
    } else {
        name
    }
}

/// All keyboard layouts installed in the current session.
pub fn installed() -> Vec<Layout> {
    unsafe {
        let n = GetKeyboardLayoutList(None);
        if n <= 0 {
            return vec![];
        }
        let mut raw = vec![HKL::default(); n as usize];
        let got = GetKeyboardLayoutList(Some(&mut raw));
        raw.truncate(got.max(0) as usize);
        let mut out = Vec::with_capacity(raw.len());
        for h in raw {
            let hkl = h.0 as isize;
            if hkl == 0 || out.iter().any(|l: &Layout| l.hkl == hkl) {
                continue;
            }
            out.push(Layout {
                hkl,
                short: short_code(hkl),
                name: display_name(hkl),
                is_ime: is_cjk_ime(hkl),
            });
        }
        out
    }
}

/// Resolve the actual focus / CoreWindow inside a top-level window (handles UWP/WinUI3 apps).
unsafe fn resolved_target(w: HWND) -> HWND {
    if w.is_invalid() {
        return w;
    }
    let mut class = [0u16; 64];
    let n = GetClassNameW(w, &mut class) as usize;
    if text(&class[..n]) == "ApplicationFrameWindow" {
        if let Ok(core) = FindWindowExW(Some(w), None, w!("Windows.UI.Core.CoreWindow"), None) {
            if !core.is_invalid() {
                return core;
            }
        }
    }
    let tid = GetWindowThreadProcessId(w, None);
    if tid != 0 {
        let mut gti = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        if GetGUIThreadInfo(tid, &mut gti).is_ok() && !gti.hwndFocus.is_invalid() {
            return gti.hwndFocus;
        }
    }
    w
}

unsafe fn query_native(target: HWND, fallback: HWND) -> bool {
    let mut ime = ImmGetDefaultIMEWnd(target);
    if ime.is_invalid() && fallback != target {
        ime = ImmGetDefaultIMEWnd(fallback);
    }
    if ime.is_invalid() {
        return true;
    }
    let mut open = 0usize;
    let ok_open = SendMessageTimeoutW(
        ime,
        WM_IME_CONTROL,
        WPARAM(IMC_GETOPENSTATUS),
        LPARAM(0),
        SMTO_ABORTIFHUNG,
        80,
        Some(&mut open),
    )
    .0 != 0;
    let mut conv = 0usize;
    let ok_conv = SendMessageTimeoutW(
        ime,
        WM_IME_CONTROL,
        WPARAM(IMC_GETCONVERSIONMODE),
        LPARAM(0),
        SMTO_ABORTIFHUNG,
        80,
        Some(&mut conv),
    )
    .0 != 0;
    if ok_open && ok_conv {
        open != 0 && (conv & CMODE_NATIVE) != 0
    } else if ok_conv {
        (conv & CMODE_NATIVE) != 0
    } else if ok_open {
        open != 0
    } else {
        true
    }
}

/// Read the current keyboard layout and IME mode of the foreground window.
pub fn current(prev: Option<&Ime>) -> Ime {
    let layouts = installed();
    unsafe {
        let fg = GetForegroundWindow();
        let my_pid = GetCurrentProcessId();
        let mut pid = 0u32;
        if !fg.is_invalid() {
            GetWindowThreadProcessId(fg, Some(&mut pid));
        }
        // When Smooth's own popup/menu is open without a text field, keep showing the previous app's IME state.
        if fg.is_invalid() || (pid == my_pid && !TRACK_OWN.load(Relaxed)) {
            if let Some(p) = prev.filter(|p| p.hkl != 0) {
                return Ime { layouts, ..p.clone() };
            }
        }
        let target = resolved_target(fg);
        let tid = if !target.is_invalid() {
            GetWindowThreadProcessId(target, None)
        } else {
            0
        };
        let mut hkl = GetKeyboardLayout(tid).0 as isize;
        if hkl == 0 {
            hkl = GetKeyboardLayout(0).0 as isize;
        }
        if hkl == 0 {
            if let Some(first) = layouts.first() {
                hkl = first.hkl;
            }
        }
        let ime = is_cjk_ime(hkl);
        let native = if ime && !target.is_invalid() {
            query_native(target, fg)
        } else {
            false
        };
        Ime {
            hkl,
            badge: if hkl != 0 { badge_for(hkl, native) } else { String::new() },
            detail: if hkl != 0 { detail_for(hkl, native) } else { String::new() },
            is_ime: ime,
            native,
            layouts,
        }
    }
}

/// Ask a window to switch to a specific keyboard layout (`HKL`).
pub fn set_layout(target: isize, hkl: isize) {
    if hkl == 0 {
        return;
    }
    unsafe {
        let fg = if target != 0 { crate::util::hwnd(target) } else { GetForegroundWindow() };
        if fg.is_invalid() {
            return;
        }
        let w = resolved_target(fg);
        let _ = PostMessageW(Some(w), WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(hkl));
        if w != fg {
            let _ = PostMessageW(Some(fg), WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(hkl));
        }
    }
}

/// Toggle native (e.g. 中文) vs alphanumeric (英) mode for the active CJK IME.
pub fn toggle_native(target: isize, currently_native: bool) {
    unsafe {
        let fg = if target != 0 { crate::util::hwnd(target) } else { GetForegroundWindow() };
        if fg.is_invalid() {
            return;
        }
        let w = resolved_target(fg);
        let mut ime = ImmGetDefaultIMEWnd(w);
        if ime.is_invalid() && w != fg {
            ime = ImmGetDefaultIMEWnd(fg);
        }
        if ime.is_invalid() {
            return;
        }
        let mut conv = 0usize;
        let ok = SendMessageTimeoutW(
            ime,
            WM_IME_CONTROL,
            WPARAM(IMC_GETCONVERSIONMODE),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            100,
            Some(&mut conv),
        )
        .0 != 0;
        if currently_native {
            let next = if ok { conv & !CMODE_NATIVE } else { 0 };
            let _ = SendMessageTimeoutW(ime, WM_IME_CONTROL, WPARAM(IMC_SETCONVERSIONMODE), LPARAM(next as isize), SMTO_ABORTIFHUNG, 100, None);
        } else {
            let _ = SendMessageTimeoutW(ime, WM_IME_CONTROL, WPARAM(IMC_SETOPENSTATUS), LPARAM(1), SMTO_ABORTIFHUNG, 100, None);
            let next = if ok { conv | CMODE_NATIVE } else { 0x0401 };
            let _ = SendMessageTimeoutW(ime, WM_IME_CONTROL, WPARAM(IMC_SETCONVERSIONMODE), LPARAM(next as isize), SMTO_ABORTIFHUNG, 100, None);
        }
    }
}

static GEN: AtomicU32 = AtomicU32::new(0);

/// Watch keyboard layout and IME mode changes in the background.
/// Sending `()` on the returned channel forces an immediate re-check.
pub fn start(post: Post<Ime>) -> Sender<()> {
    let (tx, rx) = mpsc::channel::<()>();
    let my_gen = GEN.fetch_add(1, Relaxed) + 1;
    crate::util::thread("ime", move || {
        let mut last = current(None);
        post(last.clone());
        loop {
            if GEN.load(Relaxed) != my_gen {
                return;
            }
            let poked = match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(()) => {
                    while rx.try_recv().is_ok() {}
                    true
                }
                Err(mpsc::RecvTimeoutError::Timeout) => false,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            if !poked && crate::util::idle_seconds() > 10 {
                continue;
            }
            let now = current(Some(&last));
            if now != last {
                last = now.clone();
                post(now);
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn badges_for_cjk_and_latin() {
        assert_eq!(badge_for(0x08040804, true), "中");
        assert_eq!(badge_for(0x08040804, false), "英");
        assert_eq!(badge_for(0x04110411, true), "あ");
        assert_eq!(badge_for(0x04110411, false), "A");
        assert_eq!(badge_for(0x04070407, false), "DE");
        assert_eq!(badge_for(0x04090809, false), "EN");
    }
}
