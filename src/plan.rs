//! Physical plans and the optimizer that builds them from bound query blocks.
//!
//! Inner joins are ordered by dynamic programming over left-deep trees. Access paths and
//! join methods are chosen by estimated cost, in rough microseconds of work.

use crate::db::Table;
use crate::exec::expr::*;
use crate::sql::ast::{BinOp, Frame, JoinKind, SetOp};
use crate::stats::Stats;
use crate::storage::heap::RawPred;
use crate::types::*;
use crate::util::*;
use std::sync::Arc;

#[derive(Clone)]
pub struct Plan {
    pub node: Node,
    pub types: Vec<DataType>,
    pub rows: f64,
    pub cost: f64,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum AggFn {
    CountStar,
    Count,
    Sum,
    Avg,
    Min,
    Max,
}
#[derive(Clone)]
pub struct AggCall {
    pub f: AggFn,
    pub arg: Option<Ex>,
    pub distinct: bool,
    pub ty: DataType,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum WinFn {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
    Lag,
    Lead,
    First,
    Last,
    Nth,
    Agg(AggFn),
}
#[derive(Clone)]
pub struct WinCall {
    pub f: WinFn,
    pub args: Vec<Ex>,
    pub frame: Frame,
    pub ty: DataType,
}
/// A window function in a query block. Its result is column `id`.
#[derive(Clone)]
pub struct Window {
    pub partition: Vec<Ex>,
    pub order: Vec<(Ex, bool)>,
    pub call: WinCall,
    pub id: ColId,
}
pub fn same_order(a: &[(Ex, bool)], b: &[(Ex, bool)]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.1 == b.1 && a.0.same(&b.0))
}

/// Which part of an index to read: equality on a prefix, then a range on the next column.
#[derive(Clone, Default)]
pub struct Bounds {
    pub eq: Vec<Ex>,
    /// Several values for the first column, instead of `eq`.
    pub points: Option<Arc<ConstSet>>,
    pub lo: Option<(Ex, bool)>,
    pub hi: Option<(Ex, bool)>,
}

/// Rows are read as `cols`; the column after the last is the row's TID.
#[derive(Clone)]
pub struct Access {
    pub table: Arc<Table>,
    pub cols: Vec<usize>,
    pub preds: Vec<RawPred>,
    pub filter: Vec<Ex>,
}

/// `out` picks from the left columns followed by the right columns.
#[derive(Clone)]
pub struct JoinSpec {
    pub kind: JoinKind,
    pub residual: Vec<Ex>,
    pub out: Vec<usize>,
}

#[derive(Clone)]
pub enum Node {
    Scan(Access),
    Index { a: Access, index: usize, bounds: Bounds, ordered: bool, desc: bool },
    Values(Vec<Vec<Ex>>),
    Series(Vec<Ex>),
    /// COUNT(*) of a whole table.
    Count(Arc<Table>),
    Filter(Box<Plan>, Vec<Ex>),
    Project(Box<Plan>, Vec<Ex>),
    /// Builds a hash table on the right input and probes it with the left.
    HashJoin { l: Box<Plan>, r: Box<Plan>, lk: Vec<Ex>, rk: Vec<Ex>, j: JoinSpec },
    LoopJoin { l: Box<Plan>, r: Box<Plan>, j: JoinSpec },
    /// Looks each left row up in an index of the right table.
    IndexJoin { l: Box<Plan>, a: Access, index: usize, keys: Vec<Ex>, j: JoinSpec },
    Agg { input: Box<Plan>, keys: Vec<Ex>, aggs: Vec<AggCall> },
    /// Adds one column per call to the input columns.
    Window { input: Box<Plan>, partition: Vec<Ex>, order: Vec<(Ex, bool)>, calls: Vec<WinCall> },
    Sort { input: Box<Plan>, keys: Vec<(Ex, bool)>, limit: Option<Ex>, offset: Option<Ex> },
    Limit { input: Box<Plan>, limit: Option<Ex>, offset: Option<Ex> },
    Union(Vec<Plan>),
    SetOp { op: SetOp, all: bool, l: Box<Plan>, r: Box<Plan> },
}

impl std::fmt::Debug for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Plan")
    }
}

// ---------------------------------------------------------------- query blocks

#[derive(Clone)]
pub enum Src {
    Table(Arc<Table>),
    /// A query that is planned together with the one around it.
    Block(Box<Block>),
    Plan(Plan),
}
#[derive(Clone)]
pub struct Rel {
    pub alias: String,
    pub names: Vec<String>,
    pub types: Vec<DataType>,
    /// Id of the first column; the rest follow. Tables have one more for the TID.
    pub base: ColId,
    pub src: Src,
}
#[derive(Clone)]
pub enum Tree {
    /// SELECT without FROM: one row, no columns.
    Unit,
    Rel(usize),
    Join { kind: JoinKind, l: Box<Tree>, r: Box<Tree>, on: Vec<Ex> },
}

/// One SELECT, bound but not yet planned.
#[derive(Clone)]
pub struct Block {
    pub rels: Vec<Rel>,
    pub tree: Tree,
    pub filter: Vec<Ex>,
    pub grouped: bool,
    pub group: Vec<(Ex, ColId)>,
    pub aggs: Vec<(AggCall, ColId)>,
    pub having: Vec<Ex>,
    pub windows: Vec<Window>,
    pub select: Vec<Ex>,
    pub distinct: bool,
    pub order: Vec<(Ex, bool)>,
    pub limit: Option<Ex>,
    pub offset: Option<Ex>,
}

type RelSet = u128;

struct Planner<'a> {
    rels: &'a [Rel],
}

/// A partial plan and the column each output position holds.
#[derive(Clone)]
struct Part {
    plan: Plan,
    cols: Vec<ColId>,
}

fn add_cols(e: &[Ex], out: &mut Vec<ColId>) {
    e.iter().for_each(|e| e.cols(out));
}
fn remap(e: &Ex, cols: &[ColId]) -> Ex {
    e.clone().map(&mut |mut e| {
        if let Kind::Col(c) = e.k {
            e.k = Kind::Col(cols.iter().position(|x| *x == c).expect("column is missing from the plan") as u32);
        }
        e
    })
}
fn remap_all(e: &[Ex], cols: &[ColId]) -> Vec<Ex> {
    e.iter().map(|e| remap(e, cols)).collect()
}

/// Flattens nested ANDs.
pub fn conjuncts(e: Ex, out: &mut Vec<Ex>) {
    match e.k {
        Kind::And(v) => v.into_iter().for_each(|e| conjuncts(e, out)),
        Kind::Const(Value::Bool(true)) => {}
        _ => out.push(e),
    }
}

fn never(e: &Ex) -> bool {
    matches!(e.as_const(), Some(Value::Null | Value::Bool(false)))
}

/// Whether a condition can never be true when all of the given columns are NULL.
fn rejects_null(e: &Ex, is_null: &dyn Fn(ColId) -> bool) -> bool {
    fn strict(e: &Ex, n: &dyn Fn(ColId) -> bool) -> bool {
        match &e.k {
            Kind::Col(c) => n(*c),
            Kind::Neg(e) | Kind::Cast(e) => strict(e, n),
            Kind::Arith(_, a, b) => strict(a, n) || strict(b, n),
            _ => false,
        }
    }
    match &e.k {
        Kind::Cmp(_, a, b) => strict(a, is_null) || strict(b, is_null),
        Kind::Like { e, .. } | Kind::InSet(e, _) => strict(e, is_null),
        Kind::IsNull(e, true) => strict(e, is_null),
        Kind::Col(c) => is_null(*c),
        _ => false,
    }
}

fn par() -> f64 {
    crate::par::threads() as f64 * 0.7
}

