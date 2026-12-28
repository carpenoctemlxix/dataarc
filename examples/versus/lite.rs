//! Just enough of the SQLite C interface to run SQL, loaded at run time from the
//! `sqlite3.dll` that comes with Python. Only this benchmark uses it.

use crate::Cell;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::time::{Duration, Instant};

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(name: *const c_char) -> *mut c_void;
    fn GetProcAddress(lib: *mut c_void, name: *const c_char) -> *mut c_void;
}

type Db = *mut c_void;
type Stmt = *mut c_void;

macro_rules! api {
    ($($f:ident($($t:ty),*) $(-> $r:ty)?;)*) => {
        #[allow(non_snake_case)]
        #[derive(Clone, Copy)]
        pub struct Api { $($f: unsafe extern "C" fn($($t),*) $(-> $r)?,)* }
        impl Api {
            pub fn load(dll: &str) -> Api {
                unsafe {
                    let lib = LoadLibraryA(CString::new(dll).unwrap().as_ptr());
                    assert!(!lib.is_null(), "cannot load {dll}");
                    Api { $($f: {
                        let p = GetProcAddress(lib, concat!("sqlite3_", stringify!($f), "\0").as_ptr().cast());
                        assert!(!p.is_null(), "sqlite3_{} is missing", stringify!($f));
                        std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($t),*) $(-> $r)?>(p)
                    },)* }
                }
            }
        }
    };
}
api! {
    initialize() -> c_int;
    open_v2(*const c_char, *mut Db, c_int, *const c_char) -> c_int;
    close_v2(Db) -> c_int;
    prepare_v2(Db, *const c_char, c_int, *mut Stmt, *mut *const c_char) -> c_int;
    step(Stmt) -> c_int;
    reset(Stmt) -> c_int;
    finalize(Stmt) -> c_int;
    bind_null(Stmt, c_int) -> c_int;
    bind_int64(Stmt, c_int, i64) -> c_int;
    bind_double(Stmt, c_int, f64) -> c_int;
    bind_text(Stmt, c_int, *const c_char, c_int, isize) -> c_int;
    column_count(Stmt) -> c_int;
    column_type(Stmt, c_int) -> c_int;
    column_int64(Stmt, c_int) -> i64;
    column_double(Stmt, c_int) -> f64;
    column_text(Stmt, c_int) -> *const u8;
    column_bytes(Stmt, c_int) -> c_int;
    errmsg(Db) -> *const c_char;
    busy_timeout(Db, c_int) -> c_int;
    progress_handler(Db, c_int, Option<unsafe extern "C" fn(*mut c_void) -> c_int>, *mut c_void);
    libversion() -> *const c_char;
}

pub struct Lite {
    api: Api,
    db: Db,
    deadline: Box<Option<Instant>>,
}
// Every connection is used by one thread at a time.
unsafe impl Send for Lite {}

unsafe extern "C" fn late(d: *mut c_void) -> c_int {
    (*(d as *const Option<Instant>)).is_some_and(|d| Instant::now() > d) as c_int
}

