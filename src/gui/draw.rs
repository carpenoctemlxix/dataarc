//! Drawing helpers on top of GDI: colours, fonts, text, and small antialiased icons.

use super::win::*;
use std::collections::HashMap;

pub struct Theme {
    pub dark: bool,
    pub back: u32,
    pub chrome: u32,
    pub border: u32,
    pub text: u32,
    pub dim: u32,
    pub accent: u32,
    pub hover: u32,
    pub select: u32,
    pub select_idle: u32,
    pub line: u32,
    pub thumb: u32,
    pub thumb_hot: u32,
    pub keyword: u32,
    pub function: u32,
    pub string: u32,
    pub number: u32,
    pub comment: u32,
    pub error: u32,
    pub warn: u32,
    pub good: u32,
}

/// From 0xRRGGBB to the order Windows uses.
const fn c(rgb: u32) -> u32 {
    (rgb & 0xFF) << 16 | (rgb & 0xFF00) | rgb >> 16
}

pub const LIGHT: Theme = Theme {
    dark: false,
    back: c(0xFFFFFF),
    chrome: c(0xF4F5F7),
    border: c(0xDCDFE4),
    text: c(0x1F2430),
    dim: c(0x6A7280),
    accent: c(0x1F6FB5),
    hover: c(0xE6E9EE),
    select: c(0xCDE2F6),
    select_idle: c(0xE3E6EB),
    line: c(0xEEF0F3),
    thumb: c(0xC6CAD1),
    thumb_hot: c(0x9EA4AE),
    keyword: c(0x0B57B7),
    function: c(0x8A3FA0),
    string: c(0xA8361F),
    number: c(0x0A7A55),
    comment: c(0x71806F),
    error: c(0xC4281C),
    warn: c(0xA35F00),
    good: c(0x1E8449),
};
pub const DARK: Theme = Theme {
    dark: true,
    back: c(0x1D1F23),
    chrome: c(0x26292E),
    border: c(0x383C43),
    text: c(0xDDE1E7),
    dim: c(0x8D95A1),
    accent: c(0x3F8FD9),
    hover: c(0x33373E),
    select: c(0x264F78),
    select_idle: c(0x383D45),
    line: c(0x2A2D33),
    thumb: c(0x4A4F58),
    thumb_hot: c(0x6C7380),
    keyword: c(0x6CB2F5),
    function: c(0xD0A3E8),
    string: c(0xE39A78),
    number: c(0x7FCBA4),
    comment: c(0x7C8B7A),
    error: c(0xF2766B),
    warn: c(0xE3B25B),
    good: c(0x6CC48C),
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Font {
    Ui,
    Bold,
    Italic,
    Small,
    Mono,
}
#[derive(Clone, Copy, PartialEq)]
pub enum Align {
    Left,
    Center,
    Right,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Icon {
    Play,
    Stop,
    Plus,
    Refresh,
    Right,
    Down,
    Close,
    Database,
    Table,
    Column,
    Key,
    Index,
    View,
    Link,
    Check,
    Open,
    Save,
}

/// Whether a point of the 16 by 16 grid belongs to an icon.
fn inside(i: Icon, x: f32, y: f32) -> bool {
    let rect = |l: f32, t: f32, r: f32, b: f32| x >= l && x <= r && y >= t && y <= b;
    let frame = |l: f32, t: f32, r: f32, b: f32, w: f32| rect(l, t, r, b) && !(x > l + w && x < r - w && y > t + w && y < b - w);
    let stroke = |x0: f32, y0: f32, x1: f32, y1: f32, w: f32| {
        let (dx, dy) = (x1 - x0, y1 - y0);
        let t = (((x - x0) * dx + (y - y0) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        (x - x0 - t * dx).hypot(y - y0 - t * dy) <= w / 2.0
    };
    let ring = |cx: f32, cy: f32, r: f32, w: f32| ((x - cx).hypot(y - cy) - r).abs() <= w / 2.0;
    // Outline of a flat ellipse, in units of roughly constant thickness.
    let oval = |cy: f32| {
        let d = ((x - 8.0) / 5.0).hypot((y - cy) / 2.0);
        (d - 1.0).abs() <= if (x - 8.0).abs() > 4.0 { 0.13 } else { 0.28 }
    };
    match i {
        Icon::Play => x >= 4.5 && (y - 8.0).abs() <= (13.0 - x) * 0.62,
        Icon::Stop => rect(4.0, 4.0, 12.0, 12.0),
        Icon::Plus => rect(7.3, 3.0, 8.7, 13.0) || rect(3.0, 7.3, 13.0, 8.7),
        Icon::Refresh => (ring(8.0, 8.0, 4.8, 1.4) && !(x > 8.0 && y < 8.0 && y > 3.2 + (x - 8.0) * 0.55)) || (y >= 0.8 && y <= 6.0 && x >= 7.6 && (y - 3.3).abs() <= (11.2 - x) * 0.75),
        Icon::Right => stroke(6.2, 4.2, 10.0, 8.0, 1.4) || stroke(10.0, 8.0, 6.2, 11.8, 1.4),
        Icon::Down => stroke(4.2, 6.2, 8.0, 10.0, 1.4) || stroke(8.0, 10.0, 11.8, 6.2, 1.4),
        Icon::Close => stroke(4.4, 4.4, 11.6, 11.6, 1.2) || stroke(11.6, 4.4, 4.4, 11.6, 1.2),
        Icon::Database => {
            oval(3.8) || (rect(2.4, 3.8, 3.6, 12.2) || rect(12.4, 3.8, 13.6, 12.2)) || (y >= 8.0 && oval(8.0)) || (y >= 12.2 && oval(12.2))
        }
        Icon::Table => frame(2.0, 3.0, 14.0, 13.0, 1.1) || rect(2.0, 3.0, 14.0, 5.6) || rect(2.0, 8.8, 14.0, 9.7) || rect(6.0, 5.0, 6.9, 13.0),
        Icon::Column => frame(5.4, 3.0, 10.6, 13.0, 1.1) || rect(5.4, 3.0, 10.6, 5.2),
        Icon::Key => ring(5.4, 8.0, 2.5, 1.5) || rect(7.9, 7.3, 14.0, 8.7) || rect(11.0, 8.0, 12.2, 11.0) || rect(13.0, 8.0, 14.0, 10.4),
        Icon::Index => rect(3.0, 3.6, 13.0, 4.9) || rect(3.0, 7.3, 10.4, 8.6) || rect(3.0, 11.0, 7.4, 12.3),
        // A table seen through a second frame.
        Icon::View => frame(2.0, 2.6, 11.0, 10.4, 1.1) || rect(2.0, 2.6, 11.0, 4.6) || rect(12.6, 5.6, 13.7, 13.4) || rect(5.0, 12.3, 13.7, 13.4),
        Icon::Link => rect(2.0, 7.4, 11.0, 8.6) || (x >= 9.0 && x <= 14.0 && (y - 8.0).abs() <= (14.0 - x) * 0.8),
        Icon::Check => {
            let line = |x0: f32, y0: f32, x1: f32, y1: f32| {
                let (dx, dy) = (x1 - x0, y1 - y0);
                let k = (((x - x0) * dx + (y - y0) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
                (x - x0 - k * dx).hypot(y - y0 - k * dy) <= 0.8
            };
            line(3.2, 8.4, 6.6, 11.8) || line(6.6, 11.8, 12.8, 4.6)
        }
        Icon::Open => {
            (frame(2.0, 4.4, 14.0, 12.8, 1.2) || rect(2.0, 3.0, 7.0, 5.4)) && !(rect(3.2, 4.3, 5.8, 4.5))
        }
        Icon::Save => (frame(2.6, 2.6, 13.4, 13.4, 1.2) && x - y < 9.6) || rect(5.0, 2.6, 10.4, 6.0) || frame(4.8, 8.4, 11.2, 13.4, 1.1),
    }
}

/// Coverage of each pixel of an icon, 0 to 255.
fn icon_mask(i: Icon, size: i32) -> Vec<u8> {
    const N: i32 = 6;
    let k = 16.0 / (size * N) as f32;
    let mut out = Vec::with_capacity((size * size) as usize);
    for y in 0..size {
        for x in 0..size {
            let mut n = 0;
            for sy in 0..N {
                for sx in 0..N {
                    n += inside(i, ((x * N + sx) as f32 + 0.5) * k, ((y * N + sy) as f32 + 0.5) * k) as i32;
                }
            }
            out.push((n * 255 / (N * N)) as u8);
        }
    }
    out
}

/// Fonts and icon bitmaps for one display scale.
pub struct Assets {
    pub dpi: i32,
    fonts: HashMap<Font, H>,
    icons: HashMap<(Icon, i32, u32), H>,
    brushes: HashMap<u32, H>,
    pub dc: H,
    /// Cell size of the fixed width font.
    pub cell: (i32, i32),
}

impl Assets {
    pub fn new(dpi: i32) -> Assets {
        unsafe {
            let dc = CreateCompatibleDC(0);
            SetBkMode(dc, 1);
            let mut fonts = HashMap::new();
            for (f, face, size, weight, italic) in [
                (Font::Ui, "Segoe UI", 12.0, 400, 0),
                (Font::Bold, "Segoe UI", 12.0, 600, 0),
                (Font::Italic, "Segoe UI", 12.0, 400, 1),
                (Font::Small, "Segoe UI", 11.0, 400, 0),
                (Font::Mono, "Consolas", 14.0, 400, 0),
            ] {
                let h = -(size * dpi as f32 / 96.0_f32).round() as i32;
                fonts.insert(f, CreateFontW(h, 0, 0, 0, weight, italic, 0, 0, 1, 0, 0, 5, 0, wide(face).as_ptr()));
            }
            SelectObject(dc, fonts[&Font::Mono]);
            let mut t = TextMetric::default();
            GetTextMetricsW(dc, &mut t);
            let mut a = Assets { dpi, fonts, icons: HashMap::new(), brushes: HashMap::new(), dc, cell: (t.ave_width, t.height + 4 * dpi / 96) };
            a.cell.0 = a.measure("0000000000", Font::Mono) / 10;
            a
        }
    }
    pub fn s(&self, v: i32) -> i32 {
        (v * self.dpi + 48) / 96
    }
    pub fn measure(&self, s: &str, f: Font) -> i32 {
        let w: Vec<u16> = s.encode_utf16().collect();
        let mut p = Point::default();
        unsafe {
            SelectObject(self.dc, self.fonts[&f]);
            GetTextExtentPoint32W(self.dc, w.as_ptr(), w.len() as i32, &mut p);
        }
        p.x
    }
    pub fn fill(&mut self, r: Rect, color: u32) {
        if r.w() <= 0 || r.h() <= 0 {
            return;
        }
        let b = *self.brushes.entry(color).or_insert_with(|| unsafe { CreateSolidBrush(color) });
        unsafe { FillRect(self.dc, &r, b) };
    }
    pub fn frame(&mut self, r: Rect, color: u32) {
        self.fill(Rect { b: r.t + 1, ..r }, color);
        self.fill(Rect { t: r.b - 1, ..r }, color);
        self.fill(Rect { r: r.l + 1, ..r }, color);
        self.fill(Rect { l: r.r - 1, ..r }, color);
    }
    /// One line of text, centred vertically, shortened with an ellipsis if needed.
    pub fn text(&self, r: Rect, s: &str, f: Font, color: u32, align: Align) {
        if r.w() <= 0 || s.is_empty() {
            return;
        }
        let w: Vec<u16> = s.encode_utf16().collect();
        let a = match align {
            Align::Left => 0,
            Align::Center => 1,
            Align::Right => 2,
        };
        let mut r = r;
        unsafe {
            SelectObject(self.dc, self.fonts[&f]);
            SetTextColor(self.dc, color);
            // Single line, vertical centre, no prefix characters, end ellipsis.
            DrawTextW(self.dc, w.as_ptr(), w.len() as i32, &mut r, a | 0x4 | 0x20 | 0x800 | 0x8000);
        }
    }
    /// Text in fixed cells, clipped to `clip`. `dx` holds the advance of every code unit.
    pub fn cells(&self, x: i32, y: i32, clip: Rect, w: &[u16], dx: &[i32], color: u32) {
        unsafe {
            SelectObject(self.dc, self.fonts[&Font::Mono]);
            SetTextColor(self.dc, color);
            ExtTextOutW(self.dc, x, y, 4, &clip, w.as_ptr(), w.len() as u32, dx.as_ptr());
        }
    }
    /// Draws an icon centred in `r`.
    pub fn icon(&mut self, r: Rect, i: Icon, color: u32) {
        let n = self.s(16);
        let bmp = *self.icons.entry((i, n, color)).or_insert_with(|| {
            let info = BitmapInfo { size: 40, w: n, h: -n, planes: 1, bits: 32, compression: 0, rest: [0; 5], colors: [0] };
            let mut bits = std::ptr::null_mut();
            unsafe {
                let b = CreateDIBSection(0, &info, 0, &mut bits, 0, 0);
                if b != 0 {
                    for (k, a) in icon_mask(i, n).into_iter().enumerate() {
                        // Colour multiplied by coverage, blue in the lowest byte.
                        let ch = |s: u32| (color >> s & 0xFF) * a as u32 / 255;
                        *bits.add(k) = (a as u32) << 24 | ch(0) << 16 | ch(8) << 8 | ch(16);
                    }
                }
                b
            }
        });
        unsafe {
            let src = CreateCompatibleDC(self.dc);
            let old = SelectObject(src, bmp);
            GdiAlphaBlend(self.dc, r.l + (r.w() - n) / 2, r.t + (r.h() - n) / 2, n, n, src, 0, 0, n, n, 0x01FF_0000);
            SelectObject(src, old);
            DeleteDC(src);
        }
    }
}
impl Drop for Assets {
    fn drop(&mut self) {
        unsafe {
            DeleteDC(self.dc);
            for o in self.fonts.values().chain(self.icons.values()).chain(self.brushes.values()) {
                DeleteObject(*o);
            }
        }
    }
}

impl Assets {
    /// Fixed width text that ends at the right border of `r`.
    pub fn cells_right(&self, s: &str, r: Rect, color: u32, cw: i32) {
        let w: Vec<u16> = s.encode_utf16().collect();
        let dx = vec![cw; w.len()];
        self.cells(r.r - w.len() as i32 * cw, r.t, r, &w, &dx, color);
    }
}