pub fn one_row() -> Plan {
    Plan { node: Node::Values(vec![vec![]]), types: vec![], rows: 1.0, cost: 0.0 }
}

pub fn plan_block(b: Block) -> Result<Plan> {
    let p = Planner { rels: &b.rels };
    let mut need: Vec<ColId> = Vec::new();
    if !b.grouped {
        add_cols(&b.select, &mut need);
        b.order.iter().for_each(|o| o.0.cols(&mut need));
    }
    b.group.iter().for_each(|g| g.0.cols(&mut need));
    b.aggs.iter().filter_map(|a| a.0.arg.as_ref()).for_each(|a| a.cols(&mut need));
    if !b.grouped {
        for w in &b.windows {
            add_cols(&w.partition, &mut need);
            add_cols(&w.call.args, &mut need);
            w.order.iter().for_each(|o| o.0.cols(&mut need));
        }
        need.retain(|c| !b.windows.iter().any(|w| w.id == *c));
    }

    let limit_rows = b.limit.as_ref().map(|l| {
        let n = |e: &Option<Ex>, d| e.as_ref().map_or(0.0, |e| if let Some(Value::Int(i)) = e.as_const() { *i as f64 } else { d });
        n(&Some(l.clone()), 100.0) + n(&b.offset, 0.0)
    });

    // An index can deliver the requested order, or the row holding a MIN or MAX.
    let mut want: Option<(Vec<(ColId, bool)>, Option<f64>)> = None;
    let mut filter = b.filter.clone();
    let base_table = matches!(b.tree, Tree::Rel(r) if matches!(b.rels[r].src, Src::Table(_)));
    if base_table {
        if !b.grouped && !b.distinct && b.windows.is_empty() && !b.order.is_empty() {
            let k: Option<Vec<_>> = b.order.iter().map(|(e, d)| if let Kind::Col(c) = e.k { Some((c, *d)) } else { None }).collect();
            want = k.map(|k| (k, limit_rows));
        }
        if b.grouped && b.group.is_empty() && b.aggs.len() == 1 && b.having.is_empty() {
            if let AggCall { f: f @ (AggFn::Min | AggFn::Max), arg: Some(Ex { k: Kind::Col(c), ty }), .. } = &b.aggs[0].0 {
                want = Some((vec![(*c, *f == AggFn::Max)], Some(1.0)));
                filter.push(Ex::new(Kind::IsNull(Box::new(Ex::new(Kind::Col(*c), *ty)), true), DataType::Bool));
            }
        }
    }

    let count_only = b.grouped
        && b.group.is_empty()
        && b.filter.is_empty()
        && !b.aggs.is_empty()
        && b.aggs.iter().all(|a| a.0.f == AggFn::CountStar);
    let mut part = match (&b.tree, count_only) {
        (Tree::Rel(r), true) if matches!(p.rels[*r].src, Src::Table(_)) => {
            let Src::Table(t) = &p.rels[*r].src else { unreachable!() };
            let pages = t.heap.rel.npages() as f64;
            Part {
                plan: Plan { node: Node::Count(t.clone()), types: vec![DataType::BigInt], rows: 1.0, cost: 1.0 + pages * 0.1 },
                cols: vec![b.aggs[0].1],
            }
        }
        _ => p.tree(&b.tree, filter, &need, want.as_ref())?,
    };
    // A subquery may be sorted too, but not in the order asked for here.
    let sorted = base_table && matches!(&part.plan.node, Node::Index { ordered: true, .. });

    if b.grouped {
        if !matches!(part.plan.node, Node::Count(_)) {
            if b.group.is_empty() && sorted {
                part.plan = limit_plan(part.plan, Some(Ex::int(1)), None);
            }
            part = p.aggregate(part, &b.group, &b.aggs);
        } else {
            // The same count serves every COUNT(*).
            let e = Ex::new(Kind::Col(0), DataType::BigInt);
            part.plan = project(part.plan, vec![e; b.aggs.len()]);
            part.cols = b.aggs.iter().map(|a| a.1).collect();
        }
        if !b.having.is_empty() {
            part.plan = filter_plan(part.plan, remap_all(&b.having, &part.cols), 0.3);
        }
    }
    // Functions that share a window are computed together.
    let mut left: Vec<&Window> = b.windows.iter().collect();
    while !left.is_empty() {
        let first = left[0];
        let shares = |w: &&Window| {
            w.partition.len() == first.partition.len()
                && w.partition.iter().zip(&first.partition).all(|(a, b)| a.same(b))
                && same_order(&w.order, &first.order)
        };
        let now: Vec<&Window> = left.iter().copied().enumerate().filter(|(i, w)| *i == 0 || shares(w)).map(|x| x.1).collect();
        left.retain(|w| !now.iter().any(|n| n.id == w.id));
        let calls: Vec<WinCall> = now.iter().map(|w| WinCall { args: remap_all(&w.call.args, &part.cols), ..w.call.clone() }).collect();
        let mut types = part.plan.types.clone();
        types.extend(calls.iter().map(|c| c.ty));
        let cost = part.plan.cost + part.plan.rows * (0.15 + 0.03 * calls.len() as f64);
        part.plan = Plan {
            rows: part.plan.rows,
            cost,
            types,
            node: Node::Window {
                partition: remap_all(&first.partition, &part.cols),
                order: first.order.iter().map(|(e, d)| (remap(e, &part.cols), *d)).collect(),
                calls,
                input: Box::new(part.plan),
            },
        };
        part.cols.extend(now.iter().map(|w| w.id));
    }
    let select = remap_all(&b.select, &part.cols);
    if b.distinct {
        let types = select.iter().map(|e| e.ty).collect::<Vec<_>>();
        let mut plan = distinct(project(part.plan, select.clone()));
        let keys: Vec<(Ex, bool)> = b
            .order
            .iter()
            .map(|(e, d)| {
                let e = remap(e, &part.cols);
                match select.iter().position(|s| s.same(&e)) {
                    Some(i) => Ok((Ex::new(Kind::Col(i as u32), types[i]), *d)),
                    None => err!(Bind, "ORDER BY expressions must appear in the select list when DISTINCT is used"),
                }
            })
            .collect::<Result<_>>()?;
        plan = if keys.is_empty() { plan } else { sort_plan(plan, keys, b.limit.clone(), b.offset.clone()) };
        return Ok(limit_plan(plan, b.limit, b.offset));
    }
    let mut plan = part.plan;
    if !b.order.is_empty() && !sorted {
        // Sorting volatile expressions requires evaluating them once, up front.
        if b.order.iter().any(|o| o.0.volatile()) {
            let mut all: Vec<Ex> = select.clone();
            all.extend(b.order.iter().map(|o| remap(&o.0, &part.cols)));
            let n = select.len();
            let keys = b.order.iter().enumerate().map(|(i, o)| (Ex::new(Kind::Col((n + i) as u32), o.0.ty), o.1)).collect();
            plan = sort_plan(project(plan, all), keys, b.limit.clone(), b.offset.clone());
            plan = limit_plan(plan, b.limit, b.offset);
            return Ok(project(plan, select.iter().enumerate().map(|(i, e)| Ex::new(Kind::Col(i as u32), e.ty)).collect()));
        }
        let keys = b.order.iter().map(|(e, d)| (remap(e, &part.cols), *d)).collect();
        plan = sort_plan(plan, keys, b.limit.clone(), b.offset.clone());
    }
    plan = limit_plan(plan, b.limit, b.offset);
    Ok(project(plan, select))
}