impl Lite {
    pub fn open(api: Api, path: &Path, cache_mb: usize) -> Lite {
        let mut db = std::ptr::null_mut();
        // Python's build leaves out the automatic call. Repeating it is harmless.
        assert_eq!(unsafe { (api.initialize)() }, 0);
        let p = CString::new(path.to_str().unwrap()).unwrap();
        // Read, write, create; no mutex, because connections are not shared.
        let r = unsafe { (api.open_v2)(p.as_ptr(), &mut db, 2 | 4 | 0x8000, std::ptr::null()) };
        assert_eq!(r, 0, "cannot open {}", path.display());
        let l = Lite { api, db, deadline: Box::new(None) };
        unsafe { (api.busy_timeout)(db, 120_000) };
        for p in ["journal_mode=WAL", "synchronous=FULL", "temp_store=MEMORY", "threads=6", "case_sensitive_like=ON", "foreign_keys=ON"] {
            l.run(&format!("PRAGMA {p}"));
        }
        l.run(&format!("PRAGMA cache_size=-{}", cache_mb * 1024));
        l
    }
    pub fn version(&self) -> String {
        unsafe { CStr::from_ptr((self.api.libversion)()).to_str().unwrap().into() }
    }
    fn fail(&self, what: &str) -> ! {
        panic!("SQLite: {}\n{what}", unsafe { CStr::from_ptr((self.api.errmsg)(self.db)).to_string_lossy() })
    }
    pub fn limit(&mut self, t: Option<Duration>) {
        *self.deadline = t.map(|t| Instant::now() + t);
        let d: *mut Option<Instant> = &mut *self.deadline;
        unsafe { (self.api.progress_handler)(self.db, 100_000, t.map(|_| late as _), d.cast()) };
    }
    /// Runs all statements and hands every cell of every row to `each`. False if it ran out of time.
    pub fn visit(&self, sql: &str, each: &mut dyn FnMut(usize, Cell)) -> bool {
        let text = CString::new(sql).unwrap();
        let mut at = text.as_ptr();
        while unsafe { *at } != 0 {
            let mut s = std::ptr::null_mut();
            if unsafe { (self.api.prepare_v2)(self.db, at, -1, &mut s, &mut at) } != 0 {
                self.fail(sql);
            }
            if s.is_null() {
                break;
            }
            let p = Prepared { l: self, s };
            loop {
                match p.step() {
                    100 => p.row(each),
                    101 => break,
                    9 => return false,
                    _ => self.fail(sql),
                }
            }
        }
        true
    }
    pub fn run(&self, sql: &str) {
        assert!(self.visit(sql, &mut |_, _| {}));
    }
    pub fn prepare(&self, sql: &str) -> Prepared<'_> {
        let mut s = std::ptr::null_mut();
        let text = CString::new(sql).unwrap();
        if unsafe { (self.api.prepare_v2)(self.db, text.as_ptr(), -1, &mut s, std::ptr::null_mut()) } != 0 {
            self.fail(sql);
        }
        Prepared { l: self, s }
    }
}
impl Drop for Lite {
    fn drop(&mut self) {
        unsafe { (self.api.close_v2)(self.db) };
    }
}

pub struct Prepared<'a> {
    l: &'a Lite,
    s: Stmt,
}
impl Prepared<'_> {
    fn step(&self) -> c_int {
        unsafe { (self.l.api.step)(self.s) }
    }
    fn row(&self, each: &mut dyn FnMut(usize, Cell)) {
        let a = &self.l.api;
        unsafe {
            for i in 0..(a.column_count)(self.s) {
                let c = match (a.column_type)(self.s, i) {
                    1 => Cell::Int((a.column_int64)(self.s, i)),
                    2 => Cell::Num((a.column_double)(self.s, i)),
                    5 => Cell::Null,
                    _ => {
                        let p = (a.column_text)(self.s, i);
                        let n = (a.column_bytes)(self.s, i) as usize;
                        Cell::Text(std::str::from_utf8_unchecked(std::slice::from_raw_parts(p, n)).into())
                    }
                };
                each(i as usize, c);
            }
        }
    }
    /// Binds the values, runs the statement to its end and returns the number of rows.
    pub fn go(&self, args: &[Cell]) -> usize {
        let a = &self.l.api;
        for (i, v) in args.iter().enumerate() {
            let i = i as c_int + 1;
            unsafe {
                match v {
                    Cell::Null => (a.bind_null)(self.s, i),
                    Cell::Int(x) => (a.bind_int64)(self.s, i, *x),
                    Cell::Num(x) => (a.bind_double)(self.s, i, *x),
                    Cell::Cents(x) => (a.bind_double)(self.s, i, *x as f64 / 100.0),
                    // The text outlives the step below, so SQLite need not copy it.
                    Cell::Text(t) => (a.bind_text)(self.s, i, t.as_ptr().cast(), t.len() as c_int, 0),
                }
            };
        }
        let mut n = 0;
        loop {
            match self.step() {
                100 => {
                    self.row(&mut |_, c| drop(std::hint::black_box(c)));
                    n += 1;
                }
                101 => break,
                _ => self.l.fail("prepared statement"),
            }
        }
        unsafe { (a.reset)(self.s) };
        n
    }
}
impl Drop for Prepared<'_> {
    fn drop(&mut self) {
        unsafe { (self.l.api.finalize)(self.s) };
    }
}
