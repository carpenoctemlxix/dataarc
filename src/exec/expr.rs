//! Bound expressions and their vectorized evaluation, one batch of rows at a time.

use super::Cx;
use crate::sql::ast::BinOp;
use crate::types::*;
use crate::util::*;
use std::sync::Arc;

/// Identifies a column within a query while planning. In a finished plan it is the
/// position in the input batch.
pub type ColId = u32;

#[derive(Clone, Debug)]
pub struct Ex {
    pub k: Kind,
    pub ty: DataType,
}

#[derive(Clone, Debug)]
pub enum Kind {
    Const(Value),
    Col(ColId),
    /// A value from the current row of an enclosing query.
    Param(usize),
    Neg(Box<Ex>),
    Not(Box<Ex>),
    /// Operands share one representation, except that decimals may differ in scale. The
    /// same goes for comparisons.
    Arith(BinOp, Box<Ex>, Box<Ex>),
    Cmp(BinOp, Box<Ex>, Box<Ex>),
    And(Vec<Ex>),
    Or(Vec<Ex>),
    IsNull(Box<Ex>, bool),
    Like { e: Box<Ex>, pat: Box<Ex>, esc: Option<char>, nocase: bool },
    InSet(Box<Ex>, Arc<ConstSet>),
    Case(Vec<(Ex, Ex)>, Option<Box<Ex>>),
    Coalesce(Vec<Ex>),
    Cast(Box<Ex>),
    Func(Func, Vec<Ex>),
    Sub(Arc<SubQ>),
}

#[derive(Debug)]
pub struct ConstSet {
    /// The distinct non-NULL members.
    pub vals: Vec<Value>,
    pub ints: FastSet<i64>,
    pub keys: FastSet<Vec<u8>>,
    pub has_null: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub enum SubKind {
    /// Value of a one-column, at-most-one-row query.
    Scalar,
    Exists,
    /// `keys[0] IN (query)`, with SQL's NULL rules.
    In,
    /// Correlated EXISTS turned into a lookup: is there a row matching `keys`?
    ExistsKey,
    /// Correlated aggregate turned into a lookup: rows are (keys..., value). Holds the
    /// result over no rows, for keys that are missing.
    ScalarKey(Value),
}

#[derive(Debug)]
pub struct SubQ {
    pub id: usize,
    pub kind: SubKind,
    pub plan: crate::plan::Plan,
    /// Outer expressions passed in as parameters. Empty means one evaluation is enough.
    pub params: Vec<Ex>,
    pub keys: Vec<Ex>,
    /// An equivalent lookup form. It pays off once enough outer rows have been seen.
    pub keyed: Option<Arc<SubQ>>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Func {
    Abs,
    Sign,
    Round,
    Ceil,
    Floor,
    Sqrt,
    Power,
    Exp,
    Ln,
    Log10,
    Random,
    Upper,
    Lower,
    Length,
    Substr,
    Trim,
    Ltrim,
    Rtrim,
    Replace,
    Left,
    Right,
    Reverse,
    Position,
    Repeat,
    Concat,
    NullIf,
    Greatest,
    Least,
    Now,
    Today,
    Year,
    Quarter,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    DayOfWeek,
    DayOfYear,
    DateAdd,
    DateDiff,
    DateTrunc,
}

pub enum Val {
    Vec(Arc<ColVec>),
    Const(Value),
}
impl Val {
    pub fn into_vec(self, p: Phys, n: usize) -> Arc<ColVec> {
        match self {
            Val::Vec(v) => v,
            Val::Const(c) => Arc::new(ColVec::constant(&c, p, n)),
        }
    }
    fn get(&self, i: usize) -> Value {
        match self {
            Val::Vec(v) => v.get(i),
            Val::Const(c) => c.clone(),
        }
    }
    fn is_null(&self, i: usize) -> bool {
        match self {
            Val::Vec(v) => v.is_null(i),
            Val::Const(c) => c.is_null(),
        }
    }
}

fn or_nulls(a: &[bool], b: &[bool]) -> Vec<bool> {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => vec![],
        (false, true) => a.to_vec(),
        (true, false) => b.to_vec(),
        _ => a.iter().zip(b).map(|(x, y)| x | y).collect(),
    }
}
fn col(data: Data, nulls: Vec<bool>) -> Val {
    Val::Vec(Arc::new(ColVec { data, nulls }))
}

impl Ex {
    pub fn new(k: Kind, ty: DataType) -> Ex {
        Ex { k, ty }
    }
    pub fn int(i: i64) -> Ex {
        Ex::new(Kind::Const(Value::Int(i)), DataType::BigInt)
    }
    pub fn bool(b: bool) -> Ex {
        Ex::new(Kind::Const(Value::Bool(b)), DataType::Bool)
    }
    pub fn as_const(&self) -> Option<&Value> {
        if let Kind::Const(v) = &self.k { Some(v) } else { None }
    }