pub fn project(p: Plan, exprs: Vec<Ex>) -> Plan {
    let identity = exprs.len() == p.types.len() && exprs.iter().enumerate().all(|(i, e)| matches!(e.k, Kind::Col(c) if c as usize == i));
    let types: Vec<DataType> = exprs.iter().map(|e| e.ty).collect();
    if identity {
        return Plan { types, ..p };
    }
    Plan { rows: p.rows, cost: p.cost + p.rows * 0.005, types, node: Node::Project(Box::new(p), exprs) }
}
fn filter_plan(p: Plan, conds: Vec<Ex>, sel: f64) -> Plan {
    if conds.is_empty() {
        return p;
    }
    Plan { rows: p.rows * sel, cost: p.cost + p.rows * 0.01 * conds.len() as f64, types: p.types.clone(), node: Node::Filter(Box::new(p), conds) }
}
pub fn distinct(p: Plan) -> Plan {
    let keys = p.types.iter().enumerate().map(|(i, t)| Ex::new(Kind::Col(i as u32), *t)).collect();
    Plan { rows: p.rows * 0.5, cost: p.cost + p.rows * 0.05, types: p.types.clone(), node: Node::Agg { input: Box::new(p), keys, aggs: vec![] } }
}
pub fn sort_plan(p: Plan, keys: Vec<(Ex, bool)>, limit: Option<Ex>, offset: Option<Ex>) -> Plan {
    Plan {
        rows: p.rows,
        cost: p.cost + p.rows * 0.15,
        types: p.types.clone(),
        node: Node::Sort { input: Box::new(p), keys, limit, offset },
    }
}
pub fn limit_plan(p: Plan, limit: Option<Ex>, offset: Option<Ex>) -> Plan {
    if limit.is_none() && offset.is_none() {
        return p;
    }
    let rows = match limit.as_ref().and_then(|l| l.as_const()) {
        Some(Value::Int(n)) => p.rows.min(*n as f64),
        _ => p.rows,
    };
    Plan { rows, cost: p.cost, types: p.types.clone(), node: Node::Limit { input: Box::new(p), limit, offset } }
}

/// An equality usable for joining: one side per input.
fn split_eq<'e>(e: &'e Ex, l: RelSet, r: RelSet, set: &dyn Fn(&Ex) -> RelSet) -> Option<(&'e Ex, &'e Ex)> {
    let Kind::Cmp(BinOp::Eq, a, b) = &e.k else { return None };
    let (sa, sb) = (set(a), set(b));
    if sa == 0 || sb == 0 || e.volatile() || !a.ty.same_repr(b.ty) {
        None
    } else if sa & !l == 0 && sb & !r == 0 {
        Some((a, b))
    } else if sb & !l == 0 && sa & !r == 0 {
        Some((b, a))
    } else {
        None
    }
}

