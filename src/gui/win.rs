//! The part of the Win32 API the window needs, declared by hand.
#![allow(non_snake_case, clippy::too_many_arguments)]

use std::ffi::c_void;

pub type H = isize;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Rect {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}
impl Rect {
    pub fn new(l: i32, t: i32, r: i32, b: i32) -> Rect {
        Rect { l, t, r, b }
    }
    pub fn w(&self) -> i32 {
        self.r - self.l
    }
    pub fn h(&self) -> i32 {
        self.b - self.t
    }
    pub fn has(&self, x: i32, y: i32) -> bool {
        x >= self.l && x < self.r && y >= self.t && y < self.b
    }
    pub fn inset(&self, x: i32, y: i32) -> Rect {
        Rect::new(self.l + x, self.t + y, self.r - x, self.b - y)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}
#[repr(C)]
#[derive(Default)]
pub struct Msg {
    pub hwnd: H,
    pub message: u32,
    pub wp: usize,
    pub lp: isize,
    pub time: u32,
    pub pt: Point,
    pub private: u32,
}
#[repr(C)]
pub struct WndClass {
    pub size: u32,
    pub style: u32,
    pub proc: unsafe extern "system" fn(H, u32, usize, isize) -> isize,
    pub cls_extra: i32,
    pub wnd_extra: i32,
    pub instance: H,
    pub icon: H,
    pub cursor: H,
    pub background: H,
    pub menu: *const u16,
    pub name: *const u16,
    pub icon_small: H,
}
#[repr(C)]
pub struct PaintStruct {
    pub hdc: H,
    pub erase: i32,
    pub rect: Rect,
    pub restore: i32,
    pub update: i32,
    pub reserved: [u8; 32],
}
#[repr(C)]
pub struct MinMax {
    pub reserved: Point,
    pub max_size: Point,
    pub max_pos: Point,
    pub min_track: Point,
    pub max_track: Point,
}
#[repr(C)]
#[derive(Default)]
pub struct TextMetric {
    pub height: i32,
    pub ascent: i32,
    pub descent: i32,
    pub internal: i32,
    pub external: i32,
    pub ave_width: i32,
    pub max_width: i32,
    pub rest: [i32; 8],
}
#[repr(C)]
pub struct BitmapInfo {
    pub size: u32,
    pub w: i32,
    pub h: i32,
    pub planes: u16,
    pub bits: u16,
    pub compression: u32,
    pub rest: [u32; 5],
    pub colors: [u32; 1],
}
#[repr(C)]
pub struct OpenFile {
    pub size: u32,
    pub owner: H,
    pub instance: H,
    pub filter: *const u16,
    pub custom: *mut u16,
    pub max_custom: u32,
    pub filter_index: u32,
    pub file: *mut u16,
    pub max_file: u32,
    pub title: *mut u16,
    pub max_title: u32,
    pub initial_dir: *const u16,
    pub caption: *const u16,
    pub flags: u32,
    pub offset: u16,
    pub ext_offset: u16,
    pub def_ext: *const u16,
    pub data: isize,
    pub hook: isize,
    pub template: *const u16,
    pub reserved: *mut c_void,
    pub reserved2: u32,
    pub flags_ex: u32,
}

#[link(name = "user32")]
extern "system" {
    pub fn RegisterClassExW(c: *const WndClass) -> u16;
    pub fn CreateWindowExW(ex: u32, cls: *const u16, name: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: H, menu: H, inst: H, param: *const c_void) -> H;
    pub fn DefWindowProcW(h: H, m: u32, w: usize, l: isize) -> isize;
    pub fn GetMessageW(m: *mut Msg, h: H, a: u32, b: u32) -> i32;
    pub fn TranslateMessage(m: *const Msg) -> i32;
    pub fn DispatchMessageW(m: *const Msg) -> isize;
    pub fn PostMessageW(h: H, m: u32, w: usize, l: isize) -> i32;
    pub fn PostQuitMessage(c: i32);
    pub fn DestroyWindow(h: H) -> i32;
    pub fn ShowWindow(h: H, c: i32) -> i32;
    pub fn SetWindowPos(h: H, after: H, x: i32, y: i32, w: i32, hh: i32, f: u32) -> i32;
    pub fn GetClientRect(h: H, r: *mut Rect) -> i32;
    pub fn InvalidateRect(h: H, r: *const Rect, erase: i32) -> i32;
    pub fn BeginPaint(h: H, p: *mut PaintStruct) -> H;
    pub fn EndPaint(h: H, p: *const PaintStruct) -> i32;
    pub fn SetCapture(h: H) -> H;
    pub fn ReleaseCapture() -> i32;
    pub fn SetTimer(h: H, id: usize, ms: u32, f: usize) -> usize;
    pub fn KillTimer(h: H, id: usize) -> i32;
    pub fn GetKeyState(k: i32) -> i16;
    pub fn LoadCursorW(i: H, name: usize) -> H;
    pub fn LoadIconW(i: H, name: usize) -> H;
    pub fn SetCursor(c: H) -> H;
    pub fn MessageBoxW(h: H, text: *const u16, cap: *const u16, f: u32) -> i32;
    pub fn OpenClipboard(h: H) -> i32;
    pub fn CloseClipboard() -> i32;
    pub fn EmptyClipboard() -> i32;
    pub fn GetClipboardData(f: u32) -> H;
    pub fn SetClipboardData(f: u32, h: H) -> H;
    pub fn CreatePopupMenu() -> H;
    pub fn DestroyMenu(m: H) -> i32;
    pub fn AppendMenuW(m: H, f: u32, id: usize, t: *const u16) -> i32;
    pub fn TrackPopupMenu(m: H, f: u32, x: i32, y: i32, z: i32, h: H, r: *const Rect) -> i32;
    pub fn ClientToScreen(h: H, p: *mut Point) -> i32;
    pub fn ScreenToClient(h: H, p: *mut Point) -> i32;
    pub fn GetDpiForWindow(h: H) -> u32;
    pub fn SetProcessDpiAwarenessContext(c: isize) -> i32;
    pub fn GetDoubleClickTime() -> u32;
    pub fn GetCaretBlinkTime() -> u32;
    pub fn DrawTextW(dc: H, t: *const u16, n: i32, r: *mut Rect, f: u32) -> i32;
    pub fn FillRect(dc: H, r: *const Rect, b: H) -> i32;
    pub fn TrackMouseEvent(t: *mut [u32; 6]) -> i32;
    pub fn SystemParametersInfoW(a: u32, b: u32, c: *mut c_void, d: u32) -> i32;
}
#[link(name = "gdi32")]
extern "system" {
    pub fn CreateCompatibleDC(dc: H) -> H;
    pub fn CreateCompatibleBitmap(dc: H, w: i32, h: i32) -> H;
    pub fn CreateDIBSection(dc: H, i: *const BitmapInfo, u: u32, bits: *mut *mut u32, s: H, o: u32) -> H;
    pub fn SelectObject(dc: H, o: H) -> H;
    pub fn DeleteObject(o: H) -> i32;
    pub fn DeleteDC(dc: H) -> i32;
    pub fn BitBlt(d: H, x: i32, y: i32, w: i32, h: i32, s: H, sx: i32, sy: i32, op: u32) -> i32;
    pub fn GdiAlphaBlend(d: H, x: i32, y: i32, w: i32, h: i32, s: H, sx: i32, sy: i32, sw: i32, sh: i32, f: u32) -> i32;
    pub fn CreateFontW(h: i32, w: i32, e: i32, o: i32, weight: i32, it: u32, ul: u32, so: u32, cs: u32, op: u32, cp: u32, q: u32, pf: u32, face: *const u16) -> H;
    pub fn GetTextMetricsW(dc: H, t: *mut TextMetric) -> i32;
    pub fn GetTextExtentPoint32W(dc: H, t: *const u16, n: i32, s: *mut Point) -> i32;
    pub fn SetTextColor(dc: H, c: u32) -> u32;
    pub fn SetBkMode(dc: H, m: i32) -> i32;
    pub fn ExtTextOutW(dc: H, x: i32, y: i32, o: u32, r: *const Rect, t: *const u16, n: u32, dx: *const i32) -> i32;
    pub fn CreateSolidBrush(c: u32) -> H;
}
#[link(name = "kernel32")]
extern "system" {
    pub fn GetModuleHandleW(n: *const u16) -> H;
    pub fn GlobalAlloc(f: u32, n: usize) -> H;
    pub fn GlobalLock(h: H) -> *mut u16;
    pub fn GlobalUnlock(h: H) -> i32;
    pub fn GlobalSize(h: H) -> usize;
    pub fn GlobalFree(h: H) -> H;
    pub fn GetProcAddress(m: H, name: *const u8) -> *const c_void;
    pub fn LoadLibraryW(n: *const u16) -> H;
}
#[link(name = "dwmapi")]
extern "system" {
    pub fn DwmSetWindowAttribute(h: H, a: u32, v: *const c_void, n: u32) -> i32;
}
#[link(name = "advapi32")]
extern "system" {
    pub fn RegGetValueW(k: isize, sub: *const u16, v: *const u16, f: u32, t: *mut u32, d: *mut c_void, n: *mut u32) -> i32;
}
#[link(name = "comdlg32")]
extern "system" {
    pub fn GetOpenFileNameW(o: *mut OpenFile) -> i32;
    pub fn GetSaveFileNameW(o: *mut OpenFile) -> i32;
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Whether Windows is set to dark apps.
pub fn system_dark() -> bool {
    let (mut v, mut n) = (1u32, 4u32);
    unsafe {
        RegGetValueW(
            0x8000_0001u32 as i32 as isize,
            wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize").as_ptr(),
            wide("AppsUseLightTheme").as_ptr(),
            0x10,
            std::ptr::null_mut(),
            &mut v as *mut u32 as *mut c_void,
            &mut n,
        );
    }
    v == 0
}

/// Makes the title bar and context menus follow the theme.
pub fn apply_dark(h: H, dark: bool) {
    unsafe {
        let v = dark as i32;
        DwmSetWindowAttribute(h, 20, &v as *const i32 as *const c_void, 4);
        // Menus have no documented switch; these ordinals exist since Windows 10 1903.
        let m = LoadLibraryW(wide("uxtheme.dll").as_ptr());
        let (mode, flush) = (GetProcAddress(m, 135 as *const u8), GetProcAddress(m, 136 as *const u8));
        if !mode.is_null() && !flush.is_null() {
            let mode: extern "system" fn(i32) -> i32 = std::mem::transmute(mode);
            let flush: extern "system" fn() = std::mem::transmute(flush);
            mode(if dark { 2 } else { 3 });
            flush();
        }
    }
}

pub fn clipboard_get(h: H) -> Option<String> {
    unsafe {
        if OpenClipboard(h) == 0 {
            return None;
        }
        let d = GetClipboardData(13);
        let mut out = None;
        if d != 0 {
            let p = GlobalLock(d);
            if !p.is_null() {
                let all = std::slice::from_raw_parts(p, GlobalSize(d) / 2);
                let n = all.iter().position(|c| *c == 0).unwrap_or(all.len());
                out = Some(String::from_utf16_lossy(&all[..n]));
                GlobalUnlock(d);
            }
        }
        CloseClipboard();
        out
    }
}
pub fn clipboard_set(h: H, s: &str) -> bool {
    let w = wide(s);
    unsafe {
        if OpenClipboard(h) == 0 {
            return false;
        }
        EmptyClipboard();
        let m = GlobalAlloc(2, w.len() * 2);
        let mut ok = false;
        if m != 0 {
            let p = GlobalLock(m);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                GlobalUnlock(m);
                ok = SetClipboardData(13, m) != 0;
            }
            if !ok {
                GlobalFree(m);
            }
        }
        CloseClipboard();
        ok
    }
}

pub fn message(h: H, text: &str, flags: u32) -> i32 {
    unsafe { MessageBoxW(h, wide(text).as_ptr(), wide("DataArc").as_ptr(), flags) }
}

/// Asks for an .sql file to open or save.
pub fn ask_file(h: H, save: bool, suggest: &str) -> Option<std::path::PathBuf> {
    let filter = wide("SQL files (*.sql)\0*.sql\0All files\0*.*\0");
    let mut buf = vec![0u16; 4096];
    for (d, s) in buf.iter_mut().zip(suggest.encode_utf16()) {
        *d = s;
    }
    let ext = wide("sql");
    let mut o: OpenFile = unsafe { std::mem::zeroed() };
    o.size = std::mem::size_of::<OpenFile>() as u32;
    o.owner = h;
    o.filter = filter.as_ptr();
    o.file = buf.as_mut_ptr();
    o.max_file = buf.len() as u32;
    o.def_ext = ext.as_ptr();
    // Explorer style, keep the current directory; must exist, or ask before overwriting.
    o.flags = 0x80000 | 0x8 | if save { 0x2 } else { 0x1000 | 0x800 | 0x4 };
    let ok = unsafe { if save { GetSaveFileNameW(&mut o) } else { GetOpenFileNameW(&mut o) } };
    let n = buf.iter().position(|c| *c == 0)?;
    (ok != 0).then(|| {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&buf[..n]).into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "user32")]
    extern "system" {
        fn CreateWindowStationW(name: *const u16, f: u32, access: u32, sa: *const c_void) -> H;
        fn SetProcessWindowStation(s: H) -> i32;
    }

    #[test]
    fn clipboard_round_trip() {
        // A window station of our own has another clipboard, so the user's stays as it is.
        let s = unsafe { CreateWindowStationW(std::ptr::null(), 0, 0x37F, std::ptr::null()) };
        if s == 0 || unsafe { SetProcessWindowStation(s) } == 0 {
            panic!("no private window station: {}", std::io::Error::last_os_error());
        }
        // Processes of one session share this station, so there may be text from earlier.
        for text in ["other", "id\tname\r\n1\tZoë 日本 😀"] {
            assert!(clipboard_set(0, text));
            assert_eq!(clipboard_get(0).as_deref(), Some(text));
        }
    }
}