    /// Calls `f` on this node's direct children. For a subquery those are the
    /// expressions evaluated in the outer query.
    pub fn children<'a>(&'a self, f: &mut dyn FnMut(&'a Ex)) {
        use Kind::*;
        match &self.k {
            Const(_) | Col(_) | Param(_) => {}
            Neg(e) | Not(e) | IsNull(e, _) | InSet(e, _) | Cast(e) => f(e),
            Arith(_, a, b) | Cmp(_, a, b) => {
                f(a);
                f(b)
            }
            Like { e, pat, .. } => {
                f(e);
                f(pat)
            }
            And(v) | Or(v) | Coalesce(v) | Func(_, v) => v.iter().for_each(f),
            Case(w, o) => {
                for (a, b) in w {
                    f(a);
                    f(b);
                }
                if let Some(o) = o {
                    f(o)
                }
            }
            Sub(s) => {
                s.params.iter().chain(&s.keys).for_each(&mut *f);
                if let Some(k) = &s.keyed {
                    k.keys.iter().for_each(f);
                }
            }
        }
    }
    /// Replaces every direct child `c` by `g(c)`.
    fn rebuild(self, g: &mut dyn FnMut(Ex) -> Ex) -> Ex {
        use Kind::*;
        let mut bx = |e: Box<Ex>| Box::new(g(*e));
        let k = match self.k {
            k @ (Const(_) | Col(_) | Param(_)) => k,
            Neg(e) => Neg(bx(e)),
            Not(e) => Not(bx(e)),
            IsNull(e, n) => IsNull(bx(e), n),
            InSet(e, s) => InSet(bx(e), s),
            Cast(e) => Cast(bx(e)),
            Arith(o, a, b) => Arith(o, bx(a), bx(b)),
            Cmp(o, a, b) => Cmp(o, bx(a), bx(b)),
            Like { e, pat, esc, nocase } => Like { e: bx(e), pat: bx(pat), esc, nocase },
            And(v) => And(v.into_iter().map(g).collect()),
            Or(v) => Or(v.into_iter().map(g).collect()),
            Coalesce(v) => Coalesce(v.into_iter().map(g).collect()),
            Func(n, v) => Func(n, v.into_iter().map(g).collect()),
            Case(w, o) => {
                let w = w.into_iter().map(|(a, b)| (g(a), g(b))).collect();
                Case(w, o.map(|o| Box::new(g(*o))))
            }
            Sub(s) => {
                let mut go = |s: &SubQ, keyed| SubQ {
                    id: s.id,
                    kind: s.kind.clone(),
                    plan: s.plan.clone(),
                    params: s.params.iter().cloned().map(&mut *g).collect(),
                    keys: s.keys.iter().cloned().map(&mut *g).collect(),
                    keyed,
                };
                let keyed = s.keyed.as_ref().map(|k| Arc::new(go(k, None)));
                Sub(Arc::new(go(&s, keyed)))
            }
        };
        Ex { k, ty: self.ty }
    }
    /// Rebuilds the tree bottom-up through `f`.
    pub fn map(self, f: &mut dyn FnMut(Ex) -> Ex) -> Ex {
        let e = self.rebuild(&mut |c| c.map(f));
        f(e)
    }
    /// Rebuilds the tree top-down. Where `f` returns a replacement, its children are skipped.
    pub fn rewrite(self, f: &mut dyn FnMut(&Ex) -> Option<Ex>) -> Ex {
        match f(&self) {
            Some(e) => e,
            None => self.rebuild(&mut |c| c.rewrite(f)),
        }
    }
    /// Structural equality.
    pub fn same(&self, o: &Ex) -> bool {
        use Kind::*;
        let head = match (&self.k, &o.k) {
            (Const(a), Const(b)) => a == b,
            (Col(a), Col(b)) => a == b,
            (Param(a), Param(b)) => a == b,
            (Arith(a, ..), Arith(b, ..)) | (Cmp(a, ..), Cmp(b, ..)) => a == b,
            (IsNull(_, a), IsNull(_, b)) => a == b,
            (Like { esc: a, nocase: c, .. }, Like { esc: b, nocase: d, .. }) => a == b && c == d,
            (InSet(_, a), InSet(_, b)) => Arc::ptr_eq(a, b) || a.vals == b.vals,
            (Func(a, _), Func(b, _)) => a == b,
            (Case(a, c), Case(b, d)) => a.len() == b.len() && c.is_some() == d.is_some(),
            (Sub(a), Sub(b)) => a.id == b.id,
            (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
        };
        if !head || self.ty != o.ty || self.volatile() {
            return false;
        }
        let (mut a, mut b) = (Vec::new(), Vec::new());
        self.children(&mut |c| a.push(c));
        o.children(&mut |c| b.push(c));
        a.len() == b.len() && a.iter().zip(&b).all(|(x, y)| x.same(y))
    }
    pub fn any(&self, f: &dyn Fn(&Ex) -> bool) -> bool {
        if f(self) {
            return true;
        }
        let mut hit = false;
        self.children(&mut |c| hit = hit || c.any(f));
        hit
    }
    pub fn cols(&self, out: &mut Vec<ColId>) {
        if let Kind::Col(c) = self.k {
            if !out.contains(&c) {
                out.push(c);
            }
        }
        self.children(&mut |c| c.cols(out));
    }
    /// Whether evaluation can raise an error or is costly, so rows that do not need it
    /// must be spared.
    fn risky(&self) -> bool {
        self.any(&|e| matches!(e.k, Kind::Arith(..) | Kind::Cast(_) | Kind::Func(..) | Kind::Sub(_) | Kind::Neg(_)))
    }
    pub fn volatile(&self) -> bool {
        self.any(&|e| matches!(e.k, Kind::Func(Func::Random, _)))
    }

    // ------------------------------------------------------------ evaluation

    pub fn eval_vec(&self, b: &Batch, cx: Option<&Cx>) -> Result<Arc<ColVec>> {
        Ok(self.eval(b, cx)?.into_vec(self.ty.phys(), b.len))
    }

    /// Evaluates an expression that uses no columns.
    pub fn eval_const(&self, cx: Option<&Cx>) -> Result<Value> {
        let b = Batch { cols: vec![], len: 1, ord: 0 };
        Ok(self.eval(&b, cx)?.get(0))
    }

    pub fn eval(&self, b: &Batch, cx: Option<&Cx>) -> Result<Val> {
        let n = b.len;
        match &self.k {
            Kind::Const(v) => Ok(Val::Const(v.clone())),
            Kind::Col(c) => Ok(Val::Vec(b.cols[*c as usize].clone())),
            Kind::Param(i) => Ok(Val::Const(cx.unwrap().params[*i].clone())),
            Kind::Neg(e) => {
                let v = e.eval_vec(b, cx)?;
                Ok(match &v.data {
                    Data::Int(x) => {
                        if x.iter().enumerate().any(|(i, x)| *x == i64::MIN && !v.is_null(i)) {
                            return err!(Data, "integer overflow");
                        }
                        col(Data::Int(x.iter().map(|x| x.wrapping_neg()).collect()), v.nulls.clone())
                    }
                    Data::Float(x) => col(Data::Float(x.iter().map(|x| -x).collect()), v.nulls.clone()),
                    _ => unreachable!(),
                })
            }
            Kind::Not(e) => {
                let v = e.eval_vec(b, cx)?;
                let Data::Bool(x) = &v.data else { unreachable!() };
                Ok(col(Data::Bool(x.iter().map(|x| !x).collect()), v.nulls.clone()))
            }
            Kind::Arith(op, l, r) => {
                let scales = (l.ty.scale(), r.ty.scale());
                let (l, r) = (l.eval(b, cx)?, r.eval(b, cx)?);
                match self.ty {
                    DataType::Float => arith_float(*op, l, r, n),
                    DataType::Decimal(_, s) => arith_decimal(*op, l, r, scales, s, n),
                    _ => arith_int(*op, l, r, n),
                }
            }
            Kind::Cmp(op, l, r) if l.ty.scale() != r.ty.scale() => {
                Ok(compare_scaled(*op, l.eval(b, cx)?, r.eval(b, cx)?, (l.ty.scale(), r.ty.scale()), n))
            }
            Kind::Cmp(op, l, r) => compare(*op, l.eval(b, cx)?, r.eval(b, cx)?, n),
            Kind::And(v) => logic(v, b, cx, false),
            Kind::Or(v) => logic(v, b, cx, true),
            Kind::IsNull(e, neg) => {
                let v = e.eval(b, cx)?;
                Ok(match v {
                    Val::Const(c) => Val::Const(Value::Bool(c.is_null() != *neg)),
                    Val::Vec(v) if v.nulls.is_empty() => Val::Const(Value::Bool(*neg)),
                    Val::Vec(v) => col(Data::Bool(v.nulls.iter().map(|x| x != neg).collect()), vec![]),
                })
            }
            Kind::Like { e, pat, esc, nocase } => {
                let v = e.eval_vec(b, cx)?;
                let p = pat.eval(b, cx)?;
                let Data::Str(s) = &v.data else { unreachable!() };
                let low = |s: &str| if *nocase { s.to_lowercase() } else { s.to_string() };
                match p {
                    Val::Const(Value::Str(p)) => {
                        let m = Pattern::new(&low(&p), *esc);
                        let r = (0..n).map(|i| if *nocase { m.matches(&low(s.str(i))) } else { m.matches(s.str(i)) }).collect();
                        Ok(col(Data::Bool(r), v.nulls.clone()))
                    }
                    Val::Const(_) => Ok(Val::Const(Value::Null)),
                    Val::Vec(p) => {
                        let Data::Str(ps) = &p.data else { unreachable!() };
                        let r = (0..n).map(|i| Pattern::new(&low(ps.str(i)), *esc).matches(&low(s.str(i)))).collect();
                        Ok(col(Data::Bool(r), or_nulls(&v.nulls, &p.nulls)))
                    }
                }
            }
            Kind::InSet(e, set) => {
                let v = e.eval_vec(b, cx)?;
                let hit: Vec<bool> = match &v.data {
                    Data::Int(x) => x.iter().map(|x| set.ints.contains(x)).collect(),
                    _ => {
                        let mut k = Vec::new();
                        (0..n)
                            .map(|i| {
                                k.clear();
                                encode_key(&mut k, &v, i);
                                set.keys.contains(&k)
                            })
                            .collect()
                    }
                };
                // Not found among values that include NULL: unknown.
                let mut nulls = v.nulls.clone();
                if set.has_null {
                    nulls = (0..n).map(|i| v.is_null(i) || !hit[i]).collect();
                }
                Ok(col(Data::Bool(hit), nulls))
            }
            Kind::Case(whens, other) => {
                let mut rows: Vec<u32> = (0..n as u32).collect();
                let mut pick = vec![(u32::MAX, 0u32); n];
                let mut parts: Vec<Arc<ColVec>> = Vec::new();
                let take = |rows: &[u32], e: &Ex, pick: &mut Vec<(u32, u32)>, parts: &mut Vec<Arc<ColVec>>| -> Result<()> {
                    if rows.is_empty() {
                        return Ok(());
                    }
                    let v = if rows.len() == n { e.eval_vec(b, cx)? } else { e.eval_vec(&e.narrow(b, rows), cx)? };
                    rows.iter().enumerate().for_each(|(i, &r)| pick[r as usize] = (parts.len() as u32, i as u32));
                    parts.push(v);
                    Ok(())
                };
                for (c, e) in whens {
                    if rows.is_empty() {
                        break;
                    }
                    let v = if rows.len() == n { c.eval_vec(b, cx)? } else { c.eval_vec(&c.narrow(b, &rows), cx)? };
                    let Data::Bool(t) = &v.data else { unreachable!() };
                    let (mut yes, mut no) = (Vec::new(), Vec::new());
                    for (i, &r) in rows.iter().enumerate() {
                        if t[i] && !v.is_null(i) { yes.push(r) } else { no.push(r) }
                    }
                    take(&yes, e, &mut pick, &mut parts)?;
                    rows = no;
                }
                if let Some(o) = other {
                    take(&rows, o, &mut pick, &mut parts)?;
                }
                let mut out = ColVec::new(self.ty.phys());
                for (p, i) in pick {
                    if p == u32::MAX { out.push_null() } else { out.push_from(&parts[p as usize], i as usize) }
                }
                Ok(Val::Vec(Arc::new(out)))
            }
            Kind::Coalesce(v) => {
                let mut acc = v[0].eval_vec(b, cx)?;
                for e in &v[1..] {
                    if acc.nulls.is_empty() {
                        break;
                    }
                    let rows: Vec<u32> = (0..n as u32).filter(|&i| acc.nulls[i as usize]).collect();
                    if rows.is_empty() {
                        break;
                    }
                    let x = e.eval_vec(&e.narrow(b, &rows), cx)?;
                    let mut out = ColVec::new(self.ty.phys());
                    let mut j = 0;
                    for i in 0..n {
                        if acc.nulls[i] {
                            out.push_from(&x, j);
                            j += 1;
                        } else {
                            out.push_from(&acc, i);
                        }
                    }
                    acc = Arc::new(out);
                }
                Ok(Val::Vec(acc))
            }
            Kind::Cast(e) => {
                let v = e.eval(b, cx)?;
                Ok(match v {
                    Val::Const(c) => Val::Const(cast(&Arc::new(ColVec::constant(&c, e.ty.phys(), 1)), e.ty, self.ty, false)?.get(0)),
                    Val::Vec(v) => Val::Vec(cast(&v, e.ty, self.ty, false)?),
                })
            }
            Kind::Func(f, args) => {
                let a: Vec<Val> = args.iter().map(|a| a.eval(b, cx)).collect::<Result<_>>()?;
                call(*f, a, args, self.ty, n, cx)
            }
            Kind::Sub(s) => super::subquery(s, b, cx.unwrap()),
        }
    }
}

/// Keeps the rows for which every condition is true. Conditions run in order, each on the
/// survivors of the ones before.
pub fn filter(conds: &[Ex], mut b: Batch, cx: &Cx) -> Result<Batch> {
    for c in conds {
        if b.len == 0 {
            break;
        }
        match c.eval(&b, Some(cx))? {
            Val::Const(Value::Bool(true)) => {}
            Val::Const(_) => return Ok(b.gather(&[])),
            Val::Vec(v) => {
                let idx = true_rows(&v);
                if idx.len() < b.len {
                    b = b.gather(&idx);
                }
            }
        }
    }
    Ok(b)
}
pub fn true_rows(v: &ColVec) -> Vec<u32> {
    let Data::Bool(t) = &v.data else { unreachable!() };
    let mut idx = vec![0u32; t.len()];
    let mut n = 0;
    for i in 0..t.len() {
        idx[n] = i as u32;
        n += (t[i] && !v.is_null(i)) as usize;
    }
    idx.truncate(n);
    idx
}

impl Ex {
    /// Some rows of a batch, with only the columns this expression reads filled in.
    fn narrow(&self, b: &Batch, rows: &[u32]) -> Batch {
        let mut need = Vec::new();
        self.cols(&mut need);
        let empty = Arc::new(ColVec::new(Phys::Int));
        let pick = |(c, v): (usize, &Arc<ColVec>)| if need.contains(&(c as u32)) { Arc::new(v.gather(rows)) } else { empty.clone() };
        Batch { cols: b.cols.iter().enumerate().map(pick).collect(), len: rows.len(), ord: b.ord }
    }
}

/// Three-valued AND / OR. `stop` is the value that settles the result: false for AND,
/// true for OR. Rows already settled are not evaluated further where that matters.
fn logic(v: &[Ex], b: &Batch, cx: Option<&Cx>, stop: bool) -> Result<Val> {
    let n = b.len;
    let mut settled = vec![false; n];
    let mut unknown = vec![false; n];
    let mut any_unknown = false;
    for e in v {
        let mut rows: Option<Vec<u32>> = None;
        if settled.iter().any(|s| *s) && e.risky() {
            let r: Vec<u32> = (0..n as u32).filter(|&i| !settled[i as usize]).collect();
            if r.is_empty() {
                break;
            }
            rows = Some(r);
        }
        let x = match &rows {
            Some(r) => e.eval_vec(&e.narrow(b, r), cx)?,
            None => e.eval_vec(b, cx)?,
        };
        let Data::Bool(t) = &x.data else { unreachable!() };
        for i in 0..t.len() {
            let r = rows.as_ref().map_or(i, |r| r[i] as usize);
            if x.is_null(i) {
                unknown[r] = true;
                any_unknown = true;
            } else {
                settled[r] |= t[i] == stop;
            }
        }
    }
    let nulls = if any_unknown { (0..n).map(|i| unknown[i] && !settled[i]).collect() } else { vec![] };
    Ok(col(Data::Bool(settled.iter().map(|s| *s == stop).collect()), nulls))
}

// ---------------------------------------------------------------- arithmetic

/// Applies `f` over vector/constant operand combinations.
macro_rules! zip_op {
    ($var:ident, $l:expr, $r:expr, $n:expr, $f:expr) => {{
        let f = $f;
        match (&$l, &$r) {
            (Val::Vec(a), Val::Vec(b)) => {
                let (Data::$var(x), Data::$var(y)) = (&a.data, &b.data) else { panic!("operand types differ") };
                (x.iter().zip(y).map(|(x, y)| f(*x, *y)).collect(), or_nulls(&a.nulls, &b.nulls))
            }
            (Val::Vec(a), Val::Const(Value::$var(y))) => {
                let Data::$var(x) = &a.data else { panic!("operand types differ") };
                (x.iter().map(|x| f(*x, *y)).collect(), a.nulls.clone())
            }
            (Val::Const(Value::$var(x)), Val::Vec(b)) => {
                let Data::$var(y) = &b.data else { panic!("operand types differ") };
                (y.iter().map(|y| f(*x, *y)).collect(), b.nulls.clone())
            }
            (Val::Const(Value::$var(x)), Val::Const(Value::$var(y))) => (vec![f(*x, *y); $n], vec![]),
            _ => return Ok(Val::Const(Value::Null)),
        }
    }};
}

fn arith_int(op: BinOp, l: Val, r: Val, n: usize) -> Result<Val> {
    let bad = std::cell::Cell::new(false);
    let ov = |(v, o): (i64, bool)| {
        if o {
            bad.set(true);
        }
        v
    };
    let (v, nulls): (Vec<i64>, Vec<bool>) = match op {
        BinOp::Add => zip_op!(Int, l, r, n, |x: i64, y: i64| ov(x.overflowing_add(y))),
        BinOp::Sub => zip_op!(Int, l, r, n, |x: i64, y: i64| ov(x.overflowing_sub(y))),
        BinOp::Mul => zip_op!(Int, l, r, n, |x: i64, y: i64| ov(x.overflowing_mul(y))),
        BinOp::Div => zip_op!(Int, l, r, n, |x: i64, y: i64| ov(x.checked_div(y).map_or((0, true), |v| (v, false)))),
        BinOp::Mod => zip_op!(Int, l, r, n, |x: i64, y: i64| ov(if y == 0 { (0, true) } else { (x.wrapping_rem(y), false) })),
        _ => unreachable!(),
    };
    if bad.get() {
        // Values underneath NULLs are arbitrary and must not raise errors.
        for i in 0..n {
            if let (Value::Int(x), Value::Int(y)) = (l.get(i), r.get(i)) {
                let ok = match op {
                    BinOp::Add => x.checked_add(y).is_some(),
                    BinOp::Sub => x.checked_sub(y).is_some(),
                    BinOp::Mul => x.checked_mul(y).is_some(),
                    BinOp::Div => y != 0 && x.checked_div(y).is_some(),
                    _ => y != 0,
                };
                if !ok {
                    let zero = matches!(op, BinOp::Div | BinOp::Mod) && y == 0;
                    return err!(Data, "{}", if zero { "division by zero" } else { "integer overflow" });
                }
            }
        }
    }
    Ok(col(Data::Int(v), nulls))
}

fn overflow<T>() -> Result<T> {
    err!(Data, "numeric overflow: the result has more than {MAX_DIGITS} digits")
}

/// Exact arithmetic. The operands have the given scales, the result has scale `s`.
fn arith_decimal(op: BinOp, l: Val, r: Val, (ls, rs): (u8, u8), s: u8, n: usize) -> Result<Val> {
    let limit = pow10(MAX_DIGITS);
    // A constant can move to the scale of the other side once, instead of in every row.
    let lift = |v: Val, from: u8| match v {
        Val::Const(Value::Int(x)) if from < s && matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mod) => match i64::try_from(rescale(x as i128, from, s)) {
            Ok(x) => (Val::Const(Value::Int(x)), s),
            Err(_) => (Val::Const(Value::Int(x)), from),
        },
        v => (v, from),
    };
    let ((l, ls), (r, rs)) = (lift(l, ls), lift(r, rs));
    let plain = match op {
        BinOp::Add | BinOp::Sub | BinOp::Mod => ls == s && rs == s,
        BinOp::Mul => ls + rs == s,
        _ => false,
    };
    if plain {
        let v = arith_int(op, l, r, n)?;
        if let Val::Vec(v) = &v {
            let limit = limit as i64;
            if v.ints().iter().enumerate().any(|(i, x)| (*x <= -limit || *x >= limit) && !v.is_null(i)) {
                return overflow();
            }
        }
        return Ok(v);
    }
    let mut out = Vec::with_capacity(n);
    let mut nulls = vec![];
    let up = ls.max(rs);
    for i in 0..n {
        let (Value::Int(x), Value::Int(y)) = (l.get(i), r.get(i)) else {
            nulls.resize(i, false);
            nulls.push(true);
            out.push(0);
            continue;
        };
        let (x, y) = (x as i128, y as i128);
        if y == 0 && matches!(op, BinOp::Div | BinOp::Mod) {
            return err!(Data, "division by zero");
        }
        let v = match op {
            BinOp::Add => rescale(rescale(x, ls, up) + rescale(y, rs, up), up, s),
            BinOp::Sub => rescale(rescale(x, ls, up) - rescale(y, rs, up), up, s),
            BinOp::Mod => rescale(rescale(x, ls, up) % rescale(y, rs, up), up, s),
            BinOp::Mul => rescale(x * y, ls + rs, s),
            _ => {
                let shift = s as i32 + rs as i32 - ls as i32;
                if shift < 0 {
                    div_round(x, y * pow10(-shift as u8))
                } else if let Some(x) = pow10(shift as u8).checked_mul(x) {
                    div_round(x, y)
                } else {
                    // Long division, one digit at a time.
                    let (mut q, mut rest) = ((x / y).abs(), (x % y).abs());
                    for _ in 0..shift {
                        rest *= 10;
                        q = q * 10 + rest / y.abs();
                        rest %= y.abs();
                        if q >= limit {
                            return overflow();
                        }
                    }
                    (q + (rest * 2 >= y.abs()) as i128) * if (x < 0) == (y < 0) { 1 } else { -1 }
                }
            }
        };
        if v.abs() >= limit {
            return overflow();
        }
        out.push(v as i64);
        if !nulls.is_empty() {
            nulls.push(false);
        }
    }
    Ok(col(Data::Int(out), nulls))
}

/// Compares exact numbers with different scales.
fn compare_scaled(op: BinOp, l: Val, r: Val, (ls, rs): (u8, u8), n: usize) -> Val {
    let up = ls.max(rs);
    let mut out = ColVec::new(Phys::Bool);
    for i in 0..n {
        out.push(&match (l.get(i), r.get(i)) {
            (Value::Int(x), Value::Int(y)) => {
                let o = rescale(x as i128, ls, up).cmp(&rescale(y as i128, rs, up));
                Value::Bool(match op {
                    BinOp::Eq => o.is_eq(),
                    BinOp::Ne => o.is_ne(),
                    BinOp::Lt => o.is_lt(),
                    BinOp::Le => o.is_le(),
                    BinOp::Gt => o.is_gt(),
                    _ => o.is_ge(),
                })
            }
            _ => Value::Null,
        });
    }
    Val::Vec(Arc::new(out))
}

fn arith_float(op: BinOp, l: Val, r: Val, n: usize) -> Result<Val> {
    let (v, nulls): (Vec<f64>, Vec<bool>) = match op {
        BinOp::Add => zip_op!(Float, l, r, n, |x: f64, y: f64| x + y),
        BinOp::Sub => zip_op!(Float, l, r, n, |x: f64, y: f64| x - y),
        BinOp::Mul => zip_op!(Float, l, r, n, |x: f64, y: f64| x * y),
        BinOp::Div => zip_op!(Float, l, r, n, |x: f64, y: f64| x / y),
        BinOp::Mod => zip_op!(Float, l, r, n, |x: f64, y: f64| x % y),
        _ => unreachable!(),
    };
    // Division by zero and overflow both leave a non-finite value.
    if v.iter().fold(0.0, |a, x| a + x * 0.0) != 0.0 {
        for (i, x) in v.iter().enumerate() {
            if !x.is_finite() && (nulls.is_empty() || !nulls[i]) {
                let zero = matches!(op, BinOp::Div | BinOp::Mod) && matches!(r.get(i), Value::Float(y) if y == 0.0);
                return err!(Data, "{}", if zero { "division by zero" } else { "numeric overflow" });
            }
        }
    }
    let mut v = v;
    if !nulls.is_empty() {
        v.iter_mut().zip(&nulls).filter(|x| *x.1).for_each(|x| *x.0 = 0.0);
    }
    Ok(col(Data::Float(v), nulls))
}

fn compare(op: BinOp, l: Val, r: Val, n: usize) -> Result<Val> {
    macro_rules! ops {
        ($var:ident, $t:ty) => {
            match op {
                BinOp::Eq => zip_op!($var, l, r, n, |x: $t, y: $t| x == y),
                BinOp::Ne => zip_op!($var, l, r, n, |x: $t, y: $t| x != y),
                BinOp::Lt => zip_op!($var, l, r, n, |x: $t, y: $t| x < y),
                BinOp::Le => zip_op!($var, l, r, n, |x: $t, y: $t| x <= y),
                BinOp::Gt => zip_op!($var, l, r, n, |x: $t, y: $t| x > y),
                BinOp::Ge => zip_op!($var, l, r, n, |x: $t, y: $t| x >= y),
                _ => unreachable!(),
            }
        };
    }
    let p = match (&l, &r) {
        (Val::Const(Value::Null), _) | (_, Val::Const(Value::Null)) => return Ok(Val::Const(Value::Null)),
        (Val::Vec(v), _) | (_, Val::Vec(v)) => v.phys(),
        (Val::Const(c), _) => match c {
            Value::Int(_) => Phys::Int,
            Value::Float(_) => Phys::Float,
            Value::Bool(_) => Phys::Bool,
            _ => Phys::Str,
        },
    };
    let (v, nulls): (Vec<bool>, Vec<bool>) = match p {
        Phys::Int => ops!(Int, i64),
        Phys::Float => ops!(Float, f64),
        Phys::Bool => ops!(Bool, bool),
        Phys::Str => {
            use std::cmp::Ordering::*;
            let t = |o: std::cmp::Ordering| match op {
                BinOp::Eq => o == Equal,
                BinOp::Ne => o != Equal,
                BinOp::Lt => o == Less,
                BinOp::Le => o != Greater,
                BinOp::Gt => o == Greater,
                _ => o != Less,
            };
            fn sv(v: &ColVec) -> &StrVec {
                if let Data::Str(s) = &v.data { s } else { panic!("operand types differ") }
            }
            match (&l, &r) {
                (Val::Vec(a), Val::Vec(b)) => {
                    let (x, y) = (sv(a), sv(b));
                    ((0..n).map(|i| t(x.get(i).cmp(y.get(i)))).collect(), or_nulls(&a.nulls, &b.nulls))
                }
                (Val::Vec(a), Val::Const(Value::Str(c))) => {
                    let (x, c) = (sv(a), c.as_bytes());
                    let v = match op {
                        BinOp::Eq => (0..n).map(|i| x.get(i) == c).collect(),
                        BinOp::Ne => (0..n).map(|i| x.get(i) != c).collect(),
                        _ => (0..n).map(|i| t(x.get(i).cmp(c))).collect(),
                    };
                    (v, a.nulls.clone())
                }
                (Val::Const(Value::Str(c)), Val::Vec(b)) => {
                    let y = sv(b);
                    ((0..n).map(|i| t(c.as_bytes().cmp(y.get(i)))).collect(), b.nulls.clone())
                }
                (Val::Const(Value::Str(a)), Val::Const(Value::Str(b))) => (vec![t(a.cmp(b)); n], vec![]),
                _ => panic!("operand types differ"),
            }
        }
    };
    Ok(col(Data::Bool(v), nulls))
}

// ---------------------------------------------------------------- LIKE

enum Pattern {
    Exact(String),
    Prefix(String),
    Suffix(String),
    Contains(String),
    General(Vec<Pat>),
}
#[derive(PartialEq)]
enum Pat {
    Char(char),
    One,
    Any,
}
impl Pattern {
    fn new(p: &str, esc: Option<char>) -> Pattern {
        let mut v = Vec::new();
        let mut it = p.chars();
        while let Some(c) = it.next() {
            v.push(match c {
                c if Some(c) == esc => Pat::Char(it.next().unwrap_or(c)),
                '%' => Pat::Any,
                '_' => Pat::One,
                c => Pat::Char(c),
            });
        }
        v.dedup_by(|a, b| *a == Pat::Any && *b == Pat::Any);
        let text = |v: &[Pat]| -> Option<String> { v.iter().map(|p| if let Pat::Char(c) = p { Some(*c) } else { None }).collect() };
        let n = v.len();
        if let Some(s) = text(&v) {
            return Pattern::Exact(s);
        }
        if v[n - 1] == Pat::Any {
            if let Some(s) = text(&v[..n - 1]) {
                return Pattern::Prefix(s);
            }
            if v[0] == Pat::Any {
                if let Some(s) = text(&v[1..n - 1]) {
                    return Pattern::Contains(s);
                }
            }
        } else if v[0] == Pat::Any {
            if let Some(s) = text(&v[1..]) {
                return Pattern::Suffix(s);
            }
        }
        Pattern::General(v)
    }
    fn matches(&self, s: &str) -> bool {
        match self {
            Pattern::Exact(p) => s == p,
            Pattern::Prefix(p) => s.as_bytes().starts_with(p.as_bytes()),
            Pattern::Suffix(p) => s.as_bytes().ends_with(p.as_bytes()),
            Pattern::Contains(p) => s.contains(&p[..]),
            Pattern::General(p) => {
                // On a mismatch, fall back to the last % and let it swallow one more.
                let mut si = s.chars();
                let mut pi = 0;
                let mut back: Option<(usize, std::str::Chars)> = None;
                loop {
                    if pi < p.len() && p[pi] == Pat::Any {
                        pi += 1;
                        back = Some((pi, si.clone()));
                        continue;
                    }
                    let mut next = si.clone();
                    match (next.next(), p.get(pi)) {
                        (None, None) => return true,
                        (Some(c), Some(q)) if *q == Pat::One || *q == Pat::Char(c) => {
                            si = next;
                            pi += 1;
                        }
                        _ => match &mut back {
                            Some((bp, bs)) => {
                                if bs.next().is_none() {
                                    return false;
                                }
                                pi = *bp;
                                si = bs.clone();
                            }
                            None => return false,
                        },
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- casts

/// Converts an exact number to another numeric type. None if it does not fit.
pub fn cast_exact(v: i64, from: DataType, to: DataType) -> Option<Value> {
    use DataType::*;
    Some(match to {
        Float => Value::Float(decimal_to_f64(v, from.scale())),
        Decimal(p, s) => {
            let x = rescale(v as i128, from.scale(), s);
            Value::Int(if x.abs() < pow10(p) { x as i64 } else { return None })
        }
        _ => {
            let x = rescale(v as i128, from.scale(), 0) as i64;
            let (lo, hi) = to.int_range();
            Value::Int(if (lo..=hi).contains(&x) { x } else { return None })
        }
    })
}

/// Converts a column. `assign` applies the stricter rules for storing into a table: text
/// that is too long is an error instead of being cut.
pub fn cast(v: &Arc<ColVec>, from: DataType, to: DataType, assign: bool) -> Result<Arc<ColVec>> {
    use DataType::*;
    let n = v.len();
    if from == Null {
        let mut o = ColVec::new(to.phys());
        (0..n).for_each(|_| o.push_null());
        return Ok(Arc::new(o));
    }
    let done = |d: Data| Ok(Arc::new(ColVec { data: d, nulls: v.nulls.clone() }));
    if let (Decimal(p, _), Decimal(q, _)) = (from, to) {
        if from.scale() == to.scale() && p <= q {
            return Ok(v.clone());
        }
    }
    if from.is_exact() && to.is_num() && (from.scale() > 0 || matches!((from, to), (Decimal(..), _) | (_, Decimal(..)))) {
        let mut o = ColVec::new(to.phys());
        for (i, &x) in v.ints().iter().enumerate() {
            if v.is_null(i) {
                o.push_null();
                continue;
            }
            match cast_exact(x, from, to) {
                Some(x) => o.push(&x),
                None => return err!(Data, "value {} is out of range for {}", Value::Int(x).display(from), to.name()),
            }
        }
        return Ok(Arc::new(o));
    }
    match (&v.data, to) {
        (Data::Float(_) | Data::Bool(_), Decimal(p, s)) => {
            let mut o = ColVec::new(Phys::Int);
            for i in 0..n {
                let x = match v.get(i) {
                    Value::Null => {
                        o.push_null();
                        continue;
                    }
                    Value::Bool(b) => b as i128 * pow10(s),
                    // The shortest text that means this number is what a person would round.
                    x => parse_scaled(&format!("{}", if let Value::Float(f) = x { f } else { 0.0 }), s).unwrap_or(pow10(38)),
                };
                if x.abs() >= pow10(p) {
                    return err!(Data, "value {} is out of range for {}", v.get(i).display(from), to.name());
                }
                o.push(&Value::Int(x as i64));
            }
            Ok(Arc::new(o))
        }
        (Data::Int(x), Timestamp) if from == Date => done(Data::Int(x.iter().map(|d| d * DAY_US).collect())),
        (Data::Int(x), Date) if from == Timestamp => done(Data::Int(x.iter().map(|d| d.div_euclid(DAY_US)).collect())),
        (Data::Int(x), _) if to.phys() == Phys::Int => {
            let (lo, hi) = to.int_range();
            if from != to && (lo, hi) != (i64::MIN, i64::MAX) {
                if let Some(i) = (0..n).find(|&i| !v.is_null(i) && (x[i] < lo || x[i] > hi)) {
                    return err!(Data, "value {} is out of range for {}", x[i], to.name());
                }
            }
            Ok(v.clone())
        }
        (Data::Int(x), Float) => done(Data::Float(x.iter().map(|i| *i as f64).collect())),
        (Data::Int(x), Bool) => done(Data::Bool(x.iter().map(|i| *i != 0).collect())),
        (Data::Float(_), Float) | (Data::Bool(_), Bool) => Ok(v.clone()),
        (Data::Float(x), SmallInt | Int | BigInt) => {
            let (lo, hi) = to.int_range();
            // Halves round away from zero.
            let r: Vec<f64> = x.iter().map(|f| f.round()).collect();
            if let Some(i) = (0..n).find(|&i| !v.is_null(i) && !(r[i] >= lo as f64 && r[i] <= hi as f64 && r[i] < 9_223_372_036_854_775_808.0)) {
                return err!(Data, "value {} is out of range for {}", fmt_float(x[i]), to.name());
            }
            done(Data::Int(r.iter().map(|f| *f as i64).collect()))
        }
        (Data::Bool(x), SmallInt | Int | BigInt) => done(Data::Int(x.iter().map(|b| *b as i64).collect())),
        (Data::Bool(x), Float) => done(Data::Float(x.iter().map(|b| *b as u8 as f64).collect())),
        (Data::Str(s), Text(max)) => {
            let Some(max) = max.map(|m| m as usize) else { return Ok(v.clone()) };
            // Byte length bounds the character count, which settles most rows cheaply.
            if (0..n).all(|i| s.get(i).len() <= max || s.str(i).chars().count() <= max) {
                return Ok(v.clone());
            }
            if assign {
                let i = (0..n).find(|&i| s.str(i).chars().count() > max).unwrap();
                let head: String = s.str(i).chars().take(30).collect();
                return err!(Data, "value '{head}...' is too long for {}", to.name());
            }
            let mut o = StrVec::default();
            for i in 0..n {
                let t = s.str(i);
                let e = t.char_indices().nth(max).map_or(t.len(), |x| x.0);
                o.push(&t.as_bytes()[..e]);
            }
            done(Data::Str(o))
        }
        (Data::Str(s), _) => {
            let mut o = ColVec::new(to.phys());
            for i in 0..n {
                if v.is_null(i) {
                    o.push_null();
                    continue;
                }
                let t = s.str(i).trim();
                let r = match to {
                    SmallInt | Int | BigInt => {
                        let (lo, hi) = to.int_range();
                        t.parse::<i64>().ok().filter(|x| (lo..=hi).contains(x)).map(Value::Int)
                    }
                    Float => t.parse::<f64>().ok().filter(|f| f.is_finite()).map(Value::Float),
                    Bool => match &t.to_ascii_lowercase()[..] {
                        "true" | "t" | "yes" | "1" | "on" => Some(Value::Bool(true)),
                        "false" | "f" | "no" | "0" | "off" => Some(Value::Bool(false)),
                        _ => None,
                    },
                    Decimal(p, s) => match parse_scaled(t, s) {
                        Some(x) if x.abs() >= pow10(p) => return err!(Data, "value {t} is out of range for {}", to.name()),
                        x => x.map(|x| Value::Int(x as i64)),
                    },
                    Date => parse_date(t).or_else(|| parse_timestamp(t).map(|t| t.div_euclid(DAY_US))).map(Value::Int),
                    Timestamp => parse_timestamp(t).map(Value::Int),
                    _ => None,
                };
                match r {
                    Some(r) => o.push(&r),
                    None => return err!(Data, "cannot convert '{}' to {}", s.str(i), to.name()),
                }
            }
            Ok(Arc::new(o))
        }
        (_, Text(_)) => {
            let mut o = StrVec::default();
            for i in 0..n {
                o.push(if v.is_null(i) { String::new() } else { v.get(i).display(from) }.as_bytes());
            }
            let t = Arc::new(ColVec { data: Data::Str(o), nulls: v.nulls.clone() });
            cast(&t, Text(None), to, assign)
        }
        _ => err!(Data, "cannot convert {} to {}", from.name(), to.name()),
    }
}

// ---------------------------------------------------------------- functions

fn random() -> f64 {
    use std::cell::Cell;
    use std::hash::{BuildHasher, Hasher};
    thread_local!(static S: Cell<u64> = Cell::new(std::hash::RandomState::new().build_hasher().finish() | 1));
    S.with(|s| {
        s.set(s.get().wrapping_add(0x9E37_79B9_7F4A_7C15));
        (hash_u64(s.get()) >> 11) as f64 / (1u64 << 53) as f64
    })
}

/// Adds months, keeping the day within the target month.
fn add_months(days: i64, k: i64) -> Option<i64> {
    let (y, m, d) = civil_from_days(days);
    let t = y.checked_mul(12)?.checked_add(m - 1)?.checked_add(k)?;
    let (y, m) = (t.div_euclid(12), t.rem_euclid(12) + 1);
    if !(1..=9999).contains(&y) {
        return None;
    }
    Some(days_from_civil(y, m, d.min(days_in_month(y, m))))
}

fn unit_us(u: &str) -> Option<i64> {
    Some(match u {
        "WEEK" | "WEEKS" | "WK" | "WW" => 7 * DAY_US,
        "DAY" | "DAYS" | "DD" | "D" => DAY_US,
        "HOUR" | "HOURS" | "HH" => 3_600_000_000,
        "MINUTE" | "MINUTES" | "MI" | "N" => 60_000_000,
        "SECOND" | "SECONDS" | "SS" | "S" => 1_000_000,
        "MILLISECOND" | "MILLISECONDS" | "MS" => 1000,
        _ => return None,
    })
}
fn unit_months(u: &str) -> Option<i64> {
    Some(match u {
        "YEAR" | "YEARS" | "YY" | "YYYY" => 12,
        "QUARTER" | "QUARTERS" | "QQ" | "Q" => 3,
        "MONTH" | "MONTHS" | "MM" | "M" => 1,
        _ => return None,
    })
}

fn substr(s: &str, start: i64, len: Option<i64>) -> &str {
    // Positions count from 1 and may start before the string, as in the SQL standard.
    let end = len.map_or(i64::MAX, |l| start.saturating_add(l));
    let start = start.max(1);
    if end <= start {
        return "";
    }
    if s.is_ascii() {
        let n = s.len() as i64;
        let (a, b) = ((start - 1).min(n), (end - 1).min(n));
        return &s[a as usize..b as usize];
    }
    let at = |k: i64| s.char_indices().nth(k as usize).map_or(s.len(), |x| x.0);
    &s[at(start - 1)..at(end - 1)]
}

fn call(f: Func, a: Vec<Val>, args: &[Ex], ty: DataType, n: usize, cx: Option<&Cx>) -> Result<Val> {
    use Func::*;
    use Value as V;
    match f {
        Random => return Ok(col(Data::Float((0..n).map(|_| random()).collect()), vec![])),
        Now => return Ok(Val::Const(V::Int(cx.unwrap().now))),
        Today => return Ok(Val::Const(V::Int(cx.unwrap().now.div_euclid(DAY_US)))),
        _ => {}
    }
    if let DataType::Decimal(_, s) = args[0].ty {
        if matches!(f, Abs | Sign | Floor | Ceil | Round) {
            return round_decimal(f, &a, s, ty.scale(), n);
        }
    }
    // Fast paths over whole columns.
    if let (Val::Vec(v), 1) = (&a[0], a.len()) {
        let ints = |g: &dyn Fn(i64) -> i64| {
            let Data::Int(x) = &v.data else { unreachable!() };
            Ok(col(Data::Int(x.iter().map(|x| g(*x)).collect()), v.nulls.clone()))
        };
        let ts = args[0].ty == DataType::Timestamp;
        let day = move |t: i64| if ts { t.div_euclid(DAY_US) } else { t };
        let us = move |t: i64| if ts { t.rem_euclid(DAY_US) } else { 0 };
        match (f, &v.data) {
            (Year, _) => return ints(&|t| civil_from_days(day(t)).0),
            (Quarter, _) => return ints(&|t| (civil_from_days(day(t)).1 + 2) / 3),
            (Month, _) => return ints(&|t| civil_from_days(day(t)).1),
            (Day, _) => return ints(&|t| civil_from_days(day(t)).2),
            (Hour, _) => return ints(&|t| us(t) / 3_600_000_000),
            (Minute, _) => return ints(&|t| us(t) / 60_000_000 % 60),
            (Second, _) => return ints(&|t| us(t) / 1_000_000 % 60),
            // Sunday is 0.
            (DayOfWeek, _) => return ints(&|t| (day(t) + 4).rem_euclid(7)),
            (DayOfYear, _) => return ints(&|t| day(t) - days_from_civil(civil_from_days(day(t)).0, 1, 1) + 1),
            (Abs | Floor | Ceil | Round, Data::Float(x)) => {
                let g: fn(f64) -> f64 = match f {
                    Abs => f64::abs,
                    Floor => f64::floor,
                    Ceil => f64::ceil,
                    _ => f64::round,
                };
                return Ok(col(Data::Float(x.iter().map(|x| g(*x)).collect()), v.nulls.clone()));
            }
            (Floor | Ceil | Round, Data::Int(_)) => return Ok(Val::Vec(v.clone())),
            (Length, Data::Str(s)) => {
                let r = (0..n).map(|i| if s.get(i).is_ascii() { s.get(i).len() } else { s.str(i).chars().count() } as i64);
                return Ok(col(Data::Int(r.collect()), v.nulls.clone()));
            }
            (Upper | Lower | Trim | Ltrim | Rtrim, Data::Str(s)) => {
                let mut o = StrVec::default();
                for i in 0..n {
                    let t = s.str(i);
                    match f {
                        Trim => o.push(t.trim().as_bytes()),
                        Ltrim => o.push(t.trim_start().as_bytes()),
                        Rtrim => o.push(t.trim_end().as_bytes()),
                        _ if t.is_ascii() => {
                            let at = o.buf.len();
                            o.push(t.as_bytes());
                            if f == Upper { o.buf[at..].make_ascii_uppercase() } else { o.buf[at..].make_ascii_lowercase() }
                        }
                        Upper => o.push(t.to_uppercase().as_bytes()),
                        _ => o.push(t.to_lowercase().as_bytes()),
                    }
                }
                return Ok(col(Data::Str(o), v.nulls.clone()));
            }
            _ => {}
        }
    }

    let mut out = ColVec::new(ty.phys());
    let constant = a.iter().all(|v| matches!(v, Val::Const(_)));
    for i in 0..if constant { 1 } else { n } {
        match f {
            Concat => {
                let s: String = a.iter().zip(args).filter(|(v, _)| !v.is_null(i)).map(|(v, e)| v.get(i).display(e.ty)).collect();
                out.push(&V::Str(s.into()));
                continue;
            }
            NullIf => {
                let (x, y) = (a[0].get(i), a[1].get(i));
                out.push(if x == y { &V::Null } else { &x });
                continue;
            }
            Greatest | Least => {
                let mut best = V::Null;
                for v in a.iter().map(|v| v.get(i)).filter(|v| !v.is_null()) {
                    let o = cmp_values(&v, &best);
                    if best.is_null() || o == if f == Greatest { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Less } {
                        best = v;
                    }
                }
                out.push(&best);
                continue;
            }
            _ => {}
        }
        if a.iter().any(|v| v.is_null(i)) {
            out.push_null();
            continue;
        }
        let v: Vec<V> = a.iter().map(|v| v.get(i)).collect();
        let s = |k: usize| if let V::Str(s) = &v[k] { s.clone() } else { unreachable!() };
        let int = |k: usize| if let V::Int(i) = v[k] { i } else { unreachable!() };
        let fl = |k: usize| match v[k] {
            V::Float(f) => f,
            V::Int(i) => i as f64,
            _ => unreachable!(),
        };
        let real = |x: f64, what: &str| if x.is_finite() { Ok(V::Float(x)) } else { err!(Data, "{what} is undefined for this argument") };
        let is_int = matches!(v[0], V::Int(_));
        let r = match f {
            Abs if is_int => match int(0).checked_abs() {
                Some(x) => V::Int(x),
                None => return err!(Data, "integer overflow"),
            },
            Abs => V::Float(fl(0).abs()),
            Sign if is_int => V::Int(int(0).signum()),
            Sign => V::Int(if fl(0) == 0.0 { 0 } else { fl(0).signum() as i64 }),
            Round => {
                let d = if v.len() > 1 { int(1).clamp(-300, 300) as i32 } else { 0 };
                let x = fl(0);
                // Beyond a double's precision there is nothing left to round.
                if d > 15 || x == 0.0 {
                    V::Float(x)
                } else if d >= 0 {
                    let m = 10f64.powi(d);
                    // Round the shortest decimal form, so 1.005 gives 1.01.
                    let y = (x * m).round() / m;
                    let near = format!("{:.*}", d as usize, x + x.signum() * 1e-9 * 10f64.powi(-d)).parse().unwrap_or(y);
                    V::Float(if x.abs() < 1e15 { near } else { y })
                } else {
                    let m = 10f64.powi(-d);
                    let y = (x / m).round() * m;
                    if ty.is_int() { V::Int(y as i64) } else { V::Float(y) }
                }
            }
            Floor => V::Float(fl(0).floor()),
            Ceil => V::Float(fl(0).ceil()),
            Sqrt => real(fl(0).sqrt(), "SQRT")?,
            Power => real(fl(0).powf(fl(1)), "POWER")?,
            Exp => real(fl(0).exp(), "EXP")?,
            Ln => real(fl(0).ln(), "LN")?,
            Log10 => real(fl(0).log10(), "LOG10")?,
            Upper => V::Str(s(0).to_uppercase().into()),
            Lower => V::Str(s(0).to_lowercase().into()),
            Length => V::Int(s(0).chars().count() as i64),
            Trim => V::Str(s(0).trim().into()),
            Ltrim => V::Str(s(0).trim_start().into()),
            Rtrim => V::Str(s(0).trim_end().into()),
            Substr => V::Str(substr(&s(0), int(1), if v.len() > 2 { Some(int(2).max(0)) } else { None }).into()),
            Left => V::Str(substr(&s(0), 1, Some(int(1).max(0))).into()),
            Right => {
                let c = s(0).chars().count() as i64;
                V::Str(substr(&s(0), c - int(1).clamp(0, c) + 1, None).into())
            }
            Replace => V::Str(if s(1).is_empty() { s(0) } else { s(0).replace(&s(1)[..], &s(2)).into() }),
            Reverse => V::Str(s(0).chars().rev().collect::<String>().into()),
            Position => V::Int(s(1).find(&s(0)[..]).map_or(0, |b| s(1)[..b].chars().count() as i64 + 1)),
            Repeat => {
                let k = int(1).max(0) as usize;
                if k.saturating_mul(s(0).len()) > 256 << 20 {
                    return err!(Data, "REPEAT result is too large");
                }
                V::Str(s(0).repeat(k).into())
            }
            Year | Quarter | Month | Day | Hour | Minute | Second | DayOfWeek | DayOfYear => {
                let one = Arc::new(ColVec::constant(&v[0], Phys::Int, 1));
                call(f, vec![Val::Vec(one)], args, ty, 1, cx)?.get(0)
            }
            DateAdd => {
                let (u, k, t) = (s(0), int(1), int(2));
                let r = if let Some(m) = unit_months(&u) {
                    k.checked_mul(m).and_then(|m| {
                        if ty == DataType::Date {
                            add_months(t, m)
                        } else {
                            Some(add_months(t.div_euclid(DAY_US), m)? * DAY_US + t.rem_euclid(DAY_US))
                        }
                    })
                } else if let Some(us) = unit_us(&u) {
                    k.checked_mul(if ty == DataType::Date { us / DAY_US } else { us }).and_then(|d| t.checked_add(d))
                } else {
                    return err!(Data, "unknown date part '{u}'");
                };
                let max = days_from_civil(9999, 12, 31) * if ty == DataType::Date { 1 } else { DAY_US };
                match r.filter(|r| r.abs() <= max) {
                    Some(r) => V::Int(r),
                    None => return err!(Data, "date out of range"),
                }
            }
            DateDiff => {
                let (u, x, y) = (s(0), int(1), int(2));
                if let Some(m) = unit_months(&u) {
                    let k = |t: i64| {
                        let (y, mo, _) = civil_from_days(t.div_euclid(DAY_US));
                        (y * 12 + mo - 1).div_euclid(m)
                    };
                    V::Int(k(y) - k(x))
                } else if let Some(us) = unit_us(&u) {
                    V::Int(y.div_euclid(us) - x.div_euclid(us))
                } else {
                    return err!(Data, "unknown date part '{u}'");
                }
            }
            DateTrunc => {
                let u = s(0).to_uppercase();
                let t = int(1);
                let (y, m, _) = civil_from_days(t.div_euclid(DAY_US));
                match unit_months(&u) {
                    Some(k) => V::Int(days_from_civil(y, (m - 1) / k * k + 1, 1) * DAY_US),
                    // Weeks start on Monday.
                    None if u == "WEEK" => {
                        let d = t.div_euclid(DAY_US);
                        V::Int((d - (d + 3).rem_euclid(7)) * DAY_US)
                    }
                    None => match unit_us(&u) {
                        Some(us) => V::Int(t.div_euclid(us) * us),
                        None => return err!(Data, "unknown date part '{u}'"),
                    },
                }
            }
            Random | Now | Today | Concat | NullIf | Greatest | Least => unreachable!(),
        };
        out.push(&r);
    }
    Ok(if constant { Val::Const(out.get(0)) } else { Val::Vec(Arc::new(out)) })
}

/// ABS, SIGN, FLOOR, CEIL and ROUND of decimals. `s` is the scale going in, `to` the one
/// coming out.
fn round_decimal(f: Func, a: &[Val], s: u8, to: u8, n: usize) -> Result<Val> {
    let mut out = ColVec::new(Phys::Int);
    for i in 0..n {
        let Value::Int(x) = a[0].get(i) else {
            out.push_null();
            continue;
        };
        let x = x as i128;
        let v = match f {
            Func::Abs => x.abs(),
            Func::Sign => x.signum(),
            Func::Floor => x.div_euclid(pow10(s)),
            Func::Ceil => -(-x).div_euclid(pow10(s)),
            _ => match a.get(1).map_or(Value::Int(0), |d| d.get(i)) {
                Value::Int(d) if d >= s as i64 => rescale(x, s, to),
                Value::Int(d) if d >= 0 => rescale(rescale(x, s, d as u8), d as u8, to),
                // To tens, hundreds and so on.
                Value::Int(d) if d >= -(MAX_DIGITS as i64) => {
                    let k = pow10(-d as u8);
                    div_round(x, k * pow10(s)) * k * pow10(to)
                }
                Value::Int(_) => 0,
                _ => {
                    out.push_null();
                    continue;
                }
            },
        };
        if v.abs() >= pow10(MAX_DIGITS) {
            return overflow();
        }
        out.push(&Value::Int(v as i64));
    }
    Ok(Val::Vec(Arc::new(out)))
}

pub fn cmp_values(a: &Value, b: &Value) -> std::cmp::Ordering {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Float(x), Value::Float(y)) => x.total_cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
        (Value::Null, _) => std::cmp::Ordering::Less,
        _ => std::cmp::Ordering::Greater,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn like() {
        let m = |p: &str, s: &str| Pattern::new(p, Some('\\')).matches(s);
        assert!(m("a%", "abc") && m("%c", "abc") && m("%b%", "abc") && m("abc", "abc") && m("%", ""));
        assert!(m("a%b%c", "aXXbYYbc") && m("_b_", "abc") && m("%é_", "caféx") && m("100\\%", "100%"));
        assert!(!m("a%b", "abc") && !m("_", "") && !m("100\\%", "1000") && !m("a_c", "ac"));
    }
    #[test]
    fn substrings() {
        assert_eq!(substr("hello", 2, Some(3)), "ell");
        assert_eq!(substr("hello", 0, Some(3)), "he");
        assert_eq!(substr("héllo", 2, Some(1)), "é");
        assert_eq!(substr("hi", 5, None), "");
    }
}