impl Planner<'_> {
    fn rel_of(&self, c: ColId) -> (usize, usize) {
        let r = self.rels.iter().rposition(|r| r.base <= c).unwrap();
        (r, (c - self.rels[r].base) as usize)
    }
    fn set(&self, e: &Ex) -> RelSet {
        let mut v = Vec::new();
        e.cols(&mut v);
        v.iter().fold(0, |s, c| s | 1 << self.rel_of(*c).0)
    }
    fn tree_set(&self, t: &Tree) -> RelSet {
        match t {
            Tree::Unit => 0,
            Tree::Rel(r) => 1 << r,
            Tree::Join { l, r, .. } => self.tree_set(l) | self.tree_set(r),
        }
    }
    fn table(&self, r: usize) -> Option<&Arc<Table>> {
        if let Src::Table(t) = &self.rels[r].src { Some(t) } else { None }
    }
    fn col_type(&self, c: ColId) -> DataType {
        let (r, i) = self.rel_of(c);
        self.rels[r].types.get(i).copied().unwrap_or(DataType::BigInt)
    }

    fn col_stats(&self, e: &Ex) -> Option<(Arc<Stats>, usize)> {
        let e = if let Kind::Cast(i) = &e.k { i } else { e };
        let Kind::Col(c) = e.k else { return None };
        let (r, i) = self.rel_of(c);
        if let Src::Block(b) = &self.rels[r].src {
            // The column may simply pass one of a table through.
            let mut x = b.select.get(i)?;
            if let (true, Kind::Col(id)) = (b.grouped, &x.k) {
                x = &b.group.iter().find(|g| g.1 == *id)?.0;
            }
            return Planner { rels: &b.rels }.col_stats(x);
        }
        let s = Stats::get(self.table(r)?).ok()?;
        if i < s.cols.len() { Some((s, i)) } else { None }
    }
    fn ndv(&self, e: &Ex, rows: f64) -> f64 {
        self.col_stats(e).map_or(rows.sqrt().max(1.0), |(s, i)| s.cols[i].ndv).min(rows.max(1.0)).max(1.0)
    }

    fn selectivity(&self, e: &Ex) -> f64 {
        match &e.k {
            Kind::Const(Value::Bool(true)) => 1.0,
            Kind::Const(_) => 0.0,
            Kind::And(v) => v.iter().map(|e| self.selectivity(e)).product(),
            Kind::Or(v) => 1.0 - v.iter().map(|e| 1.0 - self.selectivity(e)).product::<f64>(),
            Kind::Not(e) => 1.0 - self.selectivity(e),
            Kind::Cmp(op, a, b) => {
                let (c, v, op) = if self.col_stats(a).is_some() { (a, b, *op) } else { (b, a, op.flip()) };
                match (self.col_stats(c), v.as_const()) {
                    (Some((s, i)), Some(v)) => s.cols[i].selectivity(op, v),
                    (Some((s, i)), None) if op == BinOp::Eq => 1.0 / s.cols[i].ndv.max(1.0),
                    _ if op == BinOp::Eq => 0.05,
                    _ if op == BinOp::Ne => 0.95,
                    _ => 0.33,
                }
            }
            Kind::IsNull(e, neg) => {
                let f = self.col_stats(e).map_or(0.05, |(s, i)| s.cols[i].null_frac);
                if *neg { 1.0 - f } else { f }
            }
            Kind::InSet(e, set) => match self.col_stats(e) {
                Some((s, i)) => set.vals.iter().map(|v| s.cols[i].selectivity(BinOp::Eq, v)).sum::<f64>().min(1.0),
                None => 0.2,
            },
            Kind::Like { .. } => 0.1,
            _ => 0.4,
        }
    }

    // ------------------------------------------------------------ joins

    /// Plans a join tree with `conds` applied on top. The result has at least `need`.
    fn tree(&self, t: &Tree, conds: Vec<Ex>, need: &[ColId], want: Option<&(Vec<(ColId, bool)>, Option<f64>)>) -> Result<Part> {
        if conds.iter().any(never) {
            return Ok(self.nothing(need));
        }
        match t {
            Tree::Unit => Ok(Part { plan: filter_plan(one_row(), conds, 0.5), cols: vec![] }),
            Tree::Rel(r) => self.access(*r, conds, need, want),
            Tree::Join { kind: JoinKind::Inner, .. } => {
                let (mut items, mut all) = (Vec::new(), conds);
                self.flatten(t, &mut items, &mut all);
                if all.iter().any(never) {
                    return Ok(self.nothing(need));
                }
                self.inner(items, all, need)
            }
            Tree::Join { kind: JoinKind::Right, l, r, on } => {
                let t = Tree::Join { kind: JoinKind::Left, l: r.clone(), r: l.clone(), on: on.clone() };
                self.tree(&t, conds, need, None)
            }
            Tree::Join { kind, l, r, on } => {
                let (ls, rs) = (self.tree_set(l), self.tree_set(r));
                let nulls = |c: ColId| rs >> self.rel_of(c).0 & 1 != 0;
                if *kind == JoinKind::Left && conds.iter().any(|c| rejects_null(c, &nulls)) {
                    // Rows padded with NULLs would be filtered out anyway.
                    let t = Tree::Join { kind: JoinKind::Inner, l: l.clone(), r: r.clone(), on: on.clone() };
                    return self.tree(&t, conds, need, None);
                }
                if *kind == JoinKind::Full {
                    // Same reasoning for each side: drop the padding nobody will see.
                    let lnulls = |c: ColId| ls >> self.rel_of(c).0 & 1 != 0;
                    let less = if conds.iter().any(|c| rejects_null(c, &lnulls)) {
                        Some(JoinKind::Left)
                    } else if conds.iter().any(|c| rejects_null(c, &nulls)) {
                        Some(JoinKind::Right)
                    } else {
                        None
                    };
                    if let Some(kind) = less {
                        let t = Tree::Join { kind, l: l.clone(), r: r.clone(), on: on.clone() };
                        return self.tree(&t, conds, need, None);
                    }
                }
                let left = *kind == JoinKind::Left;
                let (mut lc, mut rc, mut above, mut join) = (vec![], vec![], vec![], vec![]);
                for c in conds {
                    let s = self.set(&c);
                    if left && s & !ls == 0 && !c.volatile() { lc.push(c) } else { above.push(c) }
                }
                for c in on.iter().cloned() {
                    let s = self.set(&c);
                    if left && s & !rs == 0 && s != 0 && !c.volatile() { rc.push(c) } else { join.push(c) }
                }
                let mut out: Vec<ColId> = need.to_vec();
                add_cols(&above, &mut out);
                let mut inner = out.clone();
                add_cols(&join, &mut inner);
                let lp = self.tree(l, lc, &self.only(&inner, ls), None)?;
                // The right side may be answered by an index of a base table.
                let mut p = None;
                if let (true, Tree::Rel(ri)) = (left, &**r) {
                    p = self.index_join(&lp, *ri, ls, &rc, &join, &out, JoinKind::Left);
                }
                let rp = self.tree(r, rc, &self.only(&inner, rs), None)?;
                let h = self.join(lp, rp, ls, rs, join, &out, *kind);
                let part = match p {
                    Some(p) if p.plan.cost < h.plan.cost => p,
                    _ => h,
                };
                let sel: f64 = above.iter().map(|c| self.selectivity(c)).product();
                let conds = remap_all(&above, &part.cols);
                Ok(Part { plan: filter_plan(part.plan, conds, sel), cols: part.cols })
            }
        }
    }

    /// A plan without rows, for conditions that cannot be met.
    fn nothing(&self, need: &[ColId]) -> Part {
        let types = need.iter().map(|&c| self.col_type(c)).collect();
        Part { plan: Plan { node: Node::Values(vec![]), types, rows: 0.0, cost: 0.0 }, cols: need.to_vec() }
    }

    fn only(&self, cols: &[ColId], s: RelSet) -> Vec<ColId> {
        cols.iter().copied().filter(|c| s >> self.rel_of(*c).0 & 1 != 0).collect()
    }

    fn flatten(&self, t: &Tree, items: &mut Vec<Tree>, conds: &mut Vec<Ex>) {
        match t {
            Tree::Join { kind: JoinKind::Inner, l, r, on } => {
                self.flatten(l, items, conds);
                self.flatten(r, items, conds);
                conds.extend(on.iter().cloned());
            }
            t => items.push(t.clone()),
        }
    }

    /// Orders and plans a set of inner-joined items.
    fn inner(&self, items: Vec<Tree>, conds: Vec<Ex>, need: &[ColId]) -> Result<Part> {
        let n = items.len();
        let sets: Vec<RelSet> = items.iter().map(|t| self.tree_set(t)).collect();
        let mut own: Vec<Vec<Ex>> = vec![vec![]; n];
        let (mut join, mut consts): (Vec<(Ex, RelSet)>, Vec<Ex>) = (vec![], vec![]);
        for c in conds {
            let s = self.set(&c);
            if s == 0 {
                consts.push(c);
            } else if let Some(i) = sets.iter().position(|x| s & !x == 0) {
                own[i].push(c);
            } else {
                join.push((c, s));
            }
        }
        let mut all: Vec<ColId> = need.to_vec();
        join.iter().for_each(|j| j.0.cols(&mut all));
        let parts: Vec<Part> =
            (0..n).map(|i| self.tree(&items[i], own[i].clone(), &self.only(&all, sets[i]), None)).collect::<Result<_>>()?;

        // Estimated result of adding item `i` to a set of joined items: rows, cost.
        let step = |have: RelSet, rows: f64, i: usize| -> (f64, f64) {
            let both = have | sets[i];
            let (mut sel, mut eq) = (1.0, false);
            for (c, s) in &join {
                if s & !both != 0 || s & !have == 0 {
                    continue;
                }
                match split_eq(c, have, sets[i], &|e| self.set(e)) {
                    Some((a, b)) => {
                        eq = true;
                        sel /= self.ndv(a, rows).max(self.ndv(b, parts[i].plan.rows));
                    }
                    None => sel *= self.selectivity(c),
                }
            }
            let r = &parts[i].plan;
            let out = (rows * r.rows * sel).max(1e-3);
            let mut cost = if eq {
                r.cost + (rows.min(r.rows) * 0.08 + rows.max(r.rows) * 0.04) + out * 0.02
            } else {
                r.cost + rows * r.rows * 0.01 + out * 0.02
            };
            if let Tree::Rel(ri) = &items[i] {
                if self.join_index(*ri, have, &join).is_some() {
                    cost = cost.min(rows * 1.5 + out * 0.5);
                }
            }
            (out, cost)
        };

        // Best order for every subset. Beyond a dozen items, extend greedily instead.
        let order: Vec<usize> = if n <= 12 {
            #[derive(Clone)]
            struct Best {
                cost: f64,
                rows: f64,
                order: Vec<usize>,
            }
            let mut best: Vec<Option<Best>> = vec![None; 1 << n];
            for i in 0..n {
                best[1 << i] = Some(Best { cost: parts[i].plan.cost, rows: parts[i].plan.rows, order: vec![i] });
            }
            for m in 1usize..1 << n {
                let Some(b) = best[m].clone() else { continue };
                let have = b.order.iter().fold(0, |s, &i| s | sets[i]);
                for i in (0..n).filter(|i| m >> i & 1 == 0) {
                    let (rows, c) = step(have, b.rows, i);
                    let cost = b.cost + c;
                    let to = m | 1 << i;
                    if best[to].as_ref().is_none_or(|x| cost < x.cost) {
                        let mut order = b.order.clone();
                        order.push(i);
                        best[to] = Some(Best { cost, rows, order });
                    }
                }
            }
            best[(1 << n) - 1].take().unwrap().order
        } else {
            let first = (0..n).min_by(|a, b| parts[*a].plan.rows.total_cmp(&parts[*b].plan.rows)).unwrap();
            let mut order = vec![first];
            let (mut have, mut rows) = (sets[first], parts[first].plan.rows);
            while order.len() < n {
                let left = (0..n).filter(|i| !order.contains(i));
                let (i, r) = left
                    .map(|i| (i, step(have, rows, i)))
                    .min_by(|a, b| (a.1 .1 + a.1 .0 * 0.05).total_cmp(&(b.1 .1 + b.1 .0 * 0.05)))
                    .unwrap();
                order.push(i);
                have |= sets[i];
                rows = r.0;
            }
            order
        };

        let mut parts: Vec<Option<Part>> = parts.into_iter().map(Some).collect();
        let mut acc = parts[order[0]].take().unwrap();
        let mut have = sets[order[0]];
        for &i in &order[1..] {
            let both = have | sets[i];
            let (now, later): (Vec<_>, Vec<_>) = join.into_iter().partition(|(_, s)| s & !both == 0);
            join = later;
            let now: Vec<Ex> = now.into_iter().map(|x| x.0).collect();
            let mut out: Vec<ColId> = need.to_vec();
            join.iter().for_each(|j| j.0.cols(&mut out));
            let out = self.only(&out, both);
            let right = parts[i].take().unwrap();
            let mut ij: Vec<Part> = Vec::new();
            if let Tree::Rel(ri) = &items[i] {
                ij.extend(self.index_join(&acc, *ri, have, &own[i], &now, &out, JoinKind::Inner));
            }
            if let (true, Tree::Rel(ri)) = (i == order[1], &items[order[0]]) {
                // The first pair works either way round.
                ij.extend(self.index_join(&right, *ri, sets[i], &own[order[0]], &now, &out, JoinKind::Inner));
            }
            // Build the hash table on the smaller side.
            let h = if acc.plan.rows < right.plan.rows {
                self.join(right, acc, sets[i], have, now, &out, JoinKind::Inner)
            } else {
                self.join(acc, right, have, sets[i], now, &out, JoinKind::Inner)
            };
            ij.push(h);
            acc = ij.into_iter().min_by(|a, b| a.plan.cost.total_cmp(&b.plan.cost)).unwrap();
            have = both;
        }
        if !consts.is_empty() {
            acc.plan = filter_plan(acc.plan, consts, 0.5);
        }
        Ok(acc)
    }

    fn join_rows(&self, l: f64, r: f64, eqs: &[(Ex, Ex)], rest: &[Ex], kind: JoinKind) -> f64 {
        let mut rows = l * r;
        for (a, b) in eqs {
            rows /= self.ndv(a, l).max(self.ndv(b, r));
        }
        rows *= rest.iter().map(|c| self.selectivity(c)).product::<f64>();
        match kind {
            JoinKind::Inner => rows,
            JoinKind::Full => rows.max(l + r),
            _ => rows.max(l),
        }
        .max(1e-3)
    }

    /// Joins two parts with a hash join, or a nested loop if there is no equality.
    fn join(&self, l: Part, r: Part, ls: RelSet, rs: RelSet, conds: Vec<Ex>, need: &[ColId], kind: JoinKind) -> Part {
        let (mut eqs, mut rest) = (vec![], vec![]);
        for c in conds {
            match split_eq(&c, ls, rs, &|e| self.set(e)) {
                Some((a, b)) => eqs.push((a.clone(), b.clone())),
                None => rest.push(c),
            }
        }
        let rows = self.join_rows(l.plan.rows, r.plan.rows, &eqs, &rest, kind);
        let mut both = l.cols.clone();
        both.extend(&r.cols);
        let (j, cols, types) = self.spec(kind, &both, &rest, need);
        let base = l.plan.cost + r.plan.cost + rows * 0.02;
        let (cost, node) = if eqs.is_empty() {
            let c = l.plan.rows * r.plan.rows * 0.01;
            (base + c, Node::LoopJoin { l: Box::new(l.plan), r: Box::new(r.plan), j })
        } else {
            let c = r.plan.rows * 0.08 + l.plan.rows * 0.04;
            let lk = eqs.iter().map(|e| remap(&e.0, &l.cols)).collect();
            let rk = eqs.iter().map(|e| remap(&e.1, &r.cols)).collect();
            (base + c, Node::HashJoin { l: Box::new(l.plan), r: Box::new(r.plan), lk, rk, j })
        };
        Part { plan: Plan { node, types, rows, cost }, cols }
    }

    fn spec(&self, kind: JoinKind, both: &[ColId], rest: &[Ex], need: &[ColId]) -> (JoinSpec, Vec<ColId>, Vec<DataType>) {
        let cols: Vec<ColId> = both.iter().copied().filter(|c| need.contains(c)).collect();
        let out = cols.iter().map(|c| both.iter().position(|b| b == c).unwrap()).collect();
        let types = cols.iter().map(|c| self.col_type(*c)).collect();
        (JoinSpec { kind, residual: remap_all(rest, both), out }, cols, types)
    }

    /// Finds an index of table `r` whose leading columns are all joined by equality.
    /// Returns its position and the matching conditions, in index column order.
    fn join_index(&self, r: usize, have: RelSet, conds: &[(Ex, RelSet)]) -> Option<(usize, Vec<usize>)> {
        let t = self.table(r)?;
        let base = self.rels[r].base;
        let mut best: Option<(usize, Vec<usize>)> = None;
        for (i, ix) in t.indexes.iter().enumerate() {
            let mut used = Vec::new();
            for &c in &ix.def.cols {
                let hit = conds.iter().position(|(e, s)| {
                    s & !(have | 1 << r) == 0
                        && split_eq(e, have, 1 << r, &|e| self.set(e)).is_some_and(|(_, b)| matches!(b.k, Kind::Col(x) if x == base + c as u32))
                });
                match hit {
                    Some(h) => used.push(h),
                    None => break,
                }
            }
            if !used.is_empty() && best.as_ref().is_none_or(|b| used.len() > b.1.len()) {
                best = Some((i, used));
            }
        }
        best
    }

    fn index_join(&self, l: &Part, r: usize, ls: RelSet, own: &[Ex], conds: &[Ex], need: &[ColId], kind: JoinKind) -> Option<Part> {
        let tagged: Vec<(Ex, RelSet)> = conds.iter().map(|c| (c.clone(), self.set(c))).collect();
        let (index, used) = self.join_index(r, ls, &tagged)?;
        let t = self.table(r)?;
        let stats = Stats::get(t).ok()?;
        let mut keys = Vec::new();
        let mut per_row = stats.rows;
        for &u in &used {
            let (a, b) = split_eq(&conds[u], ls, 1 << r, &|e| self.set(e))?;
            keys.push(remap(a, &l.cols));
            per_row /= self.ndv(b, stats.rows);
        }
        if t.indexes[index].def.unique && used.len() == t.indexes[index].def.cols.len() {
            per_row = per_row.min(1.0);
        }
        let rest: Vec<Ex> = conds.iter().enumerate().filter(|(i, _)| !used.contains(i)).map(|x| x.1.clone()).collect();
        let mut inner_need = self.only(need, 1 << r);
        add_cols(&rest, &mut inner_need);
        let inner_need = self.only(&inner_need, 1 << r);
        let (a, acols) = self.make_access(r, own, &inner_need);
        let own_sel: f64 = own.iter().map(|c| self.selectivity(c)).product();
        let rest_sel: f64 = rest.iter().map(|c| self.selectivity(c)).product();
        let fetched = l.plan.rows * per_row;
        let mut rows = (fetched * own_sel * rest_sel).max(1e-3);
        if kind == JoinKind::Left {
            rows = rows.max(l.plan.rows);
        }
        let mut both = l.cols.clone();
        both.extend(&acols);
        let (j, cols, types) = self.spec(kind, &both, &rest, need);
        let cost = l.plan.cost + (l.plan.rows * 1.5 + fetched * 0.5) / if l.plan.rows > 10_000.0 { par() } else { 1.0 };
        Some(Part {
            plan: Plan { node: Node::IndexJoin { l: Box::new(l.plan.clone()), a, index, keys, j }, types, rows, cost },
            cols,
        })
    }

    // ------------------------------------------------------------ base tables

    /// Splits conditions into raw tuple tests and a filter on the decoded columns.
    fn make_access(&self, r: usize, conds: &[Ex], need: &[ColId]) -> (Access, Vec<ColId>) {
        let t = self.table(r).unwrap();
        let base = self.rels[r].base;
        let mut preds: Vec<RawPred> = Vec::new();
        let mut rest = Vec::new();
        for c in conds {
            if !raw_pred(c, base, &mut preds) {
                rest.push(c.clone());
            }
        }
        let mut cols: Vec<ColId> = need.to_vec();
        add_cols(&rest, &mut cols);
        cols.sort_unstable();
        let a = Access { table: t.clone(), cols: cols.iter().map(|c| (c - base) as usize).collect(), preds, filter: remap_all(&rest, &cols) };
        (a, cols)
    }

    fn access(&self, r: usize, conds: Vec<Ex>, need: &[ColId], want: Option<&(Vec<(ColId, bool)>, Option<f64>)>) -> Result<Part> {
        let rel = &self.rels[r];
        let t = match &rel.src {
            Src::Plan(p) => {
                let sel: f64 = conds.iter().map(|c| self.selectivity(c)).product();
                let cols: Vec<ColId> = (0..rel.types.len() as u32).map(|i| rel.base + i).collect();
                let conds = remap_all(&conds, &cols);
                return Ok(Part { plan: filter_plan(p.clone(), conds, sel), cols });
            }
            Src::Block(b) => return self.block(rel, b, conds, need),
            Src::Table(t) => t,
        };
        let (total, pages) = (Stats::get(t).map_or(1000.0, |s| s.rows).max(1.0), t.heap.rel.npages() as f64);
        let sel: f64 = conds.iter().map(|c| self.selectivity(c)).product();
        let rows = (total * sel).max(1e-3);
        let (a, cols) = self.make_access(r, &conds, need);
        let types: Vec<DataType> = cols.iter().map(|c| self.col_type(*c)).collect();
        let speed = if pages > 128.0 { par() } else { 1.0 };
        let sort_cost = |rows: f64| if want.is_some() { rows * 0.15 } else { 0.0 };
        let mut best_cost = (pages * 0.3 + total * 0.01 + rows * 0.01 * cols.len() as f64) / speed + 1.0 + sort_cost(rows);
        let mut best = Node::Scan(a.clone());

        for (i, ix) in t.indexes.iter().enumerate() {
            let mut b = Bounds::default();
            let mut s = 1.0;
            let mut next = 0;
            for (k, &c) in ix.def.cols.iter().enumerate() {
                next = k;
                let id = rel.base + c as u32;
                // `column op value`, where the value does not depend on this query's rows.
                let mut found: Vec<(BinOp, &Ex, f64)> = Vec::new();
                for e in &conds {
                    if let Kind::Cmp(op, x, y) = &e.k {
                        let (x, y, op) = if matches!(x.k, Kind::Col(c) if c == id) { (x, y, *op) } else { (y, x, op.flip()) };
                        if matches!(x.k, Kind::Col(c) if c == id) && self.set(y) == 0 && !y.volatile() && x.ty.same_repr(y.ty) {
                            found.push((op, y, self.selectivity(e)));
                        }
                    }
                }
                if let Some((_, v, sl)) = found.iter().find(|f| f.0 == BinOp::Eq) {
                    b.eq.push((*v).clone());
                    s *= sl;
                    next = k + 1;
                    continue;
                }
                if k == 0 {
                    let set = conds.iter().find_map(|e| match &e.k {
                        Kind::InSet(x, set) if matches!(x.k, Kind::Col(c) if c == id) && set.vals.len() <= 1000 => Some((set, self.selectivity(e))),
                        _ => None,
                    });
                    if let Some((set, sl)) = set {
                        b.points = Some(set.clone());
                        s *= sl;
                        break;
                    }
                }
                for (op, v, sl) in found {
                    match op {
                        BinOp::Gt | BinOp::Ge if b.lo.is_none() => b.lo = Some((v.clone(), op == BinOp::Ge)),
                        BinOp::Lt | BinOp::Le if b.hi.is_none() => b.hi = Some((v.clone(), op == BinOp::Le)),
                        _ => continue,
                    }
                    // The bounds of a range overlap, so their selectivities add up to it.
                    s = if b.lo.is_some() && b.hi.is_some() { (s + sl - 1.0).max(1e-6) } else { s * sl };
                }
                break;
            }
            // Can this index deliver the order asked for? Columns fixed by equality are free.
            let mut order = None;
            if let (Some((keys, _)), None) = (want, &b.points) {
                let rest = &ix.def.cols[b.eq.len()..];
                let keys: Vec<_> =
                    keys.iter().filter(|(c, _)| !ix.def.cols[..b.eq.len()].iter().any(|x| rel.base + *x as u32 == *c)).collect();
                let fits = keys.len() <= rest.len()
                    && keys.iter().zip(rest).all(|(k, c)| k.0 == rel.base + *c as u32)
                    && keys.windows(2).all(|w| w[0].1 == w[1].1);
                if fits {
                    order = Some(keys.first().is_some_and(|k| k.1));
                }
            }
            let useful = !b.eq.is_empty() || b.points.is_some() || b.lo.is_some() || b.hi.is_some();
            if useful {
                let mut hits = total * s;
                if ix.def.unique && next == ix.def.cols.len() && b.eq.len() == next {
                    hits = hits.min(1.0);
                }
                let descents = b.points.as_ref().map_or(1.0, |p| p.vals.len() as f64);
                let cost = descents * 1.5 + hits * 0.5 + sort_cost(rows);
                if cost < best_cost {
                    best_cost = cost;
                    best = Node::Index { a: a.clone(), index: i, bounds: b.clone(), ordered: false, desc: false };
                }
            }
            if let Some(desc) = order {
                let hits = total * s;
                // With a limit, reading stops once enough rows have passed the filters.
                let read = match want.unwrap().1 {
                    Some(l) => (l * (hits / rows).max(1.0)).min(hits),
                    None => hits,
                };
                let cost = 2.0 + read * 0.7;
                if cost < best_cost {
                    best_cost = cost;
                    best = Node::Index { a: a.clone(), index: i, bounds: b, ordered: true, desc };
                }
            }
        }
        Ok(Part { plan: Plan { node: best, types, rows, cost: best_cost }, cols })
    }

    /// Plans a subquery with the conditions that apply to its rows, where they can be
    /// brought inside, and without the columns nobody asks for.
    fn block(&self, rel: &Rel, b: &Block, conds: Vec<Ex>, need: &[ColId]) -> Result<Part> {
        let mut b = b.clone();
        // A condition must not change which rows a limit or a window sees.
        let open = b.limit.is_none() && b.offset.is_none() && b.windows.is_empty();
        let mut above = Vec::new();
        for c in conds {
            let mut used = Vec::new();
            c.cols(&mut used);
            let movable = |e: &Ex| !e.any(&|e| matches!(e.k, Kind::Sub(_))) && !e.volatile();
            if !open || c.volatile() || !used.iter().all(|u| movable(&b.select[(u - rel.base) as usize])) {
                above.push(c);
                continue;
            }
            let inner = c.map(&mut |e| if let Kind::Col(i) = e.k { b.select[(i - rel.base) as usize].clone() } else { e });
            if !b.grouped {
                conjuncts(inner, &mut b.filter);
                continue;
            }
            let mut ids = Vec::new();
            inner.cols(&mut ids);
            if !ids.is_empty() && ids.iter().all(|i| b.group.iter().any(|g| g.1 == *i)) {
                // It concerns whole groups, so the others need not even be formed.
                let group = &b.group;
                let e = inner.map(&mut |e| if let Kind::Col(i) = e.k { group.iter().find(|g| g.1 == i).unwrap().0.clone() } else { e });
                conjuncts(e, &mut b.filter);
            } else {
                conjuncts(inner, &mut b.having);
            }
        }
        let mut wanted = need.to_vec();
        add_cols(&above, &mut wanted);
        let keep: Vec<usize> = (0..b.select.len()).filter(|i| b.distinct || wanted.contains(&(rel.base + *i as u32))).collect();
        b.select = keep.iter().map(|&i| b.select[i].clone()).collect();
        let cols: Vec<ColId> = keep.iter().map(|&i| rel.base + i as u32).collect();
        let sel: f64 = above.iter().map(|c| self.selectivity(c)).product();
        let plan = plan_block(b)?;
        Ok(Part { plan: filter_plan(plan, remap_all(&above, &cols), sel), cols })
    }

    fn aggregate(&self, p: Part, group: &[(Ex, ColId)], aggs: &[(AggCall, ColId)]) -> Part {
        let mut groups = 1.0;
        for g in group {
            groups *= self.ndv(&g.0, p.plan.rows);
        }
        let rows = groups.min(p.plan.rows.max(1.0));
        let keys = group.iter().map(|g| remap(&g.0, &p.cols)).collect();
        let calls: Vec<AggCall> =
            aggs.iter().map(|a| AggCall { arg: a.0.arg.as_ref().map(|e| remap(e, &p.cols)), ..a.0.clone() }).collect();
        let types = group.iter().map(|g| g.0.ty).chain(aggs.iter().map(|a| a.0.ty)).collect();
        let cols = group.iter().map(|g| g.1).chain(aggs.iter().map(|a| a.1)).collect();
        let cost = p.plan.cost + p.plan.rows * 0.03;
        Part { plan: Plan { node: Node::Agg { input: Box::new(p.plan), keys, aggs: calls }, types, rows, cost }, cols }
    }
}

