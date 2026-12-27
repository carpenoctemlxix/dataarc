//! The set of databases under one data directory.

use crate::db::{Database, Options};
use crate::util::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub struct Engine {
    pub root: PathBuf,
    options: Options,
    open: Mutex<FastMap<String, Arc<Database>>>,
}

impl Engine {
    /// Opens a data directory, creating it if needed. Settings come from `dataarc.conf`.
    pub fn open(root: &Path) -> Result<Arc<Engine>> {
        let mut options = Options::default();
        if let Ok(text) = std::fs::read_to_string(root.join("dataarc.conf")) {
            for (n, line) in text.lines().enumerate() {
                let line = line.split('#').next().unwrap().trim();
                if line.is_empty() {
                    continue;
                }
                let (k, v) = line.split_once('=').unwrap_or((line, ""));
                let v = v.trim().parse::<u64>().ok().filter(|v| *v > 0);
                match (k.trim(), v) {
                    ("buffer_pool_mb", Some(v)) => options.pool_bytes = (v as usize) << 20,
                    ("page_size", Some(v)) => options.page_size = v as usize,
                    ("checkpoint_mb", Some(v)) => options.checkpoint_bytes = v << 20,
                    _ => return err!(Other, "dataarc.conf line {}: cannot understand \"{line}\"", n + 1),
                }
            }
        }
        Engine::with_options(root, options)
    }
    pub fn with_options(root: &Path, options: Options) -> Result<Arc<Engine>> {
        std::fs::create_dir_all(root)?;
        Ok(Arc::new(Engine { root: root.to_path_buf(), options, open: Default::default() }))
    }

    /// Names of all databases, sorted.
    pub fn databases(&self) -> Result<Vec<String>> {
        let mut v: Vec<String> = std::fs::read_dir(&self.root)?
            .flatten()
            .filter(|e| e.path().join("control").is_file())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        v.sort_by_key(|s| s.to_lowercase());
        Ok(v)
    }

    fn resolve(&self, name: &str) -> Result<Option<String>> {
        Ok(self.databases()?.into_iter().find(|d| d.eq_ignore_ascii_case(name)))
    }

    pub fn database(&self, name: &str) -> Result<Arc<Database>> {
        self.find(&mut self.open.lock().unwrap(), name)
    }
    /// Like `database`, and counts the caller as a session of it. The count goes up under
    /// the lock `drop_database` reads it under, so a database cannot be dropped between
    /// being found and being used.
    pub fn attach(&self, name: &str) -> Result<Arc<Database>> {
        let mut open = self.open.lock().unwrap();
        let d = self.find(&mut open, name)?;
        d.sessions.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(d)
    }
    fn find(&self, open: &mut FastMap<String, Arc<Database>>, name: &str) -> Result<Arc<Database>> {
        if let Some(d) = open.get(&name.to_lowercase()) {
            return Ok(d.clone());
        }
        let Some(real) = self.resolve(name)? else { return err!(Bind, "database \"{name}\" does not exist") };
        let d = Database::open(&real, &self.root.join(&real), &self.options)?;
        open.insert(name.to_lowercase(), d.clone());
        Ok(d)
    }

    pub fn create_database(&self, name: &str, page_size: Option<usize>) -> Result<()> {
        // The name becomes a folder, so keep to characters every file system accepts.
        let ok = !name.is_empty()
            && name.len() <= 64
            && name.chars().all(|c| c.is_ascii_alphanumeric() || "_- ".contains(c))
            && name.trim() == name;
        let up = name.to_ascii_uppercase();
        let device = ["CON", "PRN", "AUX", "NUL"].contains(&&up[..])
            || (up.len() == 4 && (up.starts_with("COM") || up.starts_with("LPT")) && up.as_bytes()[3].is_ascii_digit());
        if !ok || device {
            return err!(Bind, "\"{name}\" is not a valid database name: use letters, digits, spaces, - and _");
        }
        let _open = self.open.lock().unwrap();
        let dir = self.root.join(name);
        if self.resolve(name)?.is_some() || dir.exists() {
            return err!(Bind, "database \"{name}\" already exists");
        }
        Database::create(&dir, page_size.unwrap_or(self.options.page_size))
    }

    pub fn drop_database(&self, name: &str) -> Result<()> {
        let mut open = self.open.lock().unwrap();
        let Some(real) = self.resolve(name)? else { return err!(Bind, "database \"{name}\" does not exist") };
        let dir = self.root.join(&real);
        if let Some(d) = open.get(&name.to_lowercase()) {
            if d.sessions.load(std::sync::atomic::Ordering::Acquire) > 0 {
                return err!(Other, "database \"{name}\" is in use by another session");
            }
            d.close();
            open.remove(&name.to_lowercase());
        }
        // Without its control file the folder no longer counts as a database, so a crash
        // during the removal cannot leave a half-deleted one behind.
        std::fs::remove_file(dir.join("control"))?;
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    pub fn close(&self) {
        for (_, d) in self.open.lock().unwrap().drain() {
            d.close();
        }
    }
}
