//! The object tree: databases, tables, views, columns, indexes and constraints.

use super::draw::Icon;
use super::work::TableInfo;
use std::collections::{BTreeSet, HashMap};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Database,
    /// A table or view.
    Table,
    Column,
    Index,
    Note,
}
#[derive(Clone)]
pub struct Row {
    pub kind: Kind,
    pub depth: i32,
    pub icon: Option<Icon>,
    pub text: String,
    pub detail: String,
    /// Whether the row is expanded, if it can be.
    pub open: Option<bool>,
    pub db: String,
    pub table: String,
}
impl Row {
    fn same(&self, o: &Row) -> bool {
        (self.kind, &self.text, &self.db, &self.table) == (o.kind, &o.text, &o.db, &o.table)
    }
}

#[derive(Default)]
pub struct Tree {
    pub names: Vec<String>,
    pub error: Option<String>,
    pub loaded: bool,
    pub open: BTreeSet<String>,
    open_tables: BTreeSet<(String, String)>,
    data: HashMap<String, Result<Vec<TableInfo>, String>>,
    pub rows: Vec<Row>,
    pub sel: Option<usize>,
    pub top: usize,
}

impl Tree {
    pub fn update(&mut self, names: Result<Vec<String>, String>, tables: Vec<(String, Result<Vec<TableInfo>, String>)>) {
        match names {
            Ok(n) => (self.names, self.error) = (n, None),
            Err(e) => self.error = Some(e),
        }
        self.loaded = true;
        self.open.retain(|d| self.names.contains(d));
        self.data.retain(|d, _| self.names.contains(d));
        self.data.extend(tables);
        self.build();
    }
    pub fn needs(&self, db: &str) -> bool {
        self.open.contains(db) && !self.data.contains_key(db)
    }
    pub fn find(&self, db: &str, table: &str) -> Option<&TableInfo> {
        self.data.get(db)?.as_ref().ok()?.iter().find(|t| t.name == table)
    }
    pub fn toggle(&mut self, i: usize, open: Option<bool>) {
        let Some(r) = self.rows.get(i).cloned() else { return };
        let Some(now) = r.open else { return };
        let to = open.unwrap_or(!now);
        if r.kind == Kind::Database {
            if to { self.open.insert(r.db); } else { self.open.remove(&r.db); }
        } else if to {
            self.open_tables.insert((r.db, r.table));
        } else {
            self.open_tables.remove(&(r.db, r.table));
        }
        self.build();
    }

    pub fn build(&mut self) {
        let old = self.sel.and_then(|i| self.rows.get(i).cloned());
        let mut v = Vec::new();
        let row = |kind, depth, icon, text: &str, detail: &str, open, db: &str, table: &str| Row {
            kind,
            depth,
            icon,
            text: text.into(),
            detail: detail.into(),
            open,
            db: db.into(),
            table: table.into(),
        };
        if let Some(e) = &self.error {
            v.push(row(Kind::Note, 0, None, e, "", None, "", ""));
        }
        for d in &self.names {
            let open = self.open.contains(d);
            v.push(row(Kind::Database, 0, Some(Icon::Database), d, "", Some(open), d, ""));
            if !open {
                continue;
            }
            match self.data.get(d) {
                None => v.push(row(Kind::Note, 1, None, "Opening…", "", None, d, "")),
                Some(Err(e)) => v.push(row(Kind::Note, 1, None, e, "", None, d, "")),
                Some(Ok(t)) if t.is_empty() => v.push(row(Kind::Note, 1, None, "No tables or views", "", None, d, "")),
                Some(Ok(tables)) => {
                    for t in tables {
                        let open = self.open_tables.contains(&(d.clone(), t.name.clone()));
                        v.push(row(Kind::Table, 1, Some(if t.view { Icon::View } else { Icon::Table }), &t.name, "", Some(open), d, &t.name));
                        if open {
                            if let Some(e) = &t.error {
                                v.push(row(Kind::Note, 2, None, e, "", None, d, &t.name));
                            }
                            for c in &t.cols {
                                let icon = if c.key { Icon::Key } else { Icon::Column };
                                v.push(row(Kind::Column, 2, Some(icon), &c.name, &c.detail, None, d, &t.name));
                            }
                            for i in &t.indexes {
                                v.push(row(Kind::Index, 2, Some(i.icon), &i.name, &i.detail, None, d, &t.name));
                            }
                        }
                    }
                }
            }
        }
        self.rows = v;
        self.sel = old.and_then(|o| self.rows.iter().position(|r| r.same(&o)));
    }
}
