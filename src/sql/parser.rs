//! Recursive-descent parser with precedence climbing for expressions.

use super::ast::*;
use super::lexer::*;
use crate::db::Isolation;
use crate::types::*;
use crate::util::*;

/// Bounds nesting, so hostile input cannot exhaust the stack.
const MAX_DEPTH: usize = 400;
const MAX_CHAIN: usize = 2000;

/// Words that end an expression or table name rather than serve as an implicit alias.
const RESERVED: [&str; 62] = [
    "SELECT", "FROM", "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "OFFSET", "UNION", "INTERSECT", "EXCEPT", "JOIN", "INNER",
    "LEFT", "RIGHT", "FULL", "CROSS", "ON", "USING", "AS", "SET", "VALUES", "AND", "OR", "NOT", "IN", "IS", "LIKE", "BETWEEN",
    "CASE", "WHEN", "THEN", "ELSE", "END", "ASC", "DESC", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "BEGIN", "COMMIT",
    "ROLLBACK", "WITH", "FETCH", "FOR", "ILIKE", "ESCAPE", "TRUNCATE", "USE", "EXPLAIN", "VACUUM", "CHECKPOINT", "SAVEPOINT",
    "RELEASE", "GO", "DISTINCT", "INTO", "NULL", "EXISTS", "TOP",
];

const STARTERS: [&str; 20] = [
    "SELECT", "WITH", "VALUES", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "TRUNCATE", "USE", "BEGIN", "COMMIT", "ROLLBACK",
    "SAVEPOINT", "RELEASE", "SET", "EXPLAIN", "VACUUM", "CHECKPOINT", "GO",
];

pub struct Parsed {
    pub stmt: Stmt,
    /// Byte range in the source text.
    pub start: usize,
    pub end: usize,
}

struct Parser<'a> {
    src: &'a str,
    t: Vec<Token>,
    i: usize,
    depth: usize,
    /// See `left_deep`.
    below: usize,
    levels: usize,
}

pub fn parse(src: &str) -> Result<Vec<Parsed>> {
    let mut p = Parser { src, t: lex(src)?, i: 0, depth: 0, below: 0, levels: 0 };
    let mut out = Vec::new();
    loop {
        while p.op(";") || p.kw("GO") {}
        if p.peek() == &Tok::Eof {
            return Ok(out);
        }
        let start = p.pos();
        let stmt = p.statement()?;
        out.push(Parsed { stmt, start, end: p.t[p.i - 1].end });
        // The semicolon may be left out before a word that starts a statement.
        let next_starts = matches!(p.peek(), Tok::Word(w) if STARTERS.iter().any(|s| w.eq_ignore_ascii_case(s)));
        if !matches!(p.peek(), Tok::Op(";") | Tok::Eof) && !next_starts {
            return p.unexpected("end of statement");
        }
    }
}

/// Parses a stored default expression.
pub fn parse_expr(src: &str) -> Result<Expr> {
    let mut p = Parser { src, t: lex(src)?, i: 0, depth: 0, below: 0, levels: 0 };
    p.expr()
}

