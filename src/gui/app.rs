//! Window, layout, painting, input.

use super::draw::*;
use super::editor::*;
use super::grid::Grid;
use super::tree::*;
use super::win::*;
use super::work::*;
use dataarc_engine::engine::Engine;
use dataarc_engine::sql::parser::quote;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BLINK: usize = 1;
const CLOCK: usize = 2;
const SCROLL: usize = 3;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Focus {
    Tree,
    Editor,
    Output,
}
#[derive(Clone, Copy, PartialEq, Debug)]
enum Bar {
    TreeV,
    EditV,
    EditH,
    OutV,
    OutH,
}
/// What is under the mouse.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Hot {
    None,
    Execute,
    Stop,
    New,
    Open,
    Save,
    Database,
    Refresh,
    Tab(usize),
    TabClose(usize),
    View(usize),
    TreeRow(usize),
    TreeArea,
    Bar(Bar),
    TreeSplit,
    PaneSplit,
    ColBorder(usize),
    Editor,
    Output,
}
#[derive(Clone, Copy, PartialEq)]
enum Drag {
    None,
    TreeSplit,
    PaneSplit,
    Text(Focus),
    Cells,
    Columns,
    Width { col: usize, from: i32, was: i32 },
    /// A scroll bar, and where on its thumb the mouse took hold.
    Thumb(Bar, i32),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Cmd {
    Execute,
    Stop,
    New,
    Open,
    Save,
    CloseTab(u64),
    CloseTabNow(u64),
    PickDatabase,
    UseDatabase(usize),
    Refresh,
    OpenTable(usize),
    ScriptTable(usize),
    NewIn(usize),
    Cut,
    Copy,
    CopyHeaders,
    Paste,
    SelectAll,
}

/// Things that run their own message loop and therefore happen after the event.
enum Later {
    Menu(Vec<(Option<Cmd>, String, bool)>, Point),
    AskOpen,
    AskSave(u64),
    AskClose(u64),
    AskQuit,
    /// Move the window, for a display with another scale.
    Place(Rect),
}

struct Tab {
    id: u64,
    title: String,
    file: Option<PathBuf>,
    editor: Editor,
    worker: Worker,
    db: Option<String>,
    running: Option<Instant>,
    /// Where the executed text began, to place errors.
    origin: Pos,
    grids: Vec<Grid>,
    messages: Editor,
    /// Shown result; the messages come after the last grid.
    view: usize,
    ran: bool,
    failed: bool,
    canceled: bool,
    elapsed: Duration,
    in_txn: bool,
}

struct App {
    hwnd: H,
    a: Assets,
    t: &'static Theme,
    size: (i32, i32),
    engine: Arc<Engine>,
    notify: Notify,
    rx: Receiver<Reply>,
    explorer: Sender<BTreeSet<String>>,
    tree: Tree,
    tabs: Vec<Tab>,
    cur: usize,
    next_id: u64,
    next_title: usize,
    focus: Focus,
    active: bool,
    hot: Hot,
    drag: Drag,
    mouse: (i32, i32),
    /// Width of the tree in unscaled pixels, and the editor's share of the height.
    tree_w: i32,
    split: f32,
    caret_on: bool,
    click: (Instant, i32, i32, u32),
    surrogate: Option<u16>,
    note: Option<String>,
    back: (H, i32, i32),
    look: Look,
}

struct Layout {
    toolbar: Rect,
    tree_head: Rect,
    tree: Rect,
    strip: Rect,
    editor: Rect,
    views: Rect,
    out: Rect,
    status: Rect,
}
struct BarGeo {
    track: Rect,
    thumb: Rect,
    vertical: bool,
    page: f64,
    total: f64,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}
/// Runs `f` on the app unless an outer call is already using it.
fn with<T>(f: impl FnOnce(&mut App) -> T) -> Option<T> {
    APP.with(|a| a.try_borrow_mut().ok()?.as_mut().map(f))
}

fn key_down(k: i32) -> bool {
    unsafe { GetKeyState(k) < 0 }
}

/// Set from the command line; everything else follows the system.
pub struct Look {
    pub dark: Option<bool>,
    /// Percent.
    pub scale: i32,
}

pub fn run(data: &Path, files: &[PathBuf], look: Look) -> i32 {
    let engine = match Engine::open(data) {
        Ok(e) => e,
        Err(e) => {
            message(0, &format!("Cannot open the data folder {}.\n\n{e}", data.display()), 0x10);
            return 1;
        }
    };
    unsafe {
        SetProcessDpiAwarenessContext(-4);
        let inst = GetModuleHandleW(std::ptr::null());
        let name = wide("DataArcWindow");
        let icon = LoadIconW(inst, 1);
        let class = WndClass {
            size: std::mem::size_of::<WndClass>() as u32,
            style: 0,
            proc: wndproc,
            cls_extra: 0,
            wnd_extra: 0,
            instance: inst,
            icon,
            cursor: 0,
            background: 0,
            menu: std::ptr::null(),
            name: name.as_ptr(),
            icon_small: icon,
        };
        RegisterClassExW(&class);
        const DEFAULT: i32 = i32::MIN;
        let hwnd = CreateWindowExW(0, name.as_ptr(), wide("DataArc").as_ptr(), 0x00CF_0000, DEFAULT, DEFAULT, DEFAULT, DEFAULT, 0, 0, inst, std::ptr::null());
        if hwnd == 0 {
            message(0, "Cannot create the window.", 0x10);
            return 1;
        }
        let dpi = GetDpiForWindow(hwnd) as i32 * look.scale / 100;
        let dark = look.dark.unwrap_or_else(system_dark);
        apply_dark(hwnd, dark);
        // A comfortable size that fits the screen's work area.
        let mut area = Rect::default();
        SystemParametersInfoW(0x30, 0, &mut area as *mut Rect as *mut _, 0);
        let (w, h) = ((1240 * dpi / 96).min(area.w()), (800 * dpi / 96).min(area.h()));
        SetWindowPos(hwnd, 0, area.l + (area.w() - w) / 2, area.t + (area.h() - h) / 2, w, h, 0x14);
        let mut r = Rect::default();
        GetClientRect(hwnd, &mut r);
        let (tx, rx) = channel();
        let notify = Notify { hwnd, tx };
        let mut app = App {
            hwnd,
            a: Assets::new(dpi),
            t: if dark { &DARK } else { &LIGHT },
            size: (r.w(), r.h()),
            explorer: explorer(engine.clone(), notify.clone()),
            engine: engine.clone(),
            notify,
            rx,
            tree: Tree::default(),
            tabs: vec![],
            cur: 0,
            next_id: 1,
            next_title: 1,
            focus: Focus::Editor,
            active: true,
            hot: Hot::None,
            drag: Drag::None,
            mouse: (-1, -1),
            tree_w: 270,
            split: 0.42,
            caret_on: true,
            click: (Instant::now(), 0, 0, 0),
            surrogate: None,
            note: None,
            back: (0, 0, 0),
            look,
        };
        for f in files {
            app.open_file(f);
        }
        if app.tabs.is_empty() {
            app.new_tab(None, "", None);
        }
        app.refresh_tree();
        APP.with(|a| *a.borrow_mut() = Some(app));
        SetTimer(hwnd, BLINK, GetCaretBlinkTime().clamp(200, 5000), 0);
        ShowWindow(hwnd, 1);
        let mut m = Msg::default();
        while GetMessageW(&mut m, 0, 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    // End all sessions before the engine writes its final checkpoint.
    let app = APP.with(|a| a.borrow_mut().take());
    if let Some(mut app) = app {
        app.tabs.iter_mut().for_each(|t| t.worker.stop());
        app.tabs.iter_mut().for_each(|t| t.worker.join());
    }
    engine.close();
    0
}

unsafe extern "system" fn wndproc(h: H, m: u32, w: usize, l: isize) -> isize {
    if m == 0x0002 {
        PostQuitMessage(0);
        return 0;
    }
    match with(|a| a.event(m, w, l)) {
        Some((r, later)) => {
            if let Some(x) = later {
                modal(h, x);
            }
            r.unwrap_or_else(|| DefWindowProcW(h, m, w, l))
        }
        None => DefWindowProcW(h, m, w, l),
    }
}

fn command(h: H, c: Cmd) {
    if let Some(Some(x)) = with(|a| a.command(c)) {
        modal(h, x);
    }
}

fn modal(h: H, x: Later) {
    match x {
        Later::Menu(items, at) => unsafe {
            let m = CreatePopupMenu();
            for (i, (cmd, text, on)) in items.iter().enumerate() {
                match cmd {
                    None => AppendMenuW(m, 0x800, 0, std::ptr::null()),
                    Some(_) => AppendMenuW(m, if *on { 0x8 } else { 0 }, i + 1, wide(&text.replace('&', "&&")).as_ptr()),
                };
            }
            let mut p = at;
            ClientToScreen(h, &mut p);
            // Return the choice instead of posting it.
            let k = TrackPopupMenu(m, 0x100 | 0x2, p.x, p.y, 0, h, std::ptr::null());
            DestroyMenu(m);
            if k > 0 {
                if let Some(c) = items[k as usize - 1].0 {
                    command(h, c);
                }
            }
        },
        Later::Place(r) => {
            unsafe { SetWindowPos(h, 0, r.l, r.t, r.w(), r.h(), 0x14) };
        }
        Later::AskOpen => {
            if let Some(f) = ask_file(h, false, "") {
                with(|a| a.open_file(&f));
            }
        }
        Later::AskSave(id) => {
            save(h, id, true);
        }
        Later::AskClose(id) => {
            if may_close(h, id) {
                command(h, Cmd::CloseTabNow(id));
            }
        }
        Later::AskQuit => {
            let ids: Vec<u64> = with(|a| a.tabs.iter().map(|t| t.id).collect()).unwrap_or_default();
            if ids.into_iter().all(|id| may_close(h, id)) {
                unsafe { DestroyWindow(h) };
            }
        }
    }
}

/// Saves a tab, asking for a name if it has none. Returns whether it was saved.
fn save(h: H, id: u64, shown: bool) -> bool {
    let Some(Some((file, title, text))) = with(|a| a.tab_by_id(id).map(|t| (t.file.clone(), t.title.clone(), t.editor.text()))) else { return false };
    let Some(path) = file.or_else(|| ask_file(h, true, &format!("{}.sql", title.trim_end_matches(".sql")))) else { return false };
    match std::fs::write(&path, text.replace('\n', "\r\n")) {
        Ok(()) => {
            with(|a| {
                if let Some(t) = a.tab_by_id(id) {
                    t.title = file_title(&path);
                    t.file = Some(path);
                    t.editor.dirty = false;
                }
                if shown {
                    a.note = Some("Saved".into());
                }
                a.redraw();
            });
            true
        }
        Err(e) => {
            message(h, &format!("Cannot save {}.\n\n{e}", path.display()), 0x10);
            false
        }
    }
}

fn may_close(h: H, id: u64) -> bool {
    let Some(Some((title, busy, txn, dirty))) = with(|a| {
        let i = a.tabs.iter().position(|t| t.id == id)?;
        let t = &a.tabs[i];
        let r = (t.title.clone(), t.running.is_some(), t.in_txn, t.editor.dirty && !t.editor.text().trim().is_empty());
        if r.1 || r.2 || r.3 {
            a.cur = i;
            a.redraw();
        }
        Some(r)
    }) else {
        return true;
    };
    if busy && message(h, &format!("{title} is still running. Stop it and close?"), 0x4 | 0x30) != 6 {
        return false;
    }
    if txn && message(h, &format!("{title} has an open transaction. Closing rolls it back.\n\nClose anyway?"), 0x4 | 0x30) != 6 {
        return false;
    }
    if dirty {
        return match message(h, &format!("Save changes to {title}?"), 0x3 | 0x30) {
            6 => save(h, id, false),
            7 => true,
            _ => false,
        };
    }
    true
}

fn file_title(p: &Path) -> String {
    p.file_name().map_or("query".into(), |n| n.to_string_lossy().into_owned())
}

/// The query behind a table's row list.
fn select_top(t: &TableInfo) -> String {
    if t.cols.is_empty() {
        return format!("SELECT TOP 1000 *\n  FROM {};", quote(&t.name));
    }
    let cols: Vec<String> = t.cols.iter().map(|c| quote(&c.name)).collect();
    format!("SELECT TOP 1000\n       {}\n  FROM {};", cols.join(",\n       "), quote(&t.name))
}

fn duration(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1e3;
    if ms < 100.0 {
        format!("{ms:.1} ms")
    } else if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else if ms < 60_000.0 {
        format!("{:.2} s", ms / 1e3)
    } else {
        format!("{}:{:02} min", d.as_secs() / 60, d.as_secs() % 60)
    }
}

impl App {
    fn redraw(&self) {
        unsafe { InvalidateRect(self.hwnd, std::ptr::null(), 0) };
    }
    fn s(&self, v: i32) -> i32 {
        self.a.s(v)
    }
    fn tab(&mut self) -> &mut Tab {
        &mut self.tabs[self.cur]
    }
    fn tab_by_id(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    // ------------------------------------------------------------ tabs and queries

    fn new_tab(&mut self, db: Option<String>, text: &str, title: Option<String>) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        let title = title.unwrap_or_else(|| {
            self.next_title += 1;
            format!("Query {}", self.next_title - 1)
        });
        let worker = Worker::new(id, self.engine.clone(), self.notify.clone());
        let mut messages = Editor::new("");
        messages.readonly = true;
        let tab = Tab {
            id,
            title,
            file: None,
            editor: Editor::new(text),
            worker,
            db: None,
            running: None,
            origin: Pos::default(),
            grids: vec![],
            messages,
            view: 0,
            ran: false,
            failed: false,
            canceled: false,
            elapsed: Duration::ZERO,
            in_txn: false,
        };
        if let Some(d) = db {
            tab.worker.send(Job::Use(d));
        }
        let at = if self.tabs.is_empty() { 0 } else { self.cur + 1 };
        self.tabs.insert(at, tab);
        self.cur = at;
        self.focus = Focus::Editor;
        self.note = None;
        self.redraw();
        at
    }
    /// The database a new tab should start in.
    fn default_db(&self) -> Option<String> {
        let tab = self.tabs.get(self.cur).and_then(|t| t.db.clone());
        let sel = self.tree.sel.and_then(|i| self.tree.rows.get(i)).map(|r| r.db.clone()).filter(|d| !d.is_empty());
        tab.or(sel).or(if self.tree.names.len() == 1 { Some(self.tree.names[0].clone()) } else { None })
    }
    fn open_file(&mut self, f: &Path) {
        let text = match std::fs::read(f) {
            Ok(b) if b.starts_with(&[0xFF, 0xFE]) => String::from_utf16_lossy(&b[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()),
            // Files that are not UTF-8 come from older editors and are read as Latin-1.
            Ok(b) => String::from_utf8(b).unwrap_or_else(|e| e.into_bytes().iter().map(|b| *b as char).collect()),
            Err(e) => {
                self.note = Some(format!("Cannot open {}: {e}", f.display()));
                self.redraw();
                return;
            }
        };
        let db = self.default_db();
        self.new_tab(db, text.trim_start_matches('\u{feff}'), Some(file_title(f)));
        self.tab().file = Some(f.to_path_buf());
    }

    fn execute(&mut self, use_db: Option<String>) {
        let t = self.tab();
        if t.running.is_some() {
            return;
        }
        let (sql, origin) = if t.editor.has_selection() { (t.editor.selected(), t.editor.selection().0) } else { (t.editor.text(), Pos::default()) };
        if sql.trim().is_empty() {
            return;
        }
        t.origin = origin;
        t.running = Some(Instant::now());
        t.editor.error = None;
        t.worker.send(match use_db {
            Some(d) => Job::RunIn(d, sql),
            None => Job::Run(sql),
        });
        self.note = None;
        unsafe { SetTimer(self.hwnd, CLOCK, 100, 0) };
        self.redraw();
    }

    fn finished(&mut self, id: u64, f: Finished) {
        let App { a, tabs, focus, cur, .. } = self;
        let Some(i) = tabs.iter().position(|t| t.id == id) else { return };
        let t = &mut tabs[i];
        t.db = f.db;
        t.in_txn = f.in_txn;
        if f.switched && f.error.is_none() {
            return;
        }
        if !f.switched {
            t.running = None;
        }
        t.elapsed = f.elapsed;
        t.ran = true;
        t.failed = f.error.is_some();
        t.canceled = f.canceled;
        let mut m = f.messages;
        if let Some((text, pos)) = f.error {
            let place = pos.map(|p| t.editor.advance(t.origin, p));
            if let Some(p) = place {
                m += &format!("Line {}: ", p.line + 1);
                t.editor.error = Some(p);
            }
            m += &format!("{text}\n");
            if f.in_txn {
                m += "The transaction is still open. The failed statement was undone.\n";
            }
        } else {
            m += &format!("Completed in {}\n", duration(f.elapsed));
        }
        t.messages.set_text(m.trim_end());
        t.grids = f.sets.into_iter().map(|s| Grid::new(s, a)).collect();
        t.view = if t.failed { t.grids.len() } else { 0 };
        if *focus == Focus::Output && i == *cur && t.grids.is_empty() {
            *focus = Focus::Editor;
        }
        if f.schema {
            self.refresh_tree();
        }
    }

    fn refresh_tree(&mut self) {
        let _ = self.explorer.send(self.tree.open.clone());
    }

    fn command(&mut self, c: Cmd) -> Option<Later> {
        self.redraw();
        match c {
            Cmd::Execute => self.execute(None),
            Cmd::Stop => {
                if self.tab().running.is_some() {
                    self.tab().worker.cancel();
                }
            }
            Cmd::New => {
                let db = self.default_db();
                self.new_tab(db, "", None);
            }
            Cmd::Open => return Some(Later::AskOpen),
            Cmd::Save => return Some(Later::AskSave(self.tab().id)),
            Cmd::CloseTab(id) => return Some(Later::AskClose(id)),
            Cmd::CloseTabNow(id) => {
                let i = self.tabs.iter().position(|t| t.id == id)?;
                if self.tabs.len() == 1 {
                    let db = self.default_db();
                    self.new_tab(db, "", None);
                }
                self.tabs.remove(i).worker.stop();
                if self.cur > i || self.cur >= self.tabs.len() {
                    self.cur = self.cur.saturating_sub(1);
                }
            }
            Cmd::PickDatabase => {
                let r = self.db_rect();
                let cur = self.tab().db.clone();
                let items: Vec<_> = self.tree.names.iter().enumerate().map(|(i, n)| (Some(Cmd::UseDatabase(i)), n.clone(), cur.as_ref() == Some(n))).collect();
                if !items.is_empty() {
                    return Some(Later::Menu(items, Point { x: r.l, y: r.b }));
                }
            }
            Cmd::UseDatabase(i) => {
                let name = self.tree.names.get(i)?.clone();
                if self.tab().running.is_none() {
                    self.tab().worker.send(Job::Use(name));
                }
            }
            Cmd::Refresh => self.refresh_tree(),
            Cmd::OpenTable(i) | Cmd::ScriptTable(i) => {
                let r = self.tree.rows.get(i)?.clone();
                let info = self.tree.find(&r.db, &r.table)?;
                let (top, script) = (select_top(info), info.script.clone());
                if c == Cmd::ScriptTable(i) {
                    self.new_tab(Some(r.db), &script, None);
                } else {
                    self.new_tab(None, &top, Some(r.table));
                    self.execute(Some(r.db));
                }
            }
            Cmd::NewIn(i) => {
                let db = self.tree.rows.get(i)?.db.clone();
                self.new_tab(Some(db), "", None);
            }
            Cmd::Cut | Cmd::Copy | Cmd::CopyHeaders => self.copy(c),
            Cmd::Paste => {
                if self.focus == Focus::Editor {
                    if let Some(s) = clipboard_get(self.hwnd) {
                        self.tab().editor.insert(&s);
                        self.reveal();
                    }
                }
            }
            Cmd::SelectAll => {
                let f = self.focus;
                let t = self.tab();
                match f {
                    Focus::Editor => t.editor.select_all(),
                    Focus::Output if t.view < t.grids.len() => t.grids[t.view].select_all(),
                    Focus::Output => t.messages.select_all(),
                    Focus::Tree => {}
                }
            }
        }
        None
    }

    fn copy(&mut self, c: Cmd) {
        let f = self.focus;
        let t = self.tab();
        let text = match f {
            Focus::Editor => t.editor.has_selection().then(|| t.editor.selected().replace('\n', "\r\n")),
            Focus::Output if t.view < t.grids.len() => match t.grids[t.view].copy(c == Cmd::CopyHeaders) {
                None if t.grids[t.view].cur.is_some() => {
                    self.note = Some("The selection is too large to copy".into());
                    None
                }
                s => s,
            },
            Focus::Output if t.messages.has_selection() => Some(t.messages.selected().replace('\n', "\r\n")),
            Focus::Output => Some(t.messages.text().replace('\n', "\r\n")),
            Focus::Tree => self.tree.sel.and_then(|i| self.tree.rows.get(i)).map(|r| r.text.clone()),
        };
        let Some(text) = text else { return };
        if !clipboard_set(self.hwnd, &text) {
            self.note = Some("The clipboard is in use by another program".into());
        } else if c == Cmd::Cut && f == Focus::Editor {
            self.tab().editor.insert("");
        }
    }

    // ------------------------------------------------------------ layout

    fn layout(&self) -> Layout {
        let (w, h) = self.size;
        let s = |v| self.a.s(v);
        let toolbar = Rect::new(0, 0, w, s(42));
        let status = Rect::new(0, (h - s(26)).max(toolbar.b), w, h);
        let tw = s(self.tree_w).min((w - s(300)).max(s(120)));
        let tree_head = Rect::new(0, toolbar.b, tw, toolbar.b + s(32));
        let tree = Rect::new(0, tree_head.b, tw, status.t);
        let strip = Rect::new(tw + 1, toolbar.b, w, toolbar.b + s(32));
        let room = (status.t - strip.b - s(32)).max(0);
        let top = ((room as f32 * self.split) as i32).clamp(s(60).min(room), (room - s(60)).max(s(60).min(room)));
        let editor = Rect::new(tw + 1, strip.b, w, strip.b + top);
        let views = Rect::new(tw + 1, editor.b, w, editor.b + s(32));
        let out = Rect::new(tw + 1, views.b, w, status.t);
        Layout { toolbar, tree_head, tree, strip, editor, views, out, status }
    }
    fn buttons(&self) -> [(Hot, Icon, &'static str, Rect); 5] {
        let mut x = self.s(8);
        [(Hot::Execute, Icon::Play, "Execute"), (Hot::Stop, Icon::Stop, "Stop"), (Hot::New, Icon::Plus, "New query"), (Hot::Open, Icon::Open, "Open"), (Hot::Save, Icon::Save, "Save")].map(
            |(h, i, t)| {
                if h == Hot::New {
                    x += self.s(13);
                }
                let w = self.a.measure(t, Font::Ui) + self.s(38);
                let r = Rect::new(x, self.s(7), x + w, self.s(35));
                x += w + self.s(2);
                (h, i, t, r)
            },
        )
    }
    fn db_rect(&self) -> Rect {
        let x = self.buttons()[4].3.r + self.s(85);
        Rect::new(x, self.s(8), x + self.s(200), self.s(34))
    }
    fn refresh_rect(&self, l: &Layout) -> Rect {
        let r = l.tree_head;
        Rect::new(r.r - self.s(30), r.t + self.s(4), r.r - self.s(6), r.b - self.s(4))
    }
    fn tab_rect(&self, i: usize, l: &Layout) -> Rect {
        let n = self.tabs.len() as i32;
        let w = (l.strip.w() / n).clamp(self.s(80), self.s(170));
        // Many tabs scroll so that the current one stays visible.
        let fit = (l.strip.w() / w).max(1);
        let first = (self.cur as i32 - fit + 1).max(0);
        let x = l.strip.l + (i as i32 - first) * w;
        Rect::new(x, l.strip.t, x + w, l.strip.b)
    }
    fn tab_close_rect(&self, r: Rect) -> Rect {
        Rect::new(r.r - self.s(26), r.t + self.s(7), r.r - self.s(8), r.b - self.s(7))
    }
    /// Labels and places of the result tabs. The last one is the messages.
    fn view_rects(&self, l: &Layout) -> Vec<(String, Rect)> {
        let t = &self.tabs[self.cur];
        if !t.ran {
            return vec![];
        }
        let n = t.grids.len();
        let mut v: Vec<String> = (1..=n).map(|i| if n == 1 { "Results".into() } else { format!("Result {i}") }).collect();
        v.push("Messages".into());
        let w: Vec<i32> = v.iter().map(|s| self.a.measure(s, Font::Ui) + self.s(24)).collect();
        let mut first = 0;
        while first < t.view && w[first..=t.view].iter().sum::<i32>() > l.views.w() - self.s(140) {
            first += 1;
        }
        let mut x = l.views.l + self.s(4) - w[..first].iter().sum::<i32>();
        v.into_iter()
            .zip(w)
            .map(|(s, w)| {
                let r = Rect::new(x, l.views.t, x + w, l.views.b);
                x += w;
                (s, r)
            })
            .collect()
    }
    fn bar_size(&self) -> i32 {
        self.s(12)
    }
    fn gutter(&self, e: &Editor) -> i32 {
        if e.readonly {
            return self.s(10);
        }
        (e.lines.len().to_string().len().max(2) as i32) * self.a.cell.0 + self.s(24)
    }
    /// Rows and columns of text that fit.
    fn text_view(&self, e: &Editor, r: Rect) -> (usize, usize) {
        let w = r.w() - self.gutter(e) - self.bar_size();
        let h = r.h() - self.s(4) - if e.width() as i32 * self.a.cell.0 > w { self.bar_size() } else { 0 };
        ((h / self.a.cell.1).max(1) as usize, (w / self.a.cell.0).max(1) as usize)
    }
    fn tree_row(&self) -> i32 {
        self.s(24)
    }
    /// The space of the grid without its scroll bars.
    fn grid_body(&self, g: &Grid, out: Rect) -> Rect {
        let n = self.bar_size();
        let r = Rect { r: out.r - n, ..out };
        if g.total_width() + g.row_head > r.w() { Rect { b: r.b - n, ..r } } else { r }
    }

    fn bar(&self, b: Bar) -> Option<BarGeo> {
        let l = self.layout();
        let t = &self.tabs[self.cur];
        let n = self.bar_size();
        let right = |r: Rect| Rect { l: r.r - n, ..r };
        let bottom = |r: Rect| Rect::new(r.l, r.b - n, r.r - n, r.b);
        let grid = t.grids.get(t.view);
        let text = |e: &Editor, r: Rect, vertical: bool| {
            let (rows, cols) = self.text_view(e, r);
            if vertical { (right(r), true, e.top as f64, rows as f64, e.lines.len() as f64) } else { (bottom(r), false, e.left as f64, cols as f64, e.width() as f64 + 2.0) }
        };
        let (track, vertical, pos, page, total) = match (b, grid) {
            (Bar::TreeV, _) => (right(l.tree), true, self.tree.top as f64, (l.tree.h() / self.tree_row()) as f64, self.tree.rows.len() as f64),
            (Bar::EditV, _) => text(&t.editor, l.editor, true),
            (Bar::EditH, _) => text(&t.editor, l.editor, false),
            (Bar::OutV, None) => text(&t.messages, l.out, true),
            (Bar::OutH, None) => text(&t.messages, l.out, false),
            (Bar::OutV, Some(g)) => {
                let body = self.grid_body(g, l.out);
                (Rect::new(l.out.r - n, body.t + Grid::head_height(&self.a), l.out.r, body.b), true, g.top as f64, g.visible_rows(body, &self.a) as f64, g.set.rows as f64)
            }
            (Bar::OutH, Some(g)) => {
                let body = self.grid_body(g, l.out);
                (Rect::new(body.l + g.row_head, body.b, body.r, body.b + n), false, g.left as f64, (body.w() - g.row_head) as f64, g.total_width() as f64)
            }
        };
        if page >= total || track.w() <= 0 || track.h() <= 0 {
            return None;
        }
        let len = if vertical { track.h() } else { track.w() } as f64;
        let size = (len * page / total).max(self.s(28) as f64).min(len);
        let at = (len - size) * (pos / (total - page)).clamp(0.0, 1.0);
        let thumb = if vertical {
            Rect::new(track.l, track.t + at as i32, track.r, track.t + (at + size) as i32)
        } else {
            Rect::new(track.l + at as i32, track.t, track.l + (at + size) as i32, track.b)
        };
        Some(BarGeo { track, thumb, vertical, page, total })
    }
    fn scroll_to(&mut self, b: Bar, pos: f64) {
        let max = self.bar(b).map_or(0.0, |g| (g.total - g.page).max(0.0));
        let v = pos.clamp(0.0, max).round();
        let t = &mut self.tabs[self.cur];
        let view = t.view;
        match (b, t.grids.get_mut(view)) {
            (Bar::TreeV, _) => self.tree.top = v as usize,
            (Bar::EditV, _) => t.editor.top = v as usize,
            (Bar::EditH, _) => t.editor.left = v as usize,
            (Bar::OutV, None) => t.messages.top = v as usize,
            (Bar::OutH, None) => t.messages.left = v as usize,
            (Bar::OutV, Some(g)) => g.top = v as usize,
            (Bar::OutH, Some(g)) => g.left = v as i32,
        }
        self.redraw();
    }
    fn scroll_by(&mut self, b: Bar, by: f64) {
        let t = &self.tabs[self.cur];
        let pos = match (b, t.grids.get(t.view)) {
            (Bar::TreeV, _) => self.tree.top as f64,
            (Bar::EditV, _) => t.editor.top as f64,
            (Bar::EditH, _) => t.editor.left as f64,
            (Bar::OutV, None) => t.messages.top as f64,
            (Bar::OutH, None) => t.messages.left as f64,
            (Bar::OutV, Some(g)) => g.top as f64,
            (Bar::OutH, Some(g)) => g.left as f64,
        };
        self.scroll_to(b, pos + by);
    }

    /// Scrolls the focused part so that its caret or selection is visible.
    fn reveal(&mut self) {
        let l = self.layout();
        self.caret_on = true;
        match self.focus {
            Focus::Editor => {
                let v = self.text_view(&self.tabs[self.cur].editor, l.editor);
                self.tab().editor.reveal(v.0, v.1);
            }
            Focus::Output => {
                let t = &self.tabs[self.cur];
                if let Some(g) = t.grids.get(t.view) {
                    let body = self.grid_body(g, l.out);
                    let App { tabs, cur, a, .. } = self;
                    let t = &mut tabs[*cur];
                    t.grids[t.view].reveal(body, a);
                } else {
                    let v = self.text_view(&t.messages, l.out);
                    self.tab().messages.reveal(v.0, v.1);
                }
            }
            Focus::Tree => {
                if let Some(i) = self.tree.sel {
                    let n = (l.tree.h() / self.tree_row()).max(1) as usize;
                    self.tree.top = self.tree.top.clamp((i + 1).saturating_sub(n), i);
                }
            }
        }
        self.redraw();
    }

    fn hit(&self, x: i32, y: i32) -> Hot {
        let l = self.layout();
        let edge = self.s(3);
        if l.toolbar.has(x, y) {
            if self.db_rect().has(x, y) {
                return Hot::Database;
            }
            return self.buttons().iter().find(|b| b.3.has(x, y)).map_or(Hot::None, |b| b.0);
        }
        if l.status.has(x, y) {
            return Hot::None;
        }
        if (x - l.tree.r).abs() <= edge {
            return Hot::TreeSplit;
        }
        if x < l.tree.r {
            if self.refresh_rect(&l).has(x, y) {
                return Hot::Refresh;
            }
            if y < l.tree.t {
                return Hot::None;
            }
            if self.bar(Bar::TreeV).is_some_and(|b| b.track.has(x, y)) {
                return Hot::Bar(Bar::TreeV);
            }
            let i = self.tree.top + ((y - l.tree.t) / self.tree_row()) as usize;
            return if i < self.tree.rows.len() { Hot::TreeRow(i) } else { Hot::TreeArea };
        }
        if l.strip.has(x, y) {
            for i in 0..self.tabs.len() {
                let r = self.tab_rect(i, &l);
                if r.has(x, y) {
                    return if self.tab_close_rect(r).has(x, y) { Hot::TabClose(i) } else { Hot::Tab(i) };
                }
            }
            return Hot::None;
        }
        if (y - l.views.t).abs() <= edge {
            return Hot::PaneSplit;
        }
        for b in [Bar::EditV, Bar::EditH, Bar::OutV, Bar::OutH] {
            if self.bar(b).is_some_and(|g| g.track.has(x, y)) {
                return Hot::Bar(b);
            }
        }
        if l.editor.has(x, y) {
            return Hot::Editor;
        }
        if l.views.has(x, y) {
            return self.view_rects(&l).iter().position(|(_, r)| r.has(x, y)).map_or(Hot::None, Hot::View);
        }
        let t = &self.tabs[self.cur];
        if let Some(g) = t.grids.get(t.view) {
            if let Some(c) = g.border_at(x, y, self.grid_body(g, l.out), &self.a) {
                return Hot::ColBorder(c);
            }
        }
        if t.ran { Hot::Output } else { Hot::None }
    }

    // ------------------------------------------------------------ input

    fn event(&mut self, m: u32, w: usize, l: isize) -> (Option<isize>, Option<Later>) {
        let (x, y) = (l as i16 as i32, (l >> 16) as i16 as i32);
        let mut later = None;
        match m {
            0x000F => self.paint(),
            0x0014 => return (Some(1), None),
            0x0005 => {
                if x as u16 > 0 && y as u16 > 0 {
                    self.size = (x as u16 as i32, y as u16 as i32);
                    self.clamp();
                }
                self.redraw();
            }
            0x0024 => {
                let mm = unsafe { &mut *(l as *mut MinMax) };
                mm.min_track = Point { x: self.s(760), y: self.s(460) };
            }
            0x02E0 => {
                self.a = Assets::new((w & 0xFFFF) as i32 * self.look.scale / 100);
                later = Some(Later::Place(unsafe { *(l as *const Rect) }));
            }
            0x001A => {
                // System colours or settings changed.
                let dark = self.look.dark.unwrap_or_else(system_dark);
                if dark != self.t.dark {
                    self.t = if dark { &DARK } else { &LIGHT };
                    apply_dark(self.hwnd, dark);
                    self.redraw();
                }
            }
            0x0007 | 0x0008 => {
                self.active = m == 0x0007;
                self.caret_on = true;
                self.redraw();
            }
            0x0010 => later = Some(Later::AskQuit),
            0x0020 => {
                if l as u16 != 1 {
                    return (None, None);
                }
                let id = match (self.drag, self.hot) {
                    (Drag::TreeSplit | Drag::Width { .. }, _) | (Drag::None, Hot::TreeSplit | Hot::ColBorder(_)) => 32644,
                    (Drag::PaneSplit, _) | (Drag::None, Hot::PaneSplit) => 32645,
                    (Drag::Text(_), _) | (Drag::None, Hot::Editor) => 32513,
                    (Drag::None, Hot::Output) if self.tabs[self.cur].view >= self.tabs[self.cur].grids.len() => 32513,
                    _ => 32512,
                };
                unsafe { SetCursor(LoadCursorW(0, id)) };
                return (Some(1), None);
            }
            0x0113 => self.timer(w),
            0x0200 => self.mouse_move(x, y),
            0x02A3 => {
                if self.drag == Drag::None {
                    self.hot = Hot::None;
                    self.redraw();
                }
            }
            0x0201 => later = self.mouse_down(x, y),
            0x0202 => {
                if self.drag != Drag::None {
                    self.drag = Drag::None;
                    unsafe {
                        KillTimer(self.hwnd, SCROLL);
                        ReleaseCapture();
                    }
                    self.hot = self.hit(x, y);
                    self.redraw();
                }
            }
            0x0207 => {
                if let Hot::Tab(i) | Hot::TabClose(i) = self.hit(x, y) {
                    later = Some(Later::AskClose(self.tabs[i].id));
                }
            }
            0x0205 => later = self.context_menu(x, y),
            0x020A | 0x020E => {
                let mut p = Point { x, y };
                unsafe { ScreenToClient(self.hwnd, &mut p) };
                let notches = (w >> 16) as i16 as f64 / 120.0;
                let side = m == 0x020E || key_down(0x10);
                let l = self.layout();
                let by = if m == 0x020E { notches } else { -notches };
                let grid = { let t = &self.tabs[self.cur]; t.view < t.grids.len() };
                let bar = if l.tree.has(p.x, p.y) {
                    Bar::TreeV
                } else if l.editor.has(p.x, p.y) {
                    if side { Bar::EditH } else { Bar::EditV }
                } else if side {
                    Bar::OutH
                } else {
                    Bar::OutV
                };
                let step = if bar == Bar::OutH && grid { self.s(60) as f64 } else { 3.0 };
                self.scroll_by(bar, by * step);
            }
            0x0100 | 0x0104 => {
                let (used, x) = self.key(w as i32);
                later = x;
                if !used {
                    return (None, later);
                }
            }
            0x0102 => self.char(w as u16),
            WM_REPLY => {
                while let Ok(r) = self.rx.try_recv() {
                    match r {
                        Reply::Tree(names, tables) => {
                            let first = !self.tree.loaded;
                            self.tree.update(names, tables);
                            if first && self.tree.names.len() == 1 {
                                let only = self.tree.names[0].clone();
                                self.tree.open.insert(only.clone());
                                self.tree.build();
                                self.refresh_tree();
                                if self.tabs.len() == 1 && self.tabs[0].db.is_none() {
                                    self.tabs[0].worker.send(Job::Use(only));
                                }
                            }
                        }
                        Reply::Finished(id, f) => self.finished(id, f),
                    }
                }
                self.clamp();
                self.redraw();
            }
            _ => return (None, None),
        }
        (Some(0), later)
    }

    /// Brings all scroll positions back into range.
    fn clamp(&mut self) {
        for b in [Bar::TreeV, Bar::EditV, Bar::EditH, Bar::OutV, Bar::OutH] {
            self.scroll_by(b, 0.0);
        }
    }

    fn timer(&mut self, id: usize) {
        match id {
            BLINK => {
                if self.active && self.focus == Focus::Editor {
                    self.caret_on = !self.caret_on;
                    self.redraw();
                }
            }
            CLOCK => {
                if self.tabs.iter().all(|t| t.running.is_none()) {
                    unsafe { KillTimer(self.hwnd, CLOCK) };
                }
                self.redraw();
            }
            SCROLL => {
                // Holding the mouse outside keeps scrolling.
                let (x, y) = self.mouse;
                self.drag_to(x, y);
            }
            _ => {}
        }
    }

    fn mouse_move(&mut self, x: i32, y: i32) {
        self.mouse = (x, y);
        if self.drag != Drag::None {
            self.drag_to(x, y);
            return;
        }
        let h = self.hit(x, y);
        if h != self.hot {
            self.hot = h;
            let mut t = [0u32; 6];
            t[0] = 24;
            t[1] = 2;
            t[2] = self.hwnd as u32;
            t[3] = (self.hwnd as u64 >> 32) as u32;
            unsafe { TrackMouseEvent(&mut t) };
            self.redraw();
        }
    }

    fn drag_to(&mut self, x: i32, y: i32) {
        let l = self.layout();
        match self.drag {
            Drag::TreeSplit => self.tree_w = (x * 96 / self.a.dpi).clamp(140, 700),
            Drag::PaneSplit => {
                let room = (l.out.b - l.strip.b - l.views.h()).max(1);
                self.split = ((y - l.strip.b) as f32 / room as f32).clamp(0.05, 0.95);
                self.clamp();
            }
            Drag::Text(f) => {
                let r = if f == Focus::Editor { l.editor } else { l.out };
                let p = self.text_pos(f, x, y, r);
                self.text_of(f).set_caret(p, true);
                self.reveal();
            }
            Drag::Cells | Drag::Columns => {
                let t = &self.tabs[self.cur];
                let g = &t.grids[t.view];
                let body = self.grid_body(g, l.out);
                let row = if self.drag == Drag::Columns { usize::MAX } else { g.row_at(y, body, &self.a) };
                let col = g.col_at(x, body);
                let v = t.view;
                if self.drag == Drag::Columns {
                    let c = self.tab().grids[v].cur.map_or(col, |c| c.1);
                    let g = &mut self.tab().grids[v];
                    g.select(0, c, false);
                    g.select(row, col, true);
                } else {
                    self.tab().grids[v].select(row, col, true);
                    self.reveal();
                }
            }
            Drag::Width { col, from, was } => {
                let least = self.s(30);
                let t = self.tab();
                t.grids[t.view].widths[col] = (was + x - from).max(least);
                self.scroll_by(Bar::OutH, 0.0);
            }
            Drag::Thumb(b, grab) => {
                if let Some(g) = self.bar(b) {
                    let (at, len, size) = if g.vertical { (y - g.track.t, g.track.h(), g.thumb.h()) } else { (x - g.track.l, g.track.w(), g.thumb.w()) };
                    let k = (at - grab) as f64 / (len - size).max(1) as f64;
                    self.scroll_to(b, k * (g.total - g.page));
                }
            }
            Drag::None => {}
        }
        self.redraw();
    }

    fn text_of(&mut self, f: Focus) -> &mut Editor {
        let t = self.tab();
        if f == Focus::Editor { &mut t.editor } else { &mut t.messages }
    }
    fn text_pos(&self, f: Focus, x: i32, y: i32, r: Rect) -> Pos {
        let t = &self.tabs[self.cur];
        let e = if f == Focus::Editor { &t.editor } else { &t.messages };
        let line = e.top as i32 + (y - r.t - self.s(4)).div_euclid(self.a.cell.1);
        let dx = (x - r.l - self.gutter(e)).max(-self.a.cell.0) + self.a.cell.0 / 4;
        let col = e.left as i32 + dx.div_euclid(self.a.cell.0);
        e.at_cell(line.max(0) as usize, col.max(0) as usize)
    }

    fn begin_drag(&mut self, d: Drag) {
        self.drag = d;
        unsafe {
            SetCapture(self.hwnd);
            if matches!(d, Drag::Text(_) | Drag::Cells) {
                SetTimer(self.hwnd, SCROLL, 50, 0);
            }
        }
    }

    fn mouse_down(&mut self, x: i32, y: i32) -> Option<Later> {
        self.mouse = (x, y);
        let near = (x - self.click.1).abs() <= self.s(3) && (y - self.click.2).abs() <= self.s(3);
        let quick = self.click.0.elapsed() < Duration::from_millis(unsafe { GetDoubleClickTime() } as u64);
        let count = if near && quick { self.click.3 + 1 } else { 1 };
        self.click = (Instant::now(), x, y, count);
        let shift = key_down(0x10);
        let hot = self.hit(x, y);
        self.hot = hot;
        self.note = None;
        self.caret_on = true;
        self.redraw();
        let l = self.layout();
        match hot {
            Hot::Execute => return self.command(Cmd::Execute),
            Hot::Stop => return self.command(Cmd::Stop),
            Hot::New => return self.command(Cmd::New),
            Hot::Open => return self.command(Cmd::Open),
            Hot::Save => return self.command(Cmd::Save),
            Hot::Database => return self.command(Cmd::PickDatabase),
            Hot::Refresh => return self.command(Cmd::Refresh),
            Hot::Tab(i) => {
                self.cur = i;
                self.focus = Focus::Editor;
                self.clamp();
            }
            Hot::TabClose(i) => return Some(Later::AskClose(self.tabs[i].id)),
            Hot::View(i) => {
                self.tab().view = i;
                self.focus = Focus::Output;
                self.clamp();
            }
            Hot::TreeArea => self.focus = Focus::Tree,
            Hot::TreeRow(i) => {
                self.focus = Focus::Tree;
                self.tree.sel = Some(i);
                let r = &self.tree.rows[i];
                let chevron = r.open.is_some() && x < self.s(24 + 16 * r.depth);
                if chevron || (count == 2 && r.kind == Kind::Database) {
                    self.toggle(i, None);
                } else if count == 2 && r.kind == Kind::Table {
                    return self.command(Cmd::OpenTable(i));
                }
            }
            Hot::Bar(b) => {
                let g = self.bar(b)?;
                let (at, from, to) = if g.vertical { (y, g.thumb.t, g.thumb.b) } else { (x, g.thumb.l, g.thumb.r) };
                if at >= from && at < to {
                    self.begin_drag(Drag::Thumb(b, at - from));
                } else {
                    self.scroll_by(b, if at < from { -g.page } else { g.page });
                }
            }
            Hot::TreeSplit => self.begin_drag(Drag::TreeSplit),
            Hot::PaneSplit => self.begin_drag(Drag::PaneSplit),
            Hot::ColBorder(c) => {
                let t = &self.tabs[self.cur];
                let g = &t.grids[t.view];
                if count == 2 {
                    let w = g.fit(c, &self.a, g.top..g.top + 1000, self.s(1200));
                    let v = t.view;
                    self.tab().grids[v].widths[c] = w;
                    self.clamp();
                } else {
                    self.begin_drag(Drag::Width { col: c, from: x, was: g.widths[c] });
                }
            }
            Hot::Editor => self.press_text(Focus::Editor, x, y, l.editor, count, shift),
            Hot::Output => {
                let t = &self.tabs[self.cur];
                let Some(g) = t.grids.get(t.view) else {
                    self.press_text(Focus::Output, x, y, l.out, count, shift);
                    return None;
                };
                self.focus = Focus::Output;
                let body = self.grid_body(g, l.out);
                let head = y < body.t + Grid::head_height(&self.a);
                let side = x < body.l + g.row_head;
                let (row, col) = (g.row_at(y, body, &self.a), g.col_at(x, body));
                let nowhere = g.past_last_col(x, body) || (!head && row >= g.set.rows);
                let v = t.view;
                let g = &mut self.tab().grids[v];
                match (head, side) {
                    (true, true) => g.select_all(),
                    _ if nowhere => {}
                    (true, false) => {
                        if !shift {
                            g.select(0, col, false);
                        }
                        g.select(usize::MAX, col, true);
                        self.begin_drag(Drag::Columns);
                    }
                    (false, true) => {
                        let from = if shift { g.cur.map_or(row, |c| c.0) } else { row };
                        g.select(from, 0, false);
                        g.select(row, usize::MAX, true);
                    }
                    (false, false) => {
                        g.select(row, col, shift);
                        self.begin_drag(Drag::Cells);
                    }
                }
            }
            Hot::None => {}
        }
        None
    }
    fn press_text(&mut self, f: Focus, x: i32, y: i32, r: Rect, count: u32, shift: bool) {
        self.focus = f;
        let p = self.text_pos(f, x, y, r);
        let e = self.text_of(f);
        match (count - 1) % 3 {
            0 => {
                e.set_caret(p, shift);
                self.begin_drag(Drag::Text(f));
            }
            1 => e.select_word(p),
            _ => e.select_line(p.line),
        }
        self.reveal();
    }

    fn toggle(&mut self, i: usize, open: Option<bool>) {
        self.tree.toggle(i, open);
        if self.tree.rows.get(i).is_some_and(|r| self.tree.needs(&r.db)) {
            self.refresh_tree();
        }
        self.scroll_by(Bar::TreeV, 0.0);
    }

    fn context_menu(&mut self, x: i32, y: i32) -> Option<Later> {
        let hot = self.hit(x, y);
        let item = |c: Cmd, s: &str| (Some(c), s.to_string(), false);
        let line = || (None, String::new(), false);
        let items = match hot {
            Hot::TreeRow(i) => {
                self.focus = Focus::Tree;
                self.tree.sel = Some(i);
                match self.tree.rows[i].kind {
                    Kind::Database => vec![item(Cmd::NewIn(i), "New query"), line(), item(Cmd::Refresh, "Refresh")],
                    Kind::Note => vec![item(Cmd::Refresh, "Refresh")],
                    _ => vec![
                        item(Cmd::OpenTable(i), "Select top 1000 rows"),
                        item(Cmd::ScriptTable(i), "Script as CREATE"),
                        item(Cmd::Copy, "Copy name"),
                        line(),
                        item(Cmd::Refresh, "Refresh"),
                    ],
                }
            }
            Hot::TreeArea => vec![item(Cmd::Refresh, "Refresh")],
            Hot::Editor => {
                self.focus = Focus::Editor;
                vec![item(Cmd::Execute, "Execute\tF5"), line(), item(Cmd::Cut, "Cut\tCtrl+X"), item(Cmd::Copy, "Copy\tCtrl+C"), item(Cmd::Paste, "Paste\tCtrl+V"), item(Cmd::SelectAll, "Select all\tCtrl+A")]
            }
            Hot::Output => {
                self.focus = Focus::Output;
                let l = self.layout();
                let t = &self.tabs[self.cur];
                let mut v = vec![item(Cmd::Copy, "Copy\tCtrl+C")];
                if let Some(g) = t.grids.get(t.view) {
                    // A click outside the selection moves it first.
                    let body = self.grid_body(g, l.out);
                    let (r, c) = (g.row_at(y, body, &self.a), g.col_at(x, body));
                    let inside = g.block().is_some_and(|b| r >= b.0 && r <= b.2 && c >= b.1 && c <= b.3);
                    let cell = y >= body.t + Grid::head_height(&self.a) && x >= body.l + g.row_head;
                    v.push(item(Cmd::CopyHeaders, "Copy with headers\tCtrl+Shift+C"));
                    let n = t.view;
                    if cell && !inside {
                        self.tab().grids[n].select(r, c, false);
                    }
                }
                v.push(item(Cmd::SelectAll, "Select all\tCtrl+A"));
                v
            }
            Hot::Tab(i) | Hot::TabClose(i) => vec![item(Cmd::CloseTab(self.tabs[i].id), "Close")],
            _ => return None,
        };
        self.redraw();
        Some(Later::Menu(items, Point { x, y }))
    }

    /// Handles a key. Returns whether it was used.
    fn key(&mut self, k: i32) -> (bool, Option<Later>) {
        let (ctrl, shift, alt) = (key_down(0x11), key_down(0x10), key_down(0x12));
        let cmd = match (k, ctrl && !alt) {
            (0x74, false) | (0x45, true) | (0x0D, true) => Some(Cmd::Execute),
            (0x4E, true) => Some(Cmd::New),
            (0x4F, true) => Some(Cmd::Open),
            (0x53, true) => Some(Cmd::Save),
            (0x57, true) | (0x73, true) => Some(Cmd::CloseTab(self.tab().id)),
            (0x58, true) => Some(Cmd::Cut),
            (0x43, true) if shift => Some(Cmd::CopyHeaders),
            (0x43 | 0x2D, true) => Some(Cmd::Copy),
            (0x56, true) => Some(Cmd::Paste),
            (0x41, true) => Some(Cmd::SelectAll),
            (0x2D, false) if shift => Some(Cmd::Paste),
            (0x1B, _) if self.tab().running.is_some() => Some(Cmd::Stop),
            _ => None,
        };
        if let Some(c) = cmd {
            return (true, self.command(c));
        }
        if alt {
            return (false, None);
        }
        if k == 0x09 && ctrl {
            let n = self.tabs.len();
            self.cur = (self.cur + if shift { n - 1 } else { 1 }) % n;
            self.focus = Focus::Editor;
            self.clamp();
            return (true, None);
        }
        if k == 0x75 {
            let ran = self.tab().ran;
            self.focus = match self.focus {
                Focus::Tree => Focus::Editor,
                Focus::Editor if ran => Focus::Output,
                _ => Focus::Tree,
            };
            if self.focus == Focus::Tree && self.tree.sel.is_none() && !self.tree.rows.is_empty() {
                self.tree.sel = Some(0);
            }
            self.redraw();
            return (true, None);
        }
        let l = self.layout();
        match self.focus {
            Focus::Tree => return self.tree_key(k),
            Focus::Output if self.tabs[self.cur].view < self.tabs[self.cur].grids.len() => {
                let t = &self.tabs[self.cur];
                let g = &t.grids[t.view];
                let page = g.visible_rows(self.grid_body(g, l.out), &self.a).max(2) as isize - 1;
                const FAR: isize = isize::MAX / 4;
                let t = self.tab();
                let g = &mut t.grids[t.view];
                match k {
                    0x25 => g.step(0, if ctrl { -FAR } else { -1 }, shift),
                    0x27 => g.step(0, if ctrl { FAR } else { 1 }, shift),
                    0x26 => g.step(if ctrl { -FAR } else { -1 }, 0, shift),
                    0x28 => g.step(if ctrl { FAR } else { 1 }, 0, shift),
                    0x21 => g.step(-page, 0, shift),
                    0x22 => g.step(page, 0, shift),
                    0x24 => g.step(if ctrl { -FAR } else { 0 }, -FAR, shift),
                    0x23 => g.step(if ctrl { FAR } else { 0 }, FAR, shift),
                    _ => return (false, None),
                }
            }
            f => {
                let r = if f == Focus::Editor { l.editor } else { l.out };
                let page = {
                    let t = &self.tabs[self.cur];
                    self.text_view(if f == Focus::Editor { &t.editor } else { &t.messages }, r).0 as isize
                };
                let e = self.text_of(f);
                match k {
                    0x25 => e.left(shift, ctrl),
                    0x27 => e.right(shift, ctrl),
                    0x26 => e.vertical(-1, shift),
                    0x28 => e.vertical(1, shift),
                    0x21 => e.vertical(-page, shift),
                    0x22 => e.vertical(page, shift),
                    0x24 => e.home(shift, ctrl),
                    0x23 => e.end(shift, ctrl),
                    _ if e.readonly => return (false, None),
                    0x08 => e.backspace(ctrl),
                    0x2E => e.delete(ctrl),
                    0x0D => e.newline(),
                    0x09 => e.tab(shift),
                    0x5A if ctrl && shift => e.redo(),
                    0x5A if ctrl => e.undo(),
                    0x59 if ctrl => e.redo(),
                    0xBF if ctrl => e.toggle_comment(),
                    _ => return (false, None),
                }
            }
        }
        self.note = None;
        self.reveal();
        (true, None)
    }

    fn tree_key(&mut self, k: i32) -> (bool, Option<Later>) {
        let n = self.tree.rows.len();
        if n == 0 {
            return (false, None);
        }
        let i = self.tree.sel.unwrap_or(0);
        let r = self.tree.rows[i].clone();
        match k {
            0x26 => self.tree.sel = Some(i.saturating_sub(1)),
            0x28 => self.tree.sel = Some((i + 1).min(n - 1)),
            0x24 => self.tree.sel = Some(0),
            0x23 => self.tree.sel = Some(n - 1),
            0x25 if r.open == Some(true) => self.toggle(i, Some(false)),
            0x25 => self.tree.sel = self.tree.rows[..i].iter().rposition(|p| p.depth < r.depth).or(Some(i)),
            0x27 if r.open == Some(false) => self.toggle(i, Some(true)),
            0x27 => self.tree.sel = Some((i + 1).min(n - 1)),
            0x0D if r.kind == Kind::Table => return (true, self.command(Cmd::OpenTable(i))),
            0x0D => self.toggle(i, None),
            _ => return (false, None),
        }
        self.reveal();
        (true, None)
    }

    fn char(&mut self, u: u16) {
        if u < 32 || u == 127 || self.focus != Focus::Editor {
            return;
        }
        let units: Vec<u16> = match u {
            0xD800..=0xDBFF => {
                self.surrogate = Some(u);
                return;
            }
            0xDC00..=0xDFFF => self.surrogate.take().into_iter().chain([u]).collect(),
            _ => vec![u],
        };
        self.note = None;
        self.tab().editor.insert(&String::from_utf16_lossy(&units));
        self.reveal();
    }

    // ------------------------------------------------------------ painting

    fn paint(&mut self) {
        unsafe {
            let mut ps: PaintStruct = std::mem::zeroed();
            let dc = BeginPaint(self.hwnd, &mut ps);
            let (w, h) = self.size;
            if (self.back.1, self.back.2) != (w, h) || self.back.0 == 0 {
                let b = CreateCompatibleBitmap(dc, w, h);
                SelectObject(self.a.dc, b);
                if self.back.0 != 0 {
                    DeleteObject(self.back.0);
                }
                self.back = (b, w, h);
            } else {
                SelectObject(self.a.dc, self.back.0);
            }
            self.draw();
            BitBlt(dc, 0, 0, w, h, self.a.dc, 0, 0, 0x00CC_0020);
            EndPaint(self.hwnd, &ps);
        }
    }

    fn draw(&mut self) {
        let l = self.layout();
        self.draw_tree(&l);
        self.draw_editor(&l);
        self.draw_output(&l);
        self.draw_strip(&l);
        self.draw_toolbar(&l);
        self.draw_status(&l);
        for b in [Bar::TreeV, Bar::EditV, Bar::EditH, Bar::OutV, Bar::OutH] {
            if let Some(g) = self.bar(b) {
                let hot = self.hot == Hot::Bar(b) || matches!(self.drag, Drag::Thumb(d, _) if d == b);
                let n = self.s(if hot { 2 } else { 4 });
                let r = if g.vertical { Rect::new(g.thumb.l + n, g.thumb.t + 2, g.thumb.r - self.s(2), g.thumb.b - 2) } else { Rect::new(g.thumb.l + 2, g.thumb.t + n, g.thumb.r - 2, g.thumb.b - self.s(2)) };
                self.a.fill(r, if hot { self.t.thumb_hot } else { self.t.thumb });
            }
        }
        // The line between the tree and the rest, on top of everything else.
        self.a.fill(Rect::new(l.tree.r, l.toolbar.b, l.tree.r + 1, l.status.t), if self.drag == Drag::TreeSplit { self.t.accent } else { self.t.border });
    }

    fn draw_toolbar(&mut self, l: &Layout) {
        let t = self.t;
        self.a.fill(l.toolbar, t.chrome);
        self.a.fill(Rect { t: l.toolbar.b - 1, ..l.toolbar }, t.border);
        let running = self.tabs[self.cur].running.is_some();
        for (h, icon, text, r) in self.buttons() {
            let on = match h {
                Hot::Execute => !running,
                Hot::Stop => running,
                _ => true,
            };
            let hot = on && self.hot == h;
            if hot {
                self.a.fill(r, t.hover);
            }
            let color = match h {
                _ if !on => t.thumb,
                Hot::Execute => t.good,
                Hot::Stop => t.error,
                _ => t.dim,
            };
            let n = self.s(28);
            self.a.icon(Rect { r: r.l + n, ..r }, icon, color);
            self.a.text(Rect { l: r.l + n, ..r }, text, Font::Ui, if on { t.text } else { t.thumb }, Align::Left);
        }
        let r = self.db_rect();
        self.a.text(Rect::new(r.l - self.s(75), r.t, r.l - self.s(8), r.b), "Database", Font::Ui, t.dim, Align::Right);
        self.a.fill(r, t.back);
        self.a.frame(r, if self.hot == Hot::Database { t.accent } else { t.border });
        let (name, color) = match &self.tabs[self.cur].db {
            Some(d) => (d.clone(), t.text),
            None => ("none".into(), t.dim),
        };
        let n = self.s(24);
        self.a.text(Rect::new(r.l + self.s(8), r.t, r.r - n, r.b), &name, Font::Ui, color, Align::Left);
        self.a.icon(Rect { l: r.r - n, ..r }, Icon::Down, t.dim);
    }

    fn draw_tree(&mut self, l: &Layout) {
        let t = self.t;
        self.a.fill(Rect { t: l.tree_head.t, ..l.tree }, t.chrome);
        self.a.text(l.tree_head.inset(self.s(12), 0), "Databases", Font::Bold, t.text, Align::Left);
        let r = self.refresh_rect(l);
        if self.hot == Hot::Refresh {
            self.a.fill(r, t.hover);
        }
        self.a.icon(r, Icon::Refresh, t.dim);
        if self.tree.loaded && self.tree.rows.is_empty() {
            let mut y = l.tree.t + self.s(6);
            for s in ["No databases yet.", "Create one with", "CREATE DATABASE name;"] {
                self.a.text(Rect::new(self.s(12), y, l.tree.r - self.s(8), y + self.s(20)), s, Font::Ui, t.dim, Align::Left);
                y += self.s(20);
            }
        }
        let h = self.tree_row();
        let n = (l.tree.h() / h + 1).max(0) as usize;
        for (k, r) in self.tree.rows.iter().enumerate().skip(self.tree.top).take(n) {
            let y = l.tree.t + (k - self.tree.top) as i32 * h;
            let row = Rect::new(0, y, l.tree.r, y + h);
            if self.tree.sel == Some(k) {
                self.a.fill(row, if self.focus == Focus::Tree && self.active { t.select } else { t.select_idle });
            } else if self.hot == Hot::TreeRow(k) {
                self.a.fill(row, t.hover);
            }
            let mut x = self.a.s(8 + 16 * r.depth);
            let n = self.a.s(16);
            if let Some(open) = r.open {
                self.a.icon(Rect { l: x, r: x + n, ..row }, if open { Icon::Down } else { Icon::Right }, t.dim);
            }
            x += n + self.a.s(2);
            if let Some(i) = r.icon {
                let color = match i {
                    Icon::Database => t.accent,
                    Icon::Key => t.warn,
                    _ => t.dim,
                };
                self.a.icon(Rect { l: x, r: x + n, ..row }, i, color);
                x += n + self.a.s(6);
            }
            let right = l.tree.r - self.a.s(12);
            self.a.text(Rect { l: x, r: right, ..row }, &r.text, Font::Ui, if r.kind == Kind::Note { t.dim } else { t.text }, Align::Left);
            if !r.detail.is_empty() {
                x += self.a.measure(&r.text, Font::Ui) + self.a.s(8);
                self.a.text(Rect { l: x, r: right, ..row }, &r.detail, Font::Small, t.dim, Align::Left);
            }
        }
    }

    fn draw_strip(&mut self, l: &Layout) {
        let t = self.t;
        self.a.fill(l.strip, t.chrome);
        self.a.fill(Rect { t: l.strip.b - 1, ..l.strip }, t.border);
        for i in 0..self.tabs.len() {
            let r = self.tab_rect(i, l);
            if r.r <= l.strip.l || r.l >= l.strip.r {
                continue;
            }
            let cur = i == self.cur;
            if cur {
                self.a.fill(r, t.back);
                self.a.fill(Rect { b: r.t + self.s(2), ..r }, t.accent);
            } else if matches!(self.hot, Hot::Tab(k) | Hot::TabClose(k) if k == i) {
                self.a.fill(Rect { b: r.b - 1, ..r }, t.hover);
            }
            self.a.fill(Rect { l: r.r - 1, ..r }, t.border);
            let c = self.tab_close_rect(r);
            let tab = &self.tabs[i];
            let mut title = tab.title.clone();
            if tab.editor.dirty {
                title.push('*');
            }
            let color = if tab.running.is_some() { t.good } else if tab.in_txn { t.warn } else if cur { t.text } else { t.dim };
            self.a.text(Rect::new(r.l + self.a.s(12), r.t, c.l - self.a.s(2), r.b), &title, Font::Ui, color, Align::Left);
            if self.hot == Hot::TabClose(i) {
                self.a.fill(c, t.select_idle);
            }
            if cur || matches!(self.hot, Hot::Tab(k) | Hot::TabClose(k) if k == i) {
                self.a.icon(c, Icon::Close, t.dim);
            }
        }
    }

    fn draw_text(&mut self, output: bool, r: Rect) {
        let t = self.t;
        let tab = &self.tabs[self.cur];
        let e = if output { &tab.messages } else { &tab.editor };
        let focus = self.active && self.focus == if output { Focus::Output } else { Focus::Editor };
        let gutter = self.gutter(e);
        let (cw, ch) = self.a.cell;
        let a = &mut self.a;
        a.fill(r, t.back);
        let x0 = r.l + gutter;
        let clip = Rect { l: x0, ..r };
        let (from, to) = e.selection();
        let y0 = r.t + a.s(4);
        let pad = a.s(2);
        for line in e.top..e.lines.len() {
            let y = y0 + (line - e.top) as i32 * ch;
            if y >= r.b {
                break;
            }
            let s = &e.lines[line];
            let cell = |byte: usize| x0 + (column(s, byte) as i32 - e.left as i32) * cw;
            if !e.readonly {
                let here = line == e.caret.line;
                a.cells_right(&(line + 1).to_string(), Rect::new(r.l, y + pad, x0 - a.s(14), y + ch), if here { t.text } else { t.dim }, cw);
            }
            if e.has_selection() && line >= from.line && line <= to.line {
                let l = if line == from.line { cell(from.col) } else { cell(0) };
                let end = if line == to.line { cell(to.col) } else { cell(s.len()) + cw };
                a.fill(Rect::new(l.max(x0), y, end.min(r.r), y + ch), if focus { t.select } else { t.select_idle });
            }
            let error_line = output && tab.failed && line + 1 + tab.in_txn as usize >= e.lines.len();
            let (mut w, mut dx) = (Vec::new(), Vec::new());
            let mut v = 0;
            let mut done = 0;
            let mut run = |b: usize, class: Class| {
                w.clear();
                dx.clear();
                let start = v;
                for c in s[done..b].chars() {
                    let n = char_width(c, v);
                    let mut buf = [0; 2];
                    let units = if c == '\t' { &[32u16][..] } else { &*c.encode_utf16(&mut buf) };
                    w.extend_from_slice(units);
                    dx.push(n as i32 * cw);
                    dx.extend(units[1..].iter().map(|_| 0));
                    v += n;
                }
                done = b;
                // Skip what is scrolled away on the left and beyond the right border.
                if v > e.left && (start as i32 - e.left as i32) * cw < r.w() {
                    let color = match class {
                        Class::Plain if error_line => t.error,
                        Class::Plain => t.text,
                        Class::Keyword => t.keyword,
                        Class::Function => t.function,
                        Class::Str => t.string,
                        Class::Number => t.number,
                        Class::Comment => t.comment,
                    };
                    a.cells(x0 + (start as i32 - e.left as i32) * cw, y + pad, clip, &w, &dx, color);
                }
            };
            if output {
                run(s.len(), Class::Plain);
            } else {
                e.highlight(line, &mut |_, b, class| run(b, class));
            }
            if let Some(p) = e.error.filter(|p| p.line == line) {
                // Underline the word where the error is.
                let n: usize = s[p.col..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').map(|c| c.len_utf8()).sum();
                let l = cell(p.col).max(x0);
                let end = cell(p.col + n).max(l + cw);
                a.fill(Rect::new(l, y + ch - a.s(3), end, y + ch - a.s(1)), t.error);
            }
            if focus && !e.readonly && self.caret_on && line == e.caret.line {
                let x = cell(e.caret.col);
                if x >= x0 {
                    a.fill(Rect::new(x, y, x + a.s(1).max(1), y + ch), t.text);
                }
            }
        }
    }

    fn draw_editor(&mut self, l: &Layout) {
        self.draw_text(false, l.editor);
    }

    fn draw_output(&mut self, l: &Layout) {
        let t = self.t;
        let tab = &self.tabs[self.cur];
        if !tab.ran {
            self.a.fill(l.out, t.back);
            let r = Rect { b: l.out.t + l.out.h().min(self.s(120)), ..l.out };
            let s = if tab.running.is_some() { "Running…" } else { "Press F5 to run the query, or only its selected part." };
            self.a.text(r, s, Font::Ui, t.dim, Align::Center);
        } else if tab.view < tab.grids.len() {
            self.a.fill(l.out, t.back);
            let body = self.grid_body(&tab.grids[tab.view], l.out);
            let focus = self.active && self.focus == Focus::Output;
            tab.grids[tab.view].paint(&mut self.a, t, body, focus);
            self.a.fill(Rect { l: body.r, ..l.out }, t.back);
            let head = Rect { l: body.r, b: body.t + Grid::head_height(&self.a), ..l.out };
            self.a.fill(head, t.chrome);
            self.a.fill(Rect { t: head.b - 1, ..head }, t.border);
        } else {
            self.draw_text(true, l.out);
        }
        self.a.fill(l.views, t.chrome);
        self.a.fill(Rect { b: l.views.t + 1, ..l.views }, if self.drag == Drag::PaneSplit { t.accent } else { t.border });
        self.a.fill(Rect { t: l.views.b - 1, ..l.views }, t.border);
        let view = self.tabs[self.cur].view;
        for (i, (s, r)) in self.view_rects(l).into_iter().enumerate() {
            if r.l < l.views.l {
                continue;
            }
            let on = i == view;
            self.a.text(r, &s, Font::Ui, if on || self.hot == Hot::View(i) { t.text } else { t.dim }, Align::Center);
            if on {
                self.a.fill(Rect::new(r.l + self.a.s(8), r.b - self.a.s(3), r.r - self.a.s(8), r.b - 1), t.accent);
            }
        }
    }

    fn draw_status(&mut self, l: &Layout) {
        let t = self.t;
        self.a.fill(l.status, t.chrome);
        self.a.fill(Rect { b: l.status.t + 1, ..l.status }, t.border);
        let tab = &self.tabs[self.cur];
        let mut right: Vec<(String, u32)> = Vec::new();
        if tab.in_txn {
            right.push(("Transaction open".into(), t.warn));
        }
        if tab.ran && tab.running.is_none() {
            if let Some(g) = tab.grids.get(tab.view) {
                right.push((format!("{} row{}", group(g.set.rows), if g.set.rows == 1 { "" } else { "s" }), t.text));
            }
            right.push((duration(tab.elapsed), t.text));
        }
        let e = &tab.editor;
        right.push((format!("Ln {}, Col {}", e.caret.line + 1, column(&e.lines[e.caret.line], e.caret.col) + 1), t.dim));
        let (left, color) = match (&self.note, tab.running) {
            (Some(n), _) => (n.clone(), t.text),
            (_, Some(at)) => (format!("Running… {:.1} s", at.elapsed().as_secs_f32()), t.good),
            _ if !tab.ran => ("Ready".into(), t.dim),
            _ if tab.canceled => ("Query canceled".into(), t.warn),
            _ if tab.failed => ("Query failed".into(), t.error),
            _ => ("Query completed".into(), t.text),
        };
        let mut x = l.status.r - self.s(12);
        for (s, c) in right.into_iter().rev() {
            let w = self.a.measure(&s, Font::Ui);
            self.a.text(Rect::new(x - w - 2, l.status.t, x, l.status.b), &s, Font::Ui, c, Align::Right);
            x -= w + self.s(24);
        }
        self.a.text(Rect::new(self.s(12), l.status.t, x, l.status.b), &left, Font::Ui, color, Align::Left);
    }
}
