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
    Func { name: String, args: Vec<Expr>, distinct: bool, star: bool, over: Option<Box<Over>>, pos: usize },
}

/// Where a window frame starts or ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Edge {
    /// UNBOUNDED PRECEDING
    Start,
    Preceding(u64),
    Current,
    Following(u64),
    /// UNBOUNDED FOLLOWING
    End,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Frame {
    /// ROWS counts rows. RANGE treats rows that are equal in the order as one.
    pub rows: bool,
    pub lo: Edge,
    pub hi: Edge,
}
#[derive(Clone, Debug)]
pub struct WindowSpec {
    pub partition: Vec<Expr>,
    pub order: Vec<(Expr, bool)>,
    pub frame: Option<Frame>,
}
#[derive(Clone, Debug)]
pub enum Over {
    /// A window defined in the WINDOW clause.
    Named(String, usize),
    Spec(WindowSpec),
}

impl Expr {
    /// Calls `f` on this node and on everything below it, except inside subqueries.
    pub fn walk(&self, f: &mut dyn FnMut(&Expr)) {
        f(self);
        let mut go = |v: &[&Expr]| v.iter().for_each(|e| e.walk(f));
        match self {
            Expr::Lit(..) | Expr::Col { .. } | Expr::Exists(_) | Expr::Scalar(_) => {}
            Expr::Neg(e) | Expr::Not(e) | Expr::IsNull(e, _) | Expr::Cast(e, _) | Expr::InQuery { e, .. } => go(&[e]),
            Expr::Bin(_, a, b) => go(&[a, b]),
            Expr::Like { e, pat, .. } => go(&[e, pat]),
            Expr::Between { e, lo, hi, .. } => go(&[e, lo, hi]),
            Expr::InList { e, list, .. } => {
                go(&[e]);
                list.iter().for_each(|e| go(&[e]));
            }
            Expr::Case { operand, whens, other } => {
                operand.iter().chain(other).for_each(|e| go(&[e]));
                whens.iter().for_each(|(a, b)| go(&[a, b]));
            }
            Expr::Func { args, over, .. } => {
                args.iter().for_each(|e| go(&[e]));
                if let Some(Over::Spec(w)) = over.as_deref() {
                    w.partition.iter().chain(w.order.iter().map(|o| &o.0)).for_each(|e| go(&[e]));
                }
            }
        }
    }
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
    pub windows: Vec<(String, WindowSpec)>,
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
}

/// What happens to the referencing rows when the referenced row goes away.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RefAction {
    NoAction,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Clone, Debug)]
pub enum ConstraintKind {
    Primary(Vec<String>),
    Unique(Vec<String>),
    /// SQL text of the condition.
    Check(String),
    /// Without parent columns, the parent's primary key is meant.
    Foreign { cols: Vec<String>, parent: String, parent_cols: Vec<String>, on_delete: RefAction, on_update: RefAction },
}
#[derive(Clone, Debug)]
pub struct ConstraintSpec {
    pub name: Option<String>,
    /// The column it was written next to, for making up a name.
    pub col: Option<String>,
    pub kind: ConstraintKind,
}

#[derive(Clone, Debug)]
pub enum AlterAction {
    AddColumn(ColumnSpec),
    AddConstraint(ConstraintSpec),
    DropColumn { name: String, if_exists: bool },
    DropConstraint { name: String, if_exists: bool },
    RenameColumn(String, String),
    RenameTable(String),
    SetType { col: String, ty: DataType, not_null: Option<bool> },
    SetNotNull(String, bool),
    SetDefault(String, Option<String>),
}

/// What CREATE VIEW does if the name is taken, or must be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViewMode {
    New,
    IfNotExists,
    OrReplace,
    /// ALTER VIEW
    Replace,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Query(Query),
    Insert { table: String, cols: Vec<String>, source: Option<Query> },
    Update { table: String, alias: Option<String>, sets: Vec<(String, Expr)>, from: Option<TableRef>, filter: Option<Expr> },
    Delete { table: String, alias: Option<String>, filter: Option<Expr> },
    CreateTable { name: String, if_not_exists: bool, cols: Vec<ColumnSpec>, constraints: Vec<ConstraintSpec> },
    AlterTable { table: String, actions: Vec<AlterAction> },
    /// `text` is the source of the query.
    CreateView { name: String, cols: Vec<String>, text: String, mode: ViewMode },
    DropView { names: Vec<String>, if_exists: bool },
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