/// Turns `column op constant` into a raw tuple test, merging integer ranges.
fn raw_pred(e: &Ex, base: ColId, preds: &mut Vec<RawPred>) -> bool {
    let col = |e: &Ex| if let Kind::Col(c) = e.k { Some((c - base) as usize) } else { None };
    match &e.k {
        Kind::IsNull(x, neg) => {
            if let Some(c) = col(x) {
                preds.push(RawPred::IsNull { col: c, want: !neg });
                return true;
            }
            false
        }
        Kind::Cmp(_, a, b) if !a.ty.same_repr(b.ty) && b.ty != DataType::Null && a.ty != DataType::Null => false,
        Kind::Cmp(op, a, b) => {
            let (c, v, op) = match (col(a), b.as_const(), col(b), a.as_const()) {
                (Some(c), Some(v), _, _) => (c, v, *op),
                (_, _, Some(c), Some(v)) => (c, v, op.flip()),
                _ => return false,
            };
            match v {
                Value::Null => preds.push(RawPred::Never),
                Value::Int(v) => {
                    let (lo, hi) = match op {
                        BinOp::Eq => (Some(*v), Some(*v)),
                        BinOp::Lt => (Some(i64::MIN), v.checked_sub(1)),
                        BinOp::Le => (Some(i64::MIN), Some(*v)),
                        BinOp::Gt => (v.checked_add(1), Some(i64::MAX)),
                        BinOp::Ge => (Some(*v), Some(i64::MAX)),
                        _ => return false,
                    };
                    let (Some(lo), Some(hi)) = (lo, hi) else {
                        preds.push(RawPred::Never);
                        return true;
                    };
                    for p in preds.iter_mut() {
                        if let RawPred::Int { col, lo: l, hi: h } = p {
                            if *col == c {
                                *l = lo.max(*l);
                                *h = hi.min(*h);
                                return true;
                            }
                        }
                    }
                    preds.push(RawPred::Int { col: c, lo, hi });
                }
                Value::Float(v) => {
                    let (lo, hi) = match op {
                        BinOp::Eq => (*v, *v),
                        BinOp::Lt => (f64::NEG_INFINITY, v.next_down()),
                        BinOp::Le => (f64::NEG_INFINITY, *v),
                        BinOp::Gt => (v.next_up(), f64::INFINITY),
                        BinOp::Ge => (*v, f64::INFINITY),
                        _ => return false,
                    };
                    preds.push(RawPred::Float { col: c, lo, hi });
                }
                Value::Str(s) if op == BinOp::Eq => preds.push(RawPred::StrEq { col: c, val: s.as_bytes().to_vec() }),
                _ => return false,
            }
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------- EXPLAIN

fn show(e: &Ex) -> String {
    let list = |v: &[Ex]| v.iter().map(show).collect::<Vec<_>>().join(", ");
    match &e.k {
        Kind::Const(Value::Str(s)) => format!("'{s}'"),
        Kind::Const(v) => v.display(e.ty),
        Kind::Col(c) => format!("#{c}"),
        Kind::Param(i) => format!("outer{i}"),
        Kind::Neg(e) => format!("-{}", show(e)),
        Kind::Not(e) => format!("NOT {}", show(e)),
        Kind::Arith(o, a, b) | Kind::Cmp(o, a, b) => format!("({} {} {})", show(a), o.text(), show(b)),
        Kind::And(v) => format!("({})", v.iter().map(show).collect::<Vec<_>>().join(" AND ")),
        Kind::Or(v) => format!("({})", v.iter().map(show).collect::<Vec<_>>().join(" OR ")),
        Kind::IsNull(e, n) => format!("{} IS {}NULL", show(e), if *n { "NOT " } else { "" }),
        Kind::Like { e, pat, .. } => format!("{} LIKE {}", show(e), show(pat)),
        Kind::InSet(e, s) => format!("{} IN ({} values)", show(e), s.vals.len()),
        Kind::Case(..) => "CASE".into(),
        Kind::Coalesce(v) => format!("COALESCE({})", list(v)),
        Kind::Cast(x) => format!("CAST({} AS {})", show(x), e.ty.name()),
        Kind::Func(f, v) => format!("{f:?}({})", list(v)).to_uppercase(),
        Kind::Sub(s) => format!("subquery {}", s.id),
    }
}

impl Plan {
    /// Describes the plan, one line per operator. `#n` is the n-th input column.
    pub fn explain(&self, depth: usize, out: &mut Vec<String>) {
        let list = |v: &[Ex]| v.iter().map(show).collect::<Vec<_>>().join(", ");
        let access = |a: &Access| {
            let name = |c: usize| a.table.def.cols[c].name.clone();
            let mut p: Vec<String> = a
                .preds
                .iter()
                .map(|p| match p {
                    RawPred::Int { col, lo, hi } if lo == hi => format!("{} = {}", name(*col), Value::Int(*lo).display(a.table.def.cols[*col].ty)),
                    RawPred::Int { col, lo, hi } => {
                        let d = |v: i64| Value::Int(v).display(a.table.def.cols[*col].ty);
                        let mut s = Vec::new();
                        if *lo > i64::MIN {
                            s.push(format!("{} >= {}", name(*col), d(*lo)));
                        }
                        if *hi < i64::MAX {
                            s.push(format!("{} <= {}", name(*col), d(*hi)));
                        }
                        s.join(" AND ")
                    }
                    RawPred::Float { col, lo, hi } => format!("{} in [{lo}, {hi}]", name(*col)),
                    RawPred::StrEq { col, val } => format!("{} = '{}'", name(*col), String::from_utf8_lossy(val)),
                    RawPred::IsNull { col, want } => format!("{} IS {}NULL", name(*col), if *want { "" } else { "NOT " }),
                    RawPred::Never => "never true".into(),
                })
                .collect();
            p.extend(a.filter.iter().map(show));
            if p.is_empty() { String::new() } else { format!("  filter: {}", p.join(" AND ")) }
        };
        let join = |j: &JoinSpec| {
            let k = format!("{:?}", j.kind);
            if j.residual.is_empty() { k } else { format!("{k}  on: {}", list(&j.residual)) }
        };
        let mut kids: Vec<&Plan> = Vec::new();
        let text = match &self.node {
            Node::Scan(a) => format!("Table scan {}{}", a.table.def.name, access(a)),
            Node::Index { a, index, bounds, ordered, desc } => {
                let ix = &a.table.indexes[*index].def;
                let mut b: Vec<String> = bounds.eq.iter().enumerate().map(|(i, e)| format!("{} = {}", a.table.def.cols[ix.cols[i]].name, show(e))).collect();
                let next = ix.cols.get(bounds.eq.len()).map_or(String::new(), |c| a.table.def.cols[*c].name.clone());
                if let Some(p) = &bounds.points {
                    b.push(format!("{next} in {} values", p.vals.len()));
                }
                if let Some((e, inc)) = &bounds.lo {
                    b.push(format!("{next} {} {}", if *inc { ">=" } else { ">" }, show(e)));
                }
                if let Some((e, inc)) = &bounds.hi {
                    b.push(format!("{next} {} {}", if *inc { "<=" } else { "<" }, show(e)));
                }
                let dir = if *ordered { if *desc { ", in descending order" } else { ", in order" } } else { "" };
                format!("Index scan {} on {}{dir}  range: {}{}", ix.name, a.table.def.name, if b.is_empty() { "all".into() } else { b.join(" AND ") }, access(a))
            }
            Node::Values(v) => format!("Values ({} rows)", v.len()),
            Node::Series(v) => format!("Series ({})", list(v)),
            Node::Count(t) => format!("Count rows of {}", t.def.name),
            Node::Filter(p, c) => {
                kids.push(p);
                format!("Filter {}", list(c))
            }
            Node::Project(p, e) => {
                kids.push(p);
                format!("Project {}", list(e))
            }
            Node::HashJoin { l, r, lk, rk, j } => {
                kids.extend([&**l, r]);
                format!("Hash join {}  keys: {} = {}", join(j), list(lk), list(rk))
            }
            Node::LoopJoin { l, r, j } => {
                kids.extend([&**l, r]);
                format!("Nested loop join {}", join(j))
            }
            Node::IndexJoin { l, a, index, keys, j } => {
                kids.push(l);
                format!("Index join {}  {} on {}  key: {}{}", join(j), a.table.indexes[*index].def.name, a.table.def.name, list(keys), access(a))
            }
            Node::Agg { input, keys, aggs } => {
                kids.push(input);
                let a: Vec<String> = aggs
                    .iter()
                    .map(|a| {
                        let d = if a.distinct { "DISTINCT " } else { "" };
                        match &a.arg {
                            Some(e) => format!("{}({d}{})", format!("{:?}", a.f).to_uppercase(), show(e)),
                            None => "COUNT(*)".into(),
                        }
                    })
                    .collect();
                match (keys.is_empty(), aggs.is_empty()) {
                    (_, true) => format!("Distinct {}", list(keys)),
                    (true, _) => format!("Aggregate {}", a.join(", ")),
                    _ => format!("Hash aggregate by {}: {}", list(keys), a.join(", ")),
                }
            }
            Node::Window { input, partition, order, calls } => {
                kids.push(input);
                let mut by = Vec::new();
                if !partition.is_empty() {
                    by.push(format!("partition by {}", list(partition)));
                }
                if !order.is_empty() {
                    let k: Vec<String> = order.iter().map(|(e, d)| format!("{}{}", show(e), if *d { " DESC" } else { "" })).collect();
                    by.push(format!("order by {}", k.join(", ")));
                }
                let f: Vec<String> = calls
                    .iter()
                    .map(|c| {
                        let name = if let WinFn::Agg(a) = c.f { format!("{a:?}") } else { format!("{:?}", c.f) };
                        format!("{}({})", name.to_uppercase(), list(&c.args))
                    })
                    .collect();
                format!("Window {}  over: {}", f.join(", "), if by.is_empty() { "all rows".into() } else { by.join(" ") })
            }
            Node::Sort { input, keys, limit, .. } => {
                kids.push(input);
                let k: Vec<String> = keys.iter().map(|(e, d)| format!("{}{}", show(e), if *d { " DESC" } else { "" })).collect();
                format!("{} by {}", if limit.is_some() { "Top-N sort" } else { "Sort" }, k.join(", "))
            }
            Node::Limit { input, limit, offset } => {
                kids.push(input);
                let l = limit.as_ref().map_or(String::new(), |l| format!(" {}", show(l)));
                format!("Limit{l}{}", offset.as_ref().map_or(String::new(), |o| format!(" offset {}", show(o))))
            }
            Node::Union(v) => {
                kids.extend(v);
                "Union all".into()
            }
            Node::SetOp { op, l, r, .. } => {
                kids.extend([&**l, r]);
                format!("{op:?}")
            }
        };
        out.push(format!("{}{text}  (rows ~{:.0}, cost {:.1})", "    ".repeat(depth), self.rows.max(0.0), self.cost));
        for s in self.subqueries() {
            let how = match (&s.kind, s.params.is_empty()) {
                (SubKind::ExistsKey | SubKind::ScalarKey(_), _) => "lookup table",
                (_, true) => "once",
                _ => "per distinct outer value",
            };
            out.push(format!("{}Subquery {} ({how})", "    ".repeat(depth + 1), s.id));
            s.plan.explain(depth + 2, out);
        }
        kids.iter().for_each(|k| k.explain(depth + 1, out));
    }

    /// Expressions evaluated by this operator itself.
    pub fn exprs(&self) -> Vec<&Ex> {
        let mut v: Vec<&Ex> = Vec::new();
        match &self.node {
            Node::Scan(a) => v.extend(&a.filter),
            Node::Index { a, bounds, .. } => {
                v.extend(&a.filter);
                v.extend(&bounds.eq);
                v.extend(bounds.lo.iter().chain(&bounds.hi).map(|b| &b.0));
            }
            Node::Values(r) => r.iter().for_each(|r| v.extend(r)),
            Node::Series(e) | Node::Filter(_, e) | Node::Project(_, e) => v.extend(e),
            Node::HashJoin { lk, rk, j, .. } => {
                v.extend(lk);
                v.extend(rk);
                v.extend(&j.residual);
            }
            Node::LoopJoin { j, .. } => v.extend(&j.residual),
            Node::IndexJoin { a, keys, j, .. } => {
                v.extend(&a.filter);
                v.extend(keys);
                v.extend(&j.residual);
            }
            Node::Agg { keys, aggs, .. } => {
                v.extend(keys);
                v.extend(aggs.iter().filter_map(|a| a.arg.as_ref()));
            }
            Node::Window { partition, order, calls, .. } => {
                v.extend(partition);
                v.extend(order.iter().map(|o| &o.0));
                calls.iter().for_each(|c| v.extend(&c.args));
            }
            Node::Sort { keys, limit, offset, .. } => {
                v.extend(keys.iter().map(|k| &k.0));
                v.extend(limit.iter().chain(offset));
            }
            Node::Limit { limit, offset, .. } => v.extend(limit.iter().chain(offset)),
            _ => {}
        }
        v
    }
    pub fn subqueries(&self) -> Vec<&Arc<SubQ>> {
        fn walk<'a>(e: &'a Ex, out: &mut Vec<&'a Arc<SubQ>>) {
            if let Kind::Sub(s) = &e.k {
                if !out.iter().any(|o| o.id == s.id) {
                    out.push(s);
                }
            }
            e.children(&mut |c| walk(c, out));
        }
        let mut out = Vec::new();
        self.exprs().into_iter().for_each(|e| walk(e, &mut out));
        out
    }
}