impl Parser<'_> {
    fn peek(&self) -> &Tok {
        &self.t[self.i].tok
    }
    fn peek_at(&self, n: usize) -> &Tok {
        &self.t[(self.i + n).min(self.t.len() - 1)].tok
    }
    fn pos(&self) -> usize {
        self.t[self.i].pos
    }
    fn advance(&mut self) {
        if self.i + 1 < self.t.len() {
            self.i += 1;
        }
    }
    fn is_kw_at(&self, n: usize, k: &str) -> bool {
        matches!(self.peek_at(n), Tok::Word(w) if w.eq_ignore_ascii_case(k))
    }
    fn is_kw(&self, k: &str) -> bool {
        self.is_kw_at(0, k)
    }
    fn kw(&mut self, k: &str) -> bool {
        let y = self.is_kw(k);
        if y {
            self.advance();
        }
        y
    }
    /// Accepts a sequence of keywords, or nothing.
    fn kws(&mut self, ks: &[&str]) -> bool {
        let y = ks.iter().enumerate().all(|(n, k)| self.is_kw_at(n, k));
        if y {
            ks.iter().for_each(|_| self.advance());
        }
        y
    }
    fn op(&mut self, o: &str) -> bool {
        let y = matches!(self.peek(), Tok::Op(x) if *x == o);
        if y {
            self.advance();
        }
        y
    }
    fn unexpected<T>(&self, wanted: &str) -> Result<T> {
        let got = match self.peek() {
            Tok::Eof => "end of input".to_string(),
            _ => format!("'{}'", &self.src[self.t[self.i].pos..self.t[self.i].end]),
        };
        syntax(self.pos(), format!("expected {wanted}, found {got}"))
    }
    fn need_kw(&mut self, k: &str) -> Result<()> {
        if self.kw(k) { Ok(()) } else { self.unexpected(k) }
    }
    fn need_op(&mut self, o: &str) -> Result<()> {
        if self.op(o) { Ok(()) } else { self.unexpected(&format!("'{o}'")) }
    }
    fn reserved(w: &str) -> bool {
        RESERVED.iter().any(|r| w.eq_ignore_ascii_case(r))
    }
    fn ident(&mut self, what: &str) -> Result<String> {
        match self.peek().clone() {
            Tok::Quoted(s) => {
                self.advance();
                Ok(s)
            }
            Tok::Word(s) if !Self::reserved(&s) => {
                self.advance();
                Ok(s)
            }
            _ => self.unexpected(what),
        }
    }
    fn ident_list(&mut self) -> Result<Vec<String>> {
        self.need_op("(")?;
        let mut v = vec![self.ident("a column name")?];
        while self.op(",") {
            v.push(self.ident("a column name")?);
        }
        self.need_op(")")?;
        Ok(v)
    }
    fn int(&mut self, what: &str) -> Result<u64> {
        if let Tok::Num(n) = self.peek() {
            if let Ok(v) = n.parse() {
                self.advance();
                return Ok(v);
            }
        }
        self.unexpected(what)
    }
    /// `name`, `db.name`, or `db.dbo.name`. The dbo schema is accepted for familiarity.
    fn table_name(&mut self) -> Result<(Option<String>, String)> {
        let mut parts = vec![self.ident("a table name")?];
        while self.op(".") {
            parts.push(self.ident("a table name")?);
        }
        let name = parts.pop().unwrap();
        if parts.last().is_some_and(|s| s.eq_ignore_ascii_case("dbo")) {
            parts.pop();
        }
        if parts.len() > 1 {
            return syntax(self.pos(), "too many parts in the table name");
        }
        Ok((parts.pop(), name))
    }
    fn if_exists(&mut self) -> bool {
        self.kws(&["IF", "EXISTS"])
    }
    fn if_not_exists(&mut self) -> bool {
        self.kws(&["IF", "NOT", "EXISTS"])
    }
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return syntax(self.pos(), "statement is nested too deeply");
        }
        let r = f(self);
        self.depth -= 1;
        r
    }
    /// Runs a function that builds a tree by wrapping what it has so far, once per
    /// operator: `a + b + c` becomes `(a + b) + c`. Such a tree gets deeper without the
    /// parser recursing, so `nested` does not see it, and one such run can sit at the
    /// bottom of the next. The function calls `deeper` for every level it adds.
    ///
    /// `levels` counts the levels of the run in progress, including the deepest run
    /// inside any of its operands. `below` is the deepest run finished since the last
    /// level was added. Code that later walks the tree recurses once per level.
    fn left_deep<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let (below, levels) = (std::mem::take(&mut self.below), std::mem::take(&mut self.levels));
        let r = f(self);
        self.below = below.max(self.levels).max(self.below);
        self.levels = levels;
        r
    }
    fn deeper(&mut self) -> Result<()> {
        self.levels = self.levels.max(self.below) + 1;
        self.below = 0;
        if self.levels > MAX_CHAIN {
            return syntax(self.pos(), "statement is nested too deeply");
        }
        Ok(())
    }

    // ------------------------------------------------------------ statements

    fn statement(&mut self) -> Result<Stmt> {
        if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") || self.peek() == &Tok::Op("(") {
            return Ok(Stmt::Query(self.query()?));
        }
        if self.kw("INSERT") {
            self.kw("INTO");
            let table = self.table_name()?.1;
            let cols = if self.peek() == &Tok::Op("(") && !self.is_kw_at(1, "SELECT") { self.ident_list()? } else { vec![] };
            let source = if self.kws(&["DEFAULT", "VALUES"]) { None } else { Some(self.query()?) };
            return Ok(Stmt::Insert { table, cols, source });
        }
        if self.kw("UPDATE") {
            let table = self.table_name()?.1;
            let alias = self.alias()?;
            self.need_kw("SET")?;
            let mut sets = Vec::new();
            loop {
                let mut c = self.ident("a column name")?;
                if self.op(".") {
                    c = self.ident("a column name")?;
                }
                self.need_op("=")?;
                sets.push((c, self.expr()?));
                if !self.op(",") {
                    break;
                }
            }
            let from = if self.kw("FROM") { Some(self.table_refs()?) } else { None };
            let filter = if self.kw("WHERE") { Some(self.expr()?) } else { None };
            return Ok(Stmt::Update { table, alias, sets, from, filter });
        }
        if self.kw("DELETE") {
            self.kw("FROM");
            let table = self.table_name()?.1;
            let alias = self.alias()?;
            let filter = if self.kw("WHERE") { Some(self.expr()?) } else { None };
            return Ok(Stmt::Delete { table, alias, filter });
        }
        if self.kw("CREATE") {
            if self.kw("TABLE") {
                return self.create_table();
            }
            if self.kw("DATABASE") {
                let if_not_exists = self.if_not_exists();
                let name = self.ident("a database name")?;
                let mut page_size = None;
                if self.kw("WITH") {
                    self.need_kw("PAGE_SIZE")?;
                    self.op("=");
                    page_size = Some(self.int("a page size")? as usize);
                }
                return Ok(Stmt::CreateDatabase { name, if_not_exists, page_size });
            }
            let unique = self.kw("UNIQUE");
            if self.kw("INDEX") {
                let if_not_exists = self.if_not_exists();
                let name = self.ident("an index name")?;
                self.need_kw("ON")?;
                let table = self.table_name()?.1;
                self.need_op("(")?;
                let mut cols = Vec::new();
                loop {
                    cols.push(self.ident("a column name")?);
                    // Indexes scan both ways, so a direction makes no difference.
                    if !self.kw("ASC") {
                        self.kw("DESC");
                    }
                    if !self.op(",") {
                        break;
                    }
                }
                self.need_op(")")?;
                return Ok(Stmt::CreateIndex { name, table, cols, unique, if_not_exists });
            }
            return self.unexpected("TABLE, INDEX or DATABASE");
        }
        if self.kw("DROP") {
            if self.kw("TABLE") {
                let if_exists = self.if_exists();
                let mut names = vec![self.table_name()?.1];
                while self.op(",") {
                    names.push(self.table_name()?.1);
                }
                return Ok(Stmt::DropTable { names, if_exists });
            }
            if self.kw("DATABASE") {
                let if_exists = self.if_exists();
                return Ok(Stmt::DropDatabase { if_exists, name: self.ident("a database name")? });
            }
            if self.kw("INDEX") {
                let if_exists = self.if_exists();
                let name = self.ident("an index name")?;
                let table = if self.kw("ON") { Some(self.table_name()?.1) } else { None };
                return Ok(Stmt::DropIndex { name, table, if_exists });
            }
            return self.unexpected("TABLE, INDEX or DATABASE");
        }
        if self.kw("TRUNCATE") {
            self.kw("TABLE");
            return Ok(Stmt::Truncate(self.table_name()?.1));
        }
        if self.kw("USE") {
            return Ok(Stmt::Use(self.ident("a database name")?));
        }
        if self.kw("BEGIN") {
            if !self.kw("TRANSACTION") && !self.kw("TRAN") {
                self.kw("WORK");
            }
            let iso = if self.kws(&["ISOLATION", "LEVEL"]) { Some(self.isolation()?) } else { None };
            return Ok(Stmt::Begin(iso));
        }
        if self.kw("COMMIT") {
            self.txn_word();
            return Ok(Stmt::Commit);
        }
        if self.kw("ROLLBACK") {
            self.txn_word();
            if self.kw("TO") {
                self.kw("SAVEPOINT");
                return Ok(Stmt::Rollback(Some(self.ident("a savepoint name")?)));
            }
            return Ok(Stmt::Rollback(None));
        }
        if self.kw("SAVEPOINT") {
            return Ok(Stmt::Savepoint(self.ident("a savepoint name")?));
        }
        if self.kw("RELEASE") {
            self.kw("SAVEPOINT");
            return Ok(Stmt::Release(self.ident("a savepoint name")?));
        }
        if self.kw("SET") {
            self.need_kw("TRANSACTION")?;
            self.need_kw("ISOLATION")?;
            self.need_kw("LEVEL")?;
            return Ok(Stmt::SetIsolation(self.isolation()?));
        }
        if self.kw("EXPLAIN") {
            return Ok(Stmt::Explain(Box::new(self.nested(|p| p.statement())?)));
        }
        if self.kw("VACUUM") {
            let t = if matches!(self.peek(), Tok::Word(w) if !Self::reserved(w)) || matches!(self.peek(), Tok::Quoted(_)) {
                Some(self.table_name()?.1)
            } else {
                None
            };
            return Ok(Stmt::Vacuum(t));
        }
        if self.kw("CHECKPOINT") {
            return Ok(Stmt::Checkpoint);
        }
        self.unexpected("a statement")
    }

    fn txn_word(&mut self) {
        if !self.kw("TRANSACTION") && !self.kw("TRAN") {
            self.kw("WORK");
        }
    }

    fn isolation(&mut self) -> Result<Isolation> {
        if self.kws(&["READ", "COMMITTED"]) {
            return Ok(Isolation::ReadCommitted);
        }
        if self.kw("SNAPSHOT") || self.kws(&["REPEATABLE", "READ"]) {
            return Ok(Isolation::Snapshot);
        }
        self.unexpected("READ COMMITTED, REPEATABLE READ or SNAPSHOT")
    }

    fn create_table(&mut self) -> Result<Stmt> {
        let if_not_exists = self.if_not_exists();
        let name = self.table_name()?.1;
        self.need_op("(")?;
        let mut cols: Vec<ColumnSpec> = Vec::new();
        let mut keys = Vec::new();
        loop {
            let cname = if self.kw("CONSTRAINT") { Some(self.ident("a constraint name")?) } else { None };
            if self.kws(&["PRIMARY", "KEY"]) {
                self.clustered();
                keys.push(KeySpec { name: cname, cols: self.ident_list()?, primary: true });
            } else if self.is_kw("UNIQUE") {
                self.advance();
                self.clustered();
                keys.push(KeySpec { name: cname, cols: self.ident_list()?, primary: false });
            } else if cname.is_some() {
                return self.unexpected("PRIMARY KEY or UNIQUE");
            } else {
                let name = self.ident("a column name")?;
                let ty = self.data_type()?;
                let mut c = ColumnSpec { name, ty, not_null: false, identity: false, default: None, primary: false, unique: false };
                loop {
                    if self.kws(&["NOT", "NULL"]) {
                        c.not_null = true;
                    } else if self.kw("NULL") {
                    } else if self.kws(&["PRIMARY", "KEY"]) {
                        self.clustered();
                        c.primary = true;
                        c.not_null = true;
                    } else if self.kw("UNIQUE") {
                        c.unique = true;
                    } else if self.kw("IDENTITY") {
                        if self.op("(") {
                            let ok = self.int("1")? == 1 && self.op(",") && self.int("1")? == 1;
                            if !ok {
                                return syntax(self.pos(), "only IDENTITY(1,1) is supported");
                            }
                            self.need_op(")")?;
                        }
                        c.identity = true;
                        c.not_null = true;
                    } else if self.kw("AUTO_INCREMENT") || self.kw("AUTOINCREMENT") {
                        c.identity = true;
                        c.not_null = true;
                    } else if self.kw("DEFAULT") {
                        let from = self.pos();
                        self.additive()?;
                        let text = self.src[from..self.t[self.i - 1].end].to_string();
                        if text.contains(['\x1e', '\x1f']) {
                            return syntax(from, "invalid character in the default");
                        }
                        c.default = Some(text);
                    } else {
                        break;
                    }
                }
                cols.push(c);
            }
            if !self.op(",") {
                break;
            }
        }
        self.need_op(")")?;
        Ok(Stmt::CreateTable { name, if_not_exists, cols, keys })
    }

    fn clustered(&mut self) {
        if !self.kw("CLUSTERED") {
            self.kw("NONCLUSTERED");
        }
    }

    fn data_type(&mut self) -> Result<DataType> {
        let pos = self.pos();
        let Tok::Word(w) = self.peek().clone() else {
            // [int] is how scripting tools like to write types.
            if let Tok::Quoted(w) = self.peek().clone() {
                self.t[self.i].tok = Tok::Word(w);
                return self.data_type();
            }
            return self.unexpected("a data type");
        };
        self.advance();
        let ty = match &w.to_ascii_uppercase()[..] {
            "INT" | "INTEGER" | "INT4" => DataType::Int,
            "BIGINT" | "INT8" => DataType::BigInt,
            "SMALLINT" | "TINYINT" | "INT2" => DataType::SmallInt,
            "FLOAT" | "REAL" | "FLOAT8" | "FLOAT4" => {
                if self.op("(") {
                    self.int("a precision")?;
                    self.need_op(")")?;
                }
                DataType::Float
            }
            "DOUBLE" => {
                self.kw("PRECISION");
                DataType::Float
            }
            "BOOLEAN" | "BOOL" | "BIT" => DataType::Bool,
            "DATE" => DataType::Date,
            "TIMESTAMP" | "DATETIME" | "DATETIME2" => DataType::Timestamp,
            "TEXT" | "STRING" => DataType::Text(None),
            "VARCHAR" | "NVARCHAR" | "CHAR" | "NCHAR" => {
                let mut n = None;
                if self.op("(") {
                    if !self.kw("MAX") {
                        n = Some(self.int("a length")?);
                        if n.is_some_and(|n| n == 0 || n > 1 << 30) {
                            return syntax(pos, "length must be between 1 and 1073741824");
                        }
                    }
                    self.need_op(")")?;
                }
                DataType::Text(n.map(|n| n as u32))
            }
            "DECIMAL" | "NUMERIC" | "MONEY" => {
                return syntax(pos, format!("{} is not supported; use FLOAT, or BIGINT with a fixed scale", w.to_uppercase()))
            }
            _ => return syntax(pos, format!("unknown data type '{w}'")),
        };
        Ok(ty)
    }

    // ------------------------------------------------------------ queries

    fn query(&mut self) -> Result<Query> {
        self.nested(|p| p.query_inner())
    }
    fn query_inner(&mut self) -> Result<Query> {
        let mut ctes = Vec::new();
        if self.kw("WITH") {
            loop {
                let name = self.ident("a name")?;
                let cols = if self.peek() == &Tok::Op("(") { self.ident_list()? } else { vec![] };
                self.need_kw("AS")?;
                self.need_op("(")?;
                let q = self.query()?;
                self.need_op(")")?;
                ctes.push(Cte { name, cols, q });
                if !self.op(",") {
                    break;
                }
            }
        }
        let body = self.body()?;
        let mut order_by = Vec::new();
        if self.kws(&["ORDER", "BY"]) {
            loop {
                let e = self.expr()?;
                let desc = self.kw("DESC");
                if !desc {
                    self.kw("ASC");
                }
                order_by.push((e, desc));
                if !self.op(",") {
                    break;
                }
            }
        }
        let (mut limit, mut offset) = (None, None);
        loop {
            if limit.is_none() && self.kw("LIMIT") {
                if !self.kw("ALL") {
                    limit = Some(self.expr()?);
                }
            } else if offset.is_none() && self.kw("OFFSET") {
                offset = Some(self.expr()?);
                if !self.kw("ROWS") {
                    self.kw("ROW");
                }
            } else if limit.is_none() && self.kw("FETCH") {
                if !self.kw("NEXT") {
                    self.need_kw("FIRST")?;
                }
                limit = Some(self.expr()?);
                if !self.kw("ROWS") {
                    self.kw("ROW");
                }
                self.need_kw("ONLY")?;
            } else {
                break;
            }
        }
        Ok(Query { ctes, body, order_by, limit, offset })
    }

    fn body(&mut self) -> Result<Body> {
        self.left_deep(|p| p.body_run())
    }
    fn body_run(&mut self) -> Result<Body> {
        let mut l = self.body_term()?;
        let mut n = 0;
        loop {
            let op = if self.kw("UNION") {
                SetOp::Union
            } else if self.kw("EXCEPT") {
                SetOp::Except
            } else {
                return Ok(l);
            };
            n += 1;
            if n > MAX_DEPTH {
                return syntax(self.pos(), "too many set operations");
            }
            let all = self.kw("ALL");
            if !all {
                self.kw("DISTINCT");
            }
            let r = self.body_term()?;
            l = Body::Set { op, all, l: Box::new(l), r: Box::new(r) };
            self.deeper()?;
        }
    }
    /// INTERSECT binds tighter than UNION and EXCEPT.
    fn body_term(&mut self) -> Result<Body> {
        self.left_deep(|p| {
            let mut l = p.body_primary()?;
            while p.kw("INTERSECT") {
                let all = p.kw("ALL");
                let r = p.body_primary()?;
                l = Body::Set { op: SetOp::Intersect, all, l: Box::new(l), r: Box::new(r) };
                p.deeper()?;
            }
            Ok(l)
        })
    }
    fn body_primary(&mut self) -> Result<Body> {
        if self.op("(") {
            let q = self.query()?;
            self.need_op(")")?;
            return Ok(Body::Nested(Box::new(q)));
        }
        if self.kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.need_op("(")?;
                rows.push(self.expr_list()?);
                self.need_op(")")?;
                if !self.op(",") {
                    break;
                }
            }
            return Ok(Body::Values(rows));
        }
        self.need_kw("SELECT")?;
        let distinct = self.kw("DISTINCT");
        if !distinct {
            self.kw("ALL");
        }
        let mut top = None;
        if self.kw("TOP") {
            top = Some(if self.op("(") {
                let e = self.expr()?;
                self.need_op(")")?;
                e
            } else {
                Expr::Lit(Value::Int(self.int("a row count")? as i64), DataType::BigInt)
            });
        }
        let mut items = Vec::new();
        loop {
            items.push(self.select_item()?);
            if !self.op(",") {
                break;
            }
        }
        let from = if self.kw("FROM") { Some(self.table_refs()?) } else { None };
        let filter = if self.kw("WHERE") { Some(self.expr()?) } else { None };
        let group_by = if self.kws(&["GROUP", "BY"]) { self.expr_list()? } else { vec![] };
        let having = if self.kw("HAVING") { Some(self.expr()?) } else { None };
        Ok(Body::Select(Box::new(Select { distinct, top, items, from, filter, group_by, having })))
    }

    fn select_item(&mut self) -> Result<SelectItem> {
        if self.op("*") {
            return Ok(SelectItem::Star(None));
        }
        if matches!(self.peek(), Tok::Word(_) | Tok::Quoted(_)) && self.peek_at(1) == &Tok::Op(".") && self.peek_at(2) == &Tok::Op("*") {
            let t = self.ident("a table name")?;
            self.advance();
            self.advance();
            return Ok(SelectItem::Star(Some(t)));
        }
        let e = self.expr()?;
        let alias = if self.kw("AS") {
            match self.peek().clone() {
                // Any word will do after AS, as will a string.
                Tok::Word(w) | Tok::Quoted(w) | Tok::Str(w) => {
                    self.advance();
                    Some(w)
                }
                _ => return self.unexpected("an alias"),
            }
        } else {
            self.alias()?
        };
        Ok(SelectItem::Expr(e, alias))
    }

    fn alias(&mut self) -> Result<Option<String>> {
        if self.kw("AS") {
            return Ok(Some(self.ident("an alias")?));
        }
        match self.peek() {
            Tok::Quoted(_) => Ok(Some(self.ident("an alias")?)),
            Tok::Word(w) if !Self::reserved(w) => Ok(Some(self.ident("an alias")?)),
            _ => Ok(None),
        }
    }

    fn table_refs(&mut self) -> Result<TableRef> {
        self.left_deep(|p| {
            let mut l = p.joined()?;
            while p.op(",") {
                let r = p.joined()?;
                l = TableRef::Join { l: Box::new(l), r: Box::new(r), kind: JoinKind::Inner, on: None, using: vec![] };
                p.deeper()?;
            }
            Ok(l)
        })
    }
    fn joined(&mut self) -> Result<TableRef> {
        self.left_deep(|p| p.joined_run())
    }
    fn joined_run(&mut self) -> Result<TableRef> {
        let mut l = self.table_primary()?;
        let mut n = 0;
        loop {
            let cross = self.kws(&["CROSS", "JOIN"]);
            let kind = if cross || self.kw("JOIN") || self.kws(&["INNER", "JOIN"]) {
                JoinKind::Inner
            } else if self.kws(&["LEFT", "JOIN"]) || self.kws(&["LEFT", "OUTER", "JOIN"]) {
                JoinKind::Left
            } else if self.kws(&["RIGHT", "JOIN"]) || self.kws(&["RIGHT", "OUTER", "JOIN"]) {
                JoinKind::Right
            } else if self.kws(&["FULL", "JOIN"]) || self.kws(&["FULL", "OUTER", "JOIN"]) {
                JoinKind::Full
            } else {
                return Ok(l);
            };
            n += 1;
            if n > 63 {
                return syntax(self.pos(), "too many joins");
            }
            let r = self.table_primary()?;
            let (mut on, mut using) = (None, vec![]);
            if !cross {
                if self.kw("USING") {
                    using = self.ident_list()?;
                } else {
                    self.need_kw("ON")?;
                    on = Some(self.expr()?);
                }
            }
            l = TableRef::Join { l: Box::new(l), r: Box::new(r), kind, on, using };
            self.deeper()?;
        }
    }
    fn table_primary(&mut self) -> Result<TableRef> {
        if self.op("(") {
            if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") {
                let q = self.query()?;
                self.need_op(")")?;
                let Some(alias) = self.alias()? else { return self.unexpected("an alias for the subquery") };
                let cols = if self.peek() == &Tok::Op("(") { self.ident_list()? } else { vec![] };
                return Ok(TableRef::Sub { q: Box::new(q), alias, cols });
            }
            let t = self.nested(|p| p.table_refs())?;
            self.need_op(")")?;
            return Ok(t);
        }
        let (db, name) = self.table_name()?;
        if db.is_none() && self.op("(") {
            let args = if self.peek() == &Tok::Op(")") { vec![] } else { self.expr_list()? };
            self.need_op(")")?;
            let alias = self.alias()?;
            let cols = if alias.is_some() && self.peek() == &Tok::Op("(") { self.ident_list()? } else { vec![] };
            return Ok(TableRef::Func { name, args, alias, cols });
        }
        let alias = self.alias()?;
        Ok(TableRef::Table { db, name, alias })
    }

    // ------------------------------------------------------------ expressions

    fn expr_list(&mut self) -> Result<Vec<Expr>> {
        let mut v = vec![self.expr()?];
        while self.op(",") {
            v.push(self.expr()?);
        }
        Ok(v)
    }
    pub fn expr(&mut self) -> Result<Expr> {
        self.nested(|p| p.chain(&["OR"], |p| p.chain(&["AND"], |p| p.not())))
    }
    /// A left-associative run of AND or OR, built as a balanced tree to keep it shallow.
    fn chain(&mut self, word: &[&str; 1], next: impl Fn(&mut Self) -> Result<Expr>) -> Result<Expr> {
        let mut v = vec![next(self)?];
        while self.kw(word[0]) {
            v.push(next(self)?);
        }
        let op = if word[0] == "OR" { BinOp::Or } else { BinOp::And };
        fn build(op: BinOp, mut v: Vec<Expr>) -> Expr {
            if v.len() == 1 {
                return v.pop().unwrap();
            }
            let r = v.split_off(v.len().div_ceil(2));
            Expr::Bin(op, Box::new(build(op, v)), Box::new(build(op, r)))
        }
        Ok(build(op, v))
    }
    fn not(&mut self) -> Result<Expr> {
        if self.kw("NOT") {
            return Ok(Expr::Not(Box::new(self.nested(|p| p.not())?)));
        }
        self.comparison()
    }
    fn comparison(&mut self) -> Result<Expr> {
        self.left_deep(|p| p.comparison_run())
    }
    fn comparison_run(&mut self) -> Result<Expr> {
        let mut l = self.additive()?;
        let mut n = 0;
        loop {
            n += 1;
            if n > MAX_DEPTH {
                return syntax(self.pos(), "expression is too long");
            }
            let op = match self.peek() {
                Tok::Op("=") => Some(BinOp::Eq),
                Tok::Op("<>") => Some(BinOp::Ne),
                Tok::Op("<") => Some(BinOp::Lt),
                Tok::Op("<=") => Some(BinOp::Le),
                Tok::Op(">") => Some(BinOp::Gt),
                Tok::Op(">=") => Some(BinOp::Ge),
                _ => None,
            };
            if let Some(op) = op {
                self.advance();
                let r = self.additive()?;
                l = Expr::Bin(op, Box::new(l), Box::new(r));
                self.deeper()?;
                continue;
            }
            if self.kw("IS") {
                let neg = self.kw("NOT");
                if self.kw("NULL") {
                    l = Expr::IsNull(Box::new(l), neg);
                    self.deeper()?;
                    continue;
                }
                return self.unexpected("NULL");
            }
            let neg = self.is_kw("NOT") && ["IN", "LIKE", "ILIKE", "BETWEEN"].iter().any(|k| self.is_kw_at(1, k));
            if neg {
                self.advance();
            }
            if self.kw("IN") {
                self.need_op("(")?;
                if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") {
                    let q = self.query()?;
                    l = Expr::InQuery { e: Box::new(l), q: Box::new(q), neg };
                } else {
                    l = Expr::InList { e: Box::new(l), list: self.expr_list()?, neg };
                }
                self.need_op(")")?;
            } else if self.is_kw("LIKE") || self.is_kw("ILIKE") {
                let nocase = self.is_kw("ILIKE");
                self.advance();
                let pat = self.additive()?;
                let mut esc = None;
                if self.kw("ESCAPE") {
                    match self.peek().clone() {
                        Tok::Str(s) if s.chars().count() == 1 => {
                            esc = s.chars().next();
                            self.advance();
                        }
                        _ => return self.unexpected("a single character"),
                    }
                }
                l = Expr::Like { e: Box::new(l), pat: Box::new(pat), esc, neg, nocase };
            } else if self.kw("BETWEEN") {
                let lo = self.additive()?;
                self.need_kw("AND")?;
                let hi = self.additive()?;
                l = Expr::Between { e: Box::new(l), lo: Box::new(lo), hi: Box::new(hi), neg };
            } else {
                return Ok(l);
            }
            self.deeper()?;
        }
    }
    fn additive(&mut self) -> Result<Expr> {
        self.left_deep(|p| p.additive_run())
    }
    fn additive_run(&mut self) -> Result<Expr> {
        let mut l = self.multiplicative()?;
        let mut n = 0;
        loop {
            let op = match self.peek() {
                Tok::Op("+") => BinOp::Add,
                Tok::Op("-") => BinOp::Sub,
                Tok::Op("||") => BinOp::Concat,
                _ => return Ok(l),
            };
            n += 1;
            if n > MAX_CHAIN {
                return syntax(self.pos(), "expression is too long");
            }
            self.advance();
            let r = self.multiplicative()?;
            l = Expr::Bin(op, Box::new(l), Box::new(r));
            self.deeper()?;
        }
    }
    fn multiplicative(&mut self) -> Result<Expr> {
        self.left_deep(|p| p.multiplicative_run())
    }
    fn multiplicative_run(&mut self) -> Result<Expr> {
        let mut l = self.unary()?;
        let mut n = 0;
        loop {
            let op = match self.peek() {
                Tok::Op("*") => BinOp::Mul,
                Tok::Op("/") => BinOp::Div,
                Tok::Op("%") => BinOp::Mod,
                _ => return Ok(l),
            };
            n += 1;
            if n > MAX_CHAIN {
                return syntax(self.pos(), "expression is too long");
            }
            self.advance();
            let r = self.unary()?;
            l = Expr::Bin(op, Box::new(l), Box::new(r));
            self.deeper()?;
        }
    }
    fn unary(&mut self) -> Result<Expr> {
        if self.op("-") {
            // Fold the sign into literals, which is the only way to write i64::MIN.
            if let Tok::Num(n) = self.peek().clone() {
                self.advance();
                let e = self.number(&format!("-{n}"))?;
                return self.postfix(e);
            }
            return Ok(Expr::Neg(Box::new(self.nested(|p| p.unary())?)));
        }
        if self.op("+") {
            return self.nested(|p| p.unary());
        }
        let e = self.primary()?;
        self.postfix(e)
    }
    fn postfix(&mut self, mut e: Expr) -> Result<Expr> {
        while self.op("::") {
            e = Expr::Cast(Box::new(e), self.data_type()?);
            // Counted in the run this operand belongs to.
            self.deeper()?;
        }
        Ok(e)
    }
    fn number(&self, s: &str) -> Result<Expr> {
        if let Ok(i) = s.parse::<i64>() {
            let ty = if i32::try_from(i).is_ok() { DataType::Int } else { DataType::BigInt };
            return Ok(Expr::Lit(Value::Int(i), ty));
        }
        match s.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(Expr::Lit(Value::Float(f), DataType::Float)),
            _ => syntax(self.t[self.i.max(1) - 1].pos, "invalid number"),
        }
    }

    fn primary(&mut self) -> Result<Expr> {
        let pos = self.pos();
        match self.peek().clone() {
            Tok::Num(n) => {
                self.advance();
                self.number(&n)
            }
            Tok::Str(s) => {
                self.advance();
                Ok(Expr::Lit(Value::Str(s.into()), DataType::Text(None)))
            }
            Tok::Op("(") => {
                self.advance();
                let e = if self.is_kw("SELECT") || self.is_kw("WITH") {
                    Expr::Scalar(Box::new(self.query()?))
                } else {
                    self.expr()?
                };
                self.need_op(")")?;
                Ok(e)
            }
            Tok::Word(w) => self.word(&w, pos),
            Tok::Quoted(_) => self.column(pos),
            _ => self.unexpected("an expression"),
        }
    }

    fn column(&mut self, pos: usize) -> Result<Expr> {
        let mut parts = vec![self.ident("a column name")?];
        while self.op(".") {
            parts.push(match self.peek().clone() {
                Tok::Word(w) | Tok::Quoted(w) => {
                    self.advance();
                    w
                }
                _ => return self.unexpected("a column name"),
            });
        }
        let name = parts.pop().unwrap();
        Ok(Expr::Col { table: parts.pop(), name, pos })
    }

    fn word(&mut self, w: &str, pos: usize) -> Result<Expr> {
        let up = w.to_ascii_uppercase();
        let call = self.peek_at(1) == &Tok::Op("(");
        match &up[..] {
            "NULL" => {
                self.advance();
                return Ok(Expr::Lit(Value::Null, DataType::Null));
            }
            "TRUE" | "FALSE" => {
                self.advance();
                return Ok(Expr::Lit(Value::Bool(up == "TRUE"), DataType::Bool));
            }
            "CURRENT_TIMESTAMP" | "CURRENT_DATE" if !call => {
                self.advance();
                return Ok(Expr::Func { name: up, args: vec![], distinct: false, star: false, pos });
            }
            "DATE" | "TIMESTAMP" if matches!(self.peek_at(1), Tok::Str(_)) => {
                self.advance();
                let s = self.primary()?;
                return Ok(Expr::Cast(Box::new(s), if up == "DATE" { DataType::Date } else { DataType::Timestamp }));
            }
            "EXISTS" if call => {
                self.advance();
                self.advance();
                let q = self.query()?;
                self.need_op(")")?;
                return Ok(Expr::Exists(Box::new(q)));
            }
            "CASE" => {
                self.advance();
                let operand = if self.is_kw("WHEN") { None } else { Some(Box::new(self.expr()?)) };
                let mut whens = Vec::new();
                while self.kw("WHEN") {
                    let c = self.expr()?;
                    self.need_kw("THEN")?;
                    whens.push((c, self.expr()?));
                }
                if whens.is_empty() {
                    return self.unexpected("WHEN");
                }
                let other = if self.kw("ELSE") { Some(Box::new(self.expr()?)) } else { None };
                self.need_kw("END")?;
                return Ok(Expr::Case { operand, whens, other });
            }
            "CAST" if call => {
                self.advance();
                self.advance();
                let e = self.expr()?;
                self.need_kw("AS")?;
                let ty = self.data_type()?;
                self.need_op(")")?;
                return Ok(Expr::Cast(Box::new(e), ty));
            }
            "EXTRACT" if call => {
                self.advance();
                self.advance();
                let part = self.ident("a date part")?.to_ascii_uppercase();
                self.need_kw("FROM")?;
                let e = self.expr()?;
                self.need_op(")")?;
                return Ok(Expr::Func { name: part, args: vec![e], distinct: false, star: false, pos });
            }
            _ => {}
        }
        // LEFT and RIGHT are join words, but also functions.
        if call && (!Self::reserved(w) || up == "LEFT" || up == "RIGHT") {
            self.advance();
            self.advance();
            if self.op("*") {
                self.need_op(")")?;
                return Ok(Expr::Func { name: up, args: vec![], distinct: false, star: true, pos });
            }
            let distinct = self.kw("DISTINCT");
            let mut args = Vec::new();
            if self.peek() != &Tok::Op(")") {
                // DATEADD(day, ...) names its unit with a bare word.
                if (up == "DATEADD" || up == "DATEDIFF") && matches!(self.peek(), Tok::Word(_)) {
                    let u = self.ident("a date part")?;
                    args.push(Expr::Lit(Value::Str(u.to_uppercase().into()), DataType::Text(None)));
                    self.need_op(",")?;
                }
                args.extend(self.expr_list()?);
            }
            self.need_op(")")?;
            return Ok(Expr::Func { name: up, args, distinct, star: false, pos });
        }
        self.column(pos)
    }
}
