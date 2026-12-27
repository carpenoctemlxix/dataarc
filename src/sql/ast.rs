//! Syntax tree.

use crate::db::Isolation;
use crate::types::{DataType, Value};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}
impl BinOp {
    pub fn is_cmp(self) -> bool {
        use BinOp::*;
        matches!(self, Eq | Ne | Lt | Le | Gt | Ge)
    }
    /// The operator with its operands swapped.
    pub fn flip(self) -> BinOp {
        use BinOp::*;
        match self {
            Lt => Gt,
            Le => Ge,
            Gt => Lt,
            Ge => Le,
            o => o,
        }
    }
    pub fn text(self) -> &'static str {
        use BinOp::*;
        match self {
            Add => "+",
            Sub => "-",
            Mul => "*",
            Div => "/",
            Mod => "%",
            Concat => "||",
            Eq => "=",
            Ne => "<>",
            Lt => "<",
            Le => "<=",
            Gt => ">",
            Ge => ">=",
            And => "AND",
            Or => "OR",
        }
    }
}

#[derive(Clone, Debug)]
pub enum Expr {
    Lit(Value, DataType),
    Col { table: Option<String>, name: String, pos: usize },
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    IsNull(Box<Expr>, bool),
    Like { e: Box<Expr>, pat: Box<Expr>, esc: Option<char>, neg: bool, nocase: bool },
    Between { e: Box<Expr>, lo: Box<Expr>, hi: Box<Expr>, neg: bool },
    InList { e: Box<Expr>, list: Vec<Expr>, neg: bool },
    InQuery { e: Box<Expr>, q: Box<Query>, neg: bool },
    Exists(Box<Query>),
    Scalar(Box<Query>),
    Case { operand: Option<Box<Expr>>, whens: Vec<(Expr, Expr)>, other: Option<Box<Expr>> },
    Cast(Box<Expr>, DataType),
    Func { name: String, args: Vec<Expr>, distinct: bool, star: bool, pos: usize },
}

#[derive(Clone, Debug)]
pub enum SelectItem {
    Star(Option<String>),
    Expr(Expr, Option<String>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

#[derive(Clone, Debug)]
pub enum TableRef {
    Table { db: Option<String>, name: String, alias: Option<String> },
    Sub { q: Box<Query>, alias: String, cols: Vec<String> },
    Func { name: String, args: Vec<Expr>, alias: Option<String>, cols: Vec<String> },
    Join { l: Box<TableRef>, r: Box<TableRef>, kind: JoinKind, on: Option<Expr>, using: Vec<String> },
}

#[derive(Clone, Debug)]
pub struct Select {
    pub distinct: bool,
    pub top: Option<Expr>,
    pub items: Vec<SelectItem>,
    pub from: Option<TableRef>,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SetOp {
    Union,
    Intersect,
    Except,
}

#[derive(Clone, Debug)]
pub enum Body {
    Select(Box<Select>),
    Values(Vec<Vec<Expr>>),
    Set { op: SetOp, all: bool, l: Box<Body>, r: Box<Body> },
    Nested(Box<Query>),
}

#[derive(Clone, Debug)]
pub struct Cte {
    pub name: String,
    pub cols: Vec<String>,
    pub q: Query,
}

#[derive(Clone, Debug)]
pub struct Query {
    pub ctes: Vec<Cte>,
    pub body: Body,
    /// Expression, descending.
    pub order_by: Vec<(Expr, bool)>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

#[derive(Clone, Debug)]
pub struct ColumnSpec {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
    pub identity: bool,
    pub default: Option<String>,
    pub primary: bool,
    pub unique: bool,
}

#[derive(Clone, Debug)]
pub struct KeySpec {
    pub name: Option<String>,
    pub cols: Vec<String>,
    pub primary: bool,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Query(Query),
    Insert { table: String, cols: Vec<String>, source: Option<Query> },
    Update { table: String, alias: Option<String>, sets: Vec<(String, Expr)>, from: Option<TableRef>, filter: Option<Expr> },
    Delete { table: String, alias: Option<String>, filter: Option<Expr> },
    CreateTable { name: String, if_not_exists: bool, cols: Vec<ColumnSpec>, keys: Vec<KeySpec> },
    DropTable { names: Vec<String>, if_exists: bool },
    Truncate(String),
    CreateIndex { name: String, table: String, cols: Vec<String>, unique: bool, if_not_exists: bool },
    DropIndex { name: String, table: Option<String>, if_exists: bool },
    CreateDatabase { name: String, if_not_exists: bool, page_size: Option<usize> },
    DropDatabase { name: String, if_exists: bool },
    Use(String),
    Begin(Option<Isolation>),
    Commit,
    Rollback(Option<String>),
    Savepoint(String),
    Release(String),
    SetIsolation(Isolation),
    Explain(Box<Stmt>),
    Vacuum(Option<String>),
    Checkpoint,
}
