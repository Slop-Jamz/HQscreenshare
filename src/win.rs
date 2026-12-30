//! Windows calls for the pop-out window that egui doesn't offer.
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::BOOL;

fn hwnd(h: isize) -> HWND { HWND(h as _) }

/// This thread's window with that title.
pub fn find(title: &str) -> Option<isize> {
    struct Search<'a> { title: &'a str, found: Option<isize> }
    unsafe extern "system" fn each(h: HWND, p: LPARAM) -> BOOL {
        let s = unsafe { &mut *(p.0 as *mut Search) };
        let mut buf = [0u16; 256];
        let n = unsafe { GetWindowTextW(h, &mut buf) } as usize;
        if String::from_utf16_lossy(&buf[..n]) == s.title { s.found = Some(h.0 as isize); }
        s.found.is_none().into()
    }
    let mut s = Search { title, found: None };
    unsafe { let _ = EnumThreadWindows(GetCurrentThreadId(), Some(each), LPARAM(&mut s as *mut _ as isize)); }
    s.found
}

/// Left, top, width and height in screen pixels.
pub fn place(h: isize) -> Option<[i32; 4]> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd(h), &mut r) }.ok()?;
    Some([r.left, r.top, r.right - r.left, r.bottom - r.top])
}

/// Puts the window there if enough of it would be on a screen that is connected now.
pub fn set_place(h: isize, [x, y, w, t]: [i32; 4]) {
    let r = RECT { left: x, top: y, right: x + w, bottom: y + t };
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let m = unsafe { MonitorFromRect(&r, MONITOR_DEFAULTTONULL) };
    let seen = !m.is_invalid() && unsafe { GetMonitorInfoW(m, &mut mi) }.as_bool() && {
        let a = mi.rcWork;
        r.right.min(a.right) - r.left.max(a.left) >= 100 && r.bottom.min(a.bottom) - r.top.max(a.top) >= 60
    };
    let flags = SWP_NOZORDER | SWP_NOACTIVATE | if seen { SET_WINDOW_POS_FLAGS(0) } else { SWP_NOMOVE };
    unsafe { let _ = SetWindowPos(hwnd(h), None, x, y, w, t, flags); }
}

/// 100 = solid.
pub fn set_opacity(h: isize, percent: u8) {
    unsafe {
        let style = GetWindowLongPtrW(hwnd(h), GWL_EXSTYLE);
        let layered = WS_EX_LAYERED.0 as isize;
        if percent >= 100 { if style & layered != 0 { SetWindowLongPtrW(hwnd(h), GWL_EXSTYLE, style & !layered); } return; }
        if style & layered == 0 { SetWindowLongPtrW(hwnd(h), GWL_EXSTYLE, style | layered); }
        let _ = SetLayeredWindowAttributes(hwnd(h), COLORREF(0), (percent as u32 * 255 / 100) as u8, LWA_ALPHA);
    }
}
