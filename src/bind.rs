//! Resolves names and types, turning syntax trees into query blocks and plans.

use crate::db::{Database, Table, Txn};
use crate::exec::expr::*;
use crate::plan::*;
use crate::sql::ast::{self, BinOp, Body, Expr, JoinKind, Query, Select, SelectItem, TableRef};
use crate::txn::LockMode;
use crate::types::*;
use crate::util::*;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// One level of name visibility. Inner scopes are searched first.
enum Scope {
    /// The tables of a FROM clause, each optionally with merged USING columns to hide.
    Rels { rels: Vec<Rel>, hidden: Vec<ColId> },
    /// Boundary of a subquery. Outer columns crossing it become parameters.
    Frame(Vec<Ex>),
    /// Nothing beyond is visible, as inside a derived table.
    Wall,
}

pub struct Binder<'a> {
    pub db: &'a Database,
    pub txn: &'a mut Txn,
    pub cancel: &'a AtomicBool,
    scopes: Vec<Scope>,
    ctes: Vec<(String, Vec<String>, Plan)>,
    next_col: ColId,
    next_sub: usize,
    /// Aggregates collected so far. None where they are not allowed.
    aggs: Option<Vec<(AggCall, ColId)>>,
}

/// A planned query with its column names.
pub struct Bound {
    pub plan: Plan,
    pub names: Vec<String>,
}

fn cast_to(e: Ex, ty: DataType) -> Ex {
    // Widening an integer or a text type changes nothing, and leaving the column bare
    // keeps indexes usable.
    let wider = e.ty.is_int() && ty.is_int() && ty.int_range().1 >= e.ty.int_range().1;
    if e.ty == ty || wider || (e.ty.is_text() && ty == DataType::Text(None)) {
        return e;
    }
    fold(Ex::new(Kind::Cast(Box::new(e)), ty))
}

/// Evaluates constant expressions ahead of time. One that fails stays as it is, so the
/// error appears only if a row really needs the value.
fn fold(e: Ex) -> Ex {
    match &e.k {
        Kind::Const(_) | Kind::Col(_) | Kind::Param(_) | Kind::Sub(_) => return e,
        Kind::Func(Func::Random | Func::Now | Func::Today, _) => return e,
        _ => {}
    }
    let mut constant = true;
    e.children(&mut |c| constant &= matches!(c.k, Kind::Const(_)));
    if !constant {
        return e;
    }
    match e.eval_const(None) {
        Ok(v) => Ex::new(Kind::Const(v), e.ty),
        Err(_) => e,
    }
}

fn and(v: Vec<Ex>) -> Ex {
    let mut out = Vec::new();
    v.into_iter().for_each(|e| conjuncts(e, &mut out));
    match out.len() {
        0 => Ex::bool(true),
        1 => out.pop().unwrap(),
        _ => Ex::new(Kind::And(out), DataType::Bool),
    }
}

/// The common type two expressions are brought to, if there is one.
fn unify(a: DataType, b: DataType) -> Option<DataType> {
    use DataType::*;
    Some(match (a, b) {
        (Null, t) | (t, Null) => t,
        (Text(x), Text(y)) => Text(if x == y { x } else { None }),
        _ if a == b => a,
        _ if a.is_int() && b.is_int() => match (a, b) {
            (BigInt, _) | (_, BigInt) => BigInt,
            _ => Int,
        },
        _ if a.is_num() && b.is_num() => Float,
        (Date, Timestamp) | (Timestamp, Date) => Timestamp,
        _ => return None,
    })
}

fn is_text_const(e: &Ex) -> bool {
    matches!(e.k, Kind::Const(Value::Str(_)))
}

/// Brings two operands to one type. Literals adapt to the other side.
fn coerce(a: Ex, b: Ex, what: &str) -> Result<(Ex, Ex)> {
    if let Some(t) = unify(a.ty, b.ty) {
        return Ok((cast_to(a, t), cast_to(b, t)));
    }
    let lit = |c: Ex, t: DataType| -> Result<Ex> {
        let e = cast_to(c, if t.is_int() { DataType::BigInt } else { t });
        // A literal that does not convert is a mistake in the query. Report it now.
        if let Kind::Cast(_) = e.k {
            e.eval_const(None)?;
        }
        Ok(e)
    };
    if is_text_const(&a) {
        // '1.5' next to an integer column has to stay a fraction.
        let t = if b.ty.is_int() && a.eval_const(None).is_ok_and(|v| matches!(&v, Value::Str(s) if s.trim().parse::<i64>().is_err())) { DataType::Float } else { b.ty };
        let a = lit(a, t)?;
        return coerce(a, b, what);
    }
    if is_text_const(&b) {
        let (b, a) = coerce(b, a, what)?;
        return Ok((a, b));
    }
    // BIT-style comparisons with 0 and 1.
    let bit = |e: &Ex| matches!(e.k, Kind::Const(Value::Int(0 | 1)));
    if a.ty == DataType::Bool && bit(&b) {
        return Ok((a, cast_to(b, DataType::Bool)));
    }
    if b.ty == DataType::Bool && bit(&a) {
        return Ok((cast_to(a, DataType::Bool), b));
    }
    err!(Bind, "cannot {what} {} and {}", a.ty.name(), b.ty.name())
}

fn cmp(op: BinOp, a: Ex, b: Ex) -> Result<Ex> {
    let (a, b) = coerce(a, b, "compare")?;
    Ok(fold(Ex::new(Kind::Cmp(op, Box::new(a), Box::new(b)), DataType::Bool)))
}
fn not(e: Ex) -> Ex {
    fold(Ex::new(Kind::Not(Box::new(e)), DataType::Bool))
}

fn has_param(e: &Ex) -> bool {
    e.any(&|e| matches!(e.k, Kind::Param(_)))
}
fn has_col(e: &Ex) -> bool {
    e.any(&|e| matches!(e.k, Kind::Col(_)))
}

impl<'a> Binder<'a> {
    pub fn new(db: &'a Database, txn: &'a mut Txn, cancel: &'a AtomicBool) -> Binder<'a> {
        Binder { db, txn, cancel, scopes: vec![], ctes: vec![], next_col: 0, next_sub: 0, aggs: None }
    }

    fn cols(&mut self, n: usize) -> ColId {
        let b = self.next_col;
        self.next_col += n as ColId;
        b
    }

    // ------------------------------------------------------------ names

    fn resolve(&mut self, level: usize, table: Option<&str>, name: &str) -> Result<Option<Ex>> {
        let mut found: Vec<Ex> = Vec::new();
        match &self.scopes[level] {
            Scope::Rels { rels, hidden } => {
                for r in rels {
                    if table.is_some_and(|t| !r.alias.eq_ignore_ascii_case(t)) {
                        continue;
                    }
                    for (i, n) in r.names.iter().enumerate() {
                        let id = r.base + i as u32;
                        if n.eq_ignore_ascii_case(name) && (table.is_some() || !hidden.contains(&id)) {
                            found.push(Ex::new(Kind::Col(id), r.types[i]));
                        }
                    }
                }
            }
            Scope::Wall => return Ok(None),
            Scope::Frame(_) => {}
        }
        match found.len() {
            0 => {}
            1 => return Ok(found.pop()),
            _ => return err!(Bind, "column \"{name}\" is ambiguous; qualify it with a table name"),
        }
        if level == 0 {
            return Ok(None);
        }
        let Some(e) = self.resolve(level - 1, table, name)? else { return Ok(None) };
        if let Scope::Frame(params) = &mut self.scopes[level] {
            let ty = e.ty;
            let i = params.iter().position(|p| p.same(&e)).unwrap_or_else(|| {
                params.push(e);
                params.len() - 1
            });
            return Ok(Some(Ex::new(Kind::Param(i), ty)));
        }
        Ok(Some(e))
    }

    fn column(&mut self, table: Option<&str>, name: &str, pos: usize) -> Result<Ex> {
        let r = if self.scopes.is_empty() { None } else { self.resolve(self.scopes.len() - 1, table, name)? };
        match r {
            Some(e) => Ok(e),
            None => {
                let q = table.map_or(String::new(), |t| format!("{t}."));
                Err(Error { kind: ErrKind::Bind, msg: format!("column \"{q}{name}\" does not exist"), pos: Some(pos) })
            }
        }
    }

    // ------------------------------------------------------------ expressions

    /// Binds a self-contained expression, such as a value to insert.
    pub fn constant(&mut self, e: &Expr) -> Result<Ex> {
        self.expr(e)
    }

    fn boxed(&mut self, e: &Expr) -> Result<Box<Ex>> {
        Ok(Box::new(self.expr(e)?))
    }

    /// Binds an expression used as a condition.
    fn cond(&mut self, e: &Expr) -> Result<Ex> {
        let x = self.expr(e)?;
        match x.ty {
            DataType::Bool => Ok(x),
            DataType::Null => Ok(cast_to(x, DataType::Bool)),
            _ => err!(Bind, "a condition must be true or false, not {}", x.ty.name()),
        }
    }

    fn expr(&mut self, e: &Expr) -> Result<Ex> {
        Ok(match e {
            Expr::Lit(v, t) => Ex::new(Kind::Const(v.clone()), *t),
            Expr::Col { table, name, pos } => self.column(table.as_deref(), name, *pos)?,
            Expr::Neg(x) => {
                let x = self.expr(x)?;
                let x = if is_text_const(&x) { cast_to(x, DataType::Float) } else { x };
                let ty = match x.ty {
                    DataType::Null => DataType::BigInt,
                    t if t.is_int() => DataType::BigInt,
                    DataType::Float => DataType::Float,
                    t => return err!(Bind, "cannot negate {}", t.name()),
                };
                fold(Ex::new(Kind::Neg(Box::new(cast_to(x, ty))), ty))
            }
            Expr::Not(x) => not(self.cond(x)?),
            Expr::Bin(BinOp::And, a, b) => and(vec![self.cond(a)?, self.cond(b)?]),
            Expr::Bin(BinOp::Or, a, b) => {
                let mut v = Vec::new();
                for x in [self.cond(a)?, self.cond(b)?] {
                    match x.k {
                        Kind::Or(o) => v.extend(o),
                        _ => v.push(x),
                    }
                }
                fold(Ex::new(Kind::Or(v), DataType::Bool))
            }
            Expr::Bin(op, a, b) if op.is_cmp() => {
                let (a, b) = (self.expr(a)?, self.expr(b)?);
                cmp(*op, a, b)?
            }
            Expr::Bin(op, a, b) => {
                let (a, b) = (self.expr(a)?, self.expr(b)?);
                self.arith(*op, a, b)?
            }
            Expr::IsNull(x, neg) => fold(Ex::new(Kind::IsNull(self.boxed(x)?, *neg), DataType::Bool)),
            Expr::Like { e, pat, esc, neg, nocase } => {
                let (e, pat) = (self.text(e)?, self.text(pat)?);
                let l = fold(Ex::new(Kind::Like { e: Box::new(e), pat: Box::new(pat), esc: *esc, nocase: *nocase }, DataType::Bool));
                if *neg { not(l) } else { l }
            }
            Expr::Between { e, lo, hi, neg } => {
                let (e, lo, hi) = (self.expr(e)?, self.expr(lo)?, self.expr(hi)?);
                let r = and(vec![cmp(BinOp::Ge, e.clone(), lo)?, cmp(BinOp::Le, e, hi)?]);
                if *neg { not(r) } else { r }
            }
            Expr::InList { e, list, neg } => {
                let e = self.expr(e)?;
                let list: Vec<Ex> = list.iter().map(|x| self.expr(x)).collect::<Result<_>>()?;
                let r = self.in_list(e, list)?;
                if *neg { not(r) } else { r }
            }
            Expr::InQuery { e, q, neg } => {
                let e = self.expr(e)?;
                let r = self.subquery(q, Some(e), false)?;
                if *neg { not(r) } else { r }
            }
            Expr::Exists(q) => self.subquery(q, None, true)?,
            Expr::Scalar(q) => self.subquery(q, None, false)?,
            Expr::Case { operand, whens, other } => {
                let op = operand.as_ref().map(|o| self.expr(o)).transpose()?;
                let (mut conds, mut vals) = (vec![], vec![]);
                for (c, v) in whens {
                    conds.push(match &op {
                        Some(o) => {
                            let c = self.expr(c)?;
                            cmp(BinOp::Eq, o.clone(), c)?
                        }
                        None => self.cond(c)?,
                    });
                    vals.push(self.expr(v)?);
                }
                let has_else = other.is_some();
                if let Some(o) = other {
                    vals.push(self.expr(o)?);
                }
                let (mut vals, ty) = self.common(vals, "CASE")?;
                let other = if has_else { vals.pop().map(Box::new) } else { None };
                Ex::new(Kind::Case(conds.into_iter().zip(vals).collect(), other), ty)
            }
            Expr::Cast(x, ty) => {
                let x = self.expr(x)?;
                let ok = match (x.ty, *ty) {
                    (a, b) if a == b || a == DataType::Null || a.is_text() || b.is_text() => true,
                    (a, b) if a.is_num() && b.is_num() => true,
                    (DataType::Bool, b) => b.is_num(),
                    (a, DataType::Bool) => a.is_int(),
                    (DataType::Date, DataType::Timestamp) | (DataType::Timestamp, DataType::Date) => true,
                    _ => false,
                };
                if !ok {
                    return err!(Bind, "cannot convert {} to {}", x.ty.name(), ty.name());
                }
                if x.ty == *ty { x } else { fold(Ex::new(Kind::Cast(Box::new(x)), *ty)) }
            }
            Expr::Func { name, args, distinct, star, pos } => self.func(name, args, *distinct, *star, *pos)?,
        })
    }

    fn text(&mut self, e: &Expr) -> Result<Ex> {
        let e = self.expr(e)?;
        Ok(if e.ty.is_text() { e } else { cast_to(e, DataType::Text(None)) })
    }

    fn arith(&mut self, op: BinOp, a: Ex, b: Ex) -> Result<Ex> {
        use DataType::*;
        if op == BinOp::Concat || (op == BinOp::Add && a.ty.is_text() && b.ty.is_text()) {
            // Unlike the CONCAT function, the operator yields NULL if either side is NULL.
            if a.as_const().is_some_and(|v| v.is_null()) || b.as_const().is_some_and(|v| v.is_null()) {
                return Ok(Ex::new(Kind::Const(Value::Null), Text(None)));
            }
            let (mut conds, mut parts) = (Vec::new(), Vec::new());
            for e in [a, b] {
                match e.k {
                    // Flatten chains, so a || b || c builds its result only once.
                    Kind::Case(mut w, Some(o))
                        if w.len() == 1 && matches!(w[0].1.k, Kind::Const(Value::Null)) && matches!(o.k, Kind::Func(Func::Concat, _)) =>
                    {
                        let Kind::Func(_, v) = o.k else { unreachable!() };
                        conds.push(w.pop().unwrap().0);
                        parts.extend(v);
                    }
                    Kind::Func(Func::Concat, v) => parts.extend(v),
                    _ => {
                        if e.as_const().is_none() {
                            conds.push(Ex::new(Kind::IsNull(Box::new(e.clone()), false), Bool));
                        }
                        parts.push(e)
                    }
                }
            }
            let cat = fold(Ex::new(Kind::Func(Func::Concat, parts), Text(None)));
            if conds.is_empty() {
                return Ok(cat);
            }
            let mut any = Vec::new();
            for c in conds {
                match c.k {
                    Kind::Or(v) => any.extend(v),
                    _ => any.push(c),
                }
            }
            let any = if any.len() == 1 { any.pop().unwrap() } else { Ex::new(Kind::Or(any), Bool) };
            return Ok(Ex::new(Kind::Case(vec![(any, Ex::new(Kind::Const(Value::Null), Text(None)))], Some(Box::new(cat))), Text(None)));
        }
        let bin = |op, a, b, ty| Ok(fold(Ex::new(Kind::Arith(op, Box::new(a), Box::new(b)), ty)));
        // Date arithmetic in days. A literal next to a date may be one itself.
        let dated = |e: Ex, other: DataType| match &e.k {
            Kind::Const(Value::Str(t)) if op == BinOp::Sub && other == Date && parse_date(t).is_some() => cast_to(e, Date),
            _ => e,
        };
        let (ta, tb) = (a.ty, b.ty);
        let (a, b) = (dated(a, tb), dated(b, ta));
        match (op, a.ty, b.ty) {
            (BinOp::Add | BinOp::Sub, Date, t) if t.is_int() => return bin(op, a, b, Date),
            (BinOp::Add, t, Date) if t.is_int() => return bin(op, a, b, Date),
            (BinOp::Sub, Date, Date) => return bin(op, a, b, BigInt),
            _ => {}
        }
        let num = |e: Ex| {
            if is_text_const(&e) {
                let int = matches!(&e.k, Kind::Const(Value::Str(s)) if s.trim().parse::<i64>().is_ok());
                cast_to(e, if int { BigInt } else { Float })
            } else if e.ty == Null {
                cast_to(e, BigInt)
            } else {
                e
            }
        };
        let (a, b) = (num(a), num(b));
        if !a.ty.is_num() || !b.ty.is_num() {
            return err!(Bind, "operator {} does not work on {} and {}", op.text(), a.ty.name(), b.ty.name());
        }
        let ty = if a.ty == Float || b.ty == Float { Float } else { BigInt };
        bin(op, cast_to(a, ty), cast_to(b, ty), ty)
    }

    fn common(&mut self, v: Vec<Ex>, what: &str) -> Result<(Vec<Ex>, DataType)> {
        let mut ty = DataType::Null;
        // Typed values decide; string literals adapt if they can.
        for e in v.iter().filter(|e| !is_text_const(e)).chain(v.iter().filter(|e| is_text_const(e))) {
            ty = match unify(ty, e.ty) {
                Some(t) => t,
                None if is_text_const(e) => ty,
                None => return err!(Bind, "{what} mixes {} and {}", ty.name(), e.ty.name()),
            };
        }
        Ok((v.into_iter().map(|e| cast_to(e, ty)).collect(), ty))
    }

    fn in_list(&mut self, e: Ex, list: Vec<Ex>) -> Result<Ex> {
        let (consts, rest): (Vec<Ex>, Vec<Ex>) = list.into_iter().partition(|x| x.as_const().is_some());
        let mut any = Vec::new();
        if !consts.is_empty() {
            let mut set = ConstSet { vals: vec![], ints: Default::default(), keys: Default::default(), has_null: false };
            for c in consts {
                let (x, c) = coerce(e.clone(), c, "compare")?;
                if x.ty.phys() != e.ty.phys() {
                    // Such as an integer column against 1.5. A plain comparison handles it.
                    any.push(cmp(BinOp::Eq, x, c)?);
                    continue;
                }
                match c.as_const() {
                    Some(Value::Null) => set.has_null = true,
                    Some(v) => {
                        let mut k = Vec::new();
                        encode_key_value(&mut k, v);
                        if set.keys.insert(k) {
                            set.vals.push(v.clone());
                            if let Value::Int(i) = v {
                                set.ints.insert(*i);
                            }
                        }
                    }
                    None => any.push(cmp(BinOp::Eq, x, c)?),
                }
            }
            set.vals.sort_by(cmp_values);
            if set.has_null || !set.vals.is_empty() {
                any.push(fold(Ex::new(Kind::InSet(Box::new(cast_to(e.clone(), e.ty)), Arc::new(set)), DataType::Bool)));
            }
        }
        for x in rest {
            any.push(cmp(BinOp::Eq, e.clone(), x)?);
        }
        Ok(if any.len() == 1 { any.pop().unwrap() } else { fold(Ex::new(Kind::Or(any), DataType::Bool)) })
    }

    fn func(&mut self, name: &str, args: &[Expr], distinct: bool, star: bool, pos: usize) -> Result<Ex> {
        use DataType::*;
        let agg = match name {
            "COUNT" if star => Some(AggFn::CountStar),
            "COUNT" => Some(AggFn::Count),
            "SUM" => Some(AggFn::Sum),
            "AVG" => Some(AggFn::Avg),
            "MIN" => Some(AggFn::Min),
            "MAX" => Some(AggFn::Max),
            _ => None,
        };
        fn at<T>(pos: usize, msg: String) -> Result<T> {
            Err(Error { kind: ErrKind::Bind, msg, pos: Some(pos) })
        }
        let fail = |m: String| at(pos, m);
        if let Some(f) = agg {
            let Some(aggs) = self.aggs.take() else {
                return fail(format!("aggregate {name} is not allowed here"));
            };
            let r = (|| {
                if f == AggFn::CountStar {
                    return Ok(AggCall { f, arg: None, distinct: false, ty: BigInt });
                }
                if args.len() != 1 {
                    return at(pos, format!("{name} takes one argument"));
                }
                let a = self.expr(&args[0])?;
                let (a, ty) = match f {
                    AggFn::Count => (a, BigInt),
                    AggFn::Sum | AggFn::Avg => {
                        let a = if a.ty == Null { cast_to(a, BigInt) } else { a };
                        if !a.ty.is_num() {
                            return at(pos, format!("{name} needs a number, not {}", a.ty.name()));
                        }
                        let ty = if f == AggFn::Avg || a.ty == Float { Float } else { BigInt };
                        (a, ty)
                    }
                    _ => {
                        let t = if a.ty == Null { BigInt } else { a.ty };
                        (cast_to(a, t), t)
                    }
                };
                // A constant argument that is not NULL makes COUNT(x) the same as COUNT(*).
                if f == AggFn::Count && !distinct && a.as_const().is_some_and(|v| !v.is_null()) {
                    return Ok(AggCall { f: AggFn::CountStar, arg: None, distinct: false, ty });
                }
                Ok(AggCall { f, arg: Some(a), distinct: distinct && !matches!(f, AggFn::Min | AggFn::Max), ty })
            })();
            self.aggs = Some(aggs);
            let call: AggCall = r?;
            let ty = call.ty;
            let seen = self.aggs.as_ref().unwrap().iter().find(|(c, _)| {
                c.f == call.f
                    && c.distinct == call.distinct
                    && match (&c.arg, &call.arg) {
                        (Some(a), Some(b)) => a.same(b),
                        (None, None) => true,
                        _ => false,
                    }
            });
            let id = match seen {
                Some(s) => s.1,
                None => {
                    let id = self.cols(1);
                    self.aggs.as_mut().unwrap().push((call, id));
                    id
                }
            };
            return Ok(Ex::new(Kind::Col(id), ty));
        }
        if star || distinct {
            return fail(format!("{name} is not an aggregate function"));
        }
        let mut a: Vec<Ex> = args.iter().map(|x| self.expr(x)).collect::<Result<_>>()?;
        let n = a.len();
        if matches!(name, "COALESCE" | "ISNULL" | "IFNULL" | "NVL") && n >= 1 {
            let (v, ty) = self.common(a, name)?;
            return Ok(fold(Ex::new(Kind::Coalesce(v), ty)));
        }
        let text = Text(None);
        // Name, accepted argument types, result. 'n' number, 'i' integer, 's' text, 't'
        // timestamp, 'd' date or timestamp, 'x' anything; capitals are optional.
        let (f, sig, ty) = match name {
            "ABS" => (Func::Abs, "n", Null),
            "SIGN" => (Func::Sign, "n", BigInt),
            "ROUND" => (Func::Round, "nI", Null),
            "CEIL" | "CEILING" => (Func::Ceil, "n", Null),
            "FLOOR" => (Func::Floor, "n", Null),
            "SQRT" => (Func::Sqrt, "n", Float),
            "POWER" | "POW" => (Func::Power, "nn", Float),
            "EXP" => (Func::Exp, "n", Float),
            "LN" | "LOG" => (Func::Ln, "n", Float),
            "LOG10" => (Func::Log10, "n", Float),
            "MOD" if n == 2 => {
                let b = a.pop().unwrap();
                return self.arith(BinOp::Mod, a.pop().unwrap(), b);
            }
            "RANDOM" | "RAND" => (Func::Random, "", Float),
            "UPPER" => (Func::Upper, "s", text),
            "LOWER" => (Func::Lower, "s", text),
            "LENGTH" | "LEN" | "CHAR_LENGTH" => (Func::Length, "s", BigInt),
            "SUBSTRING" | "SUBSTR" => (Func::Substr, "siI", text),
            "TRIM" => (Func::Trim, "s", text),
            "LTRIM" => (Func::Ltrim, "s", text),
            "RTRIM" => (Func::Rtrim, "s", text),
            "REPLACE" => (Func::Replace, "sss", text),
            "LEFT" => (Func::Left, "si", text),
            "RIGHT" => (Func::Right, "si", text),
            "REVERSE" => (Func::Reverse, "s", text),
            "CHARINDEX" => (Func::Position, "ss", BigInt),
            "INSTR" => {
                a.reverse();
                (Func::Position, "ss", BigInt)
            }
            "REPEAT" | "REPLICATE" => (Func::Repeat, "si", text),
            "CONCAT" if n > 0 => return Ok(fold(Ex::new(Kind::Func(Func::Concat, a), text))),
            "NULLIF" if n == 2 => {
                if a[0].ty == Null {
                    return Ok(a.swap_remove(0));
                }
                let ty = a[0].ty;
                let y = a.pop().unwrap();
                let (x, y) = coerce(a.pop().unwrap(), y, "compare")?;
                return Ok(cast_to(fold(Ex::new(Kind::Func(Func::NullIf, vec![x.clone(), y]), x.ty)), ty));
            }
            "GREATEST" | "LEAST" if n > 0 => {
                let (v, ty) = self.common(a, name)?;
                return Ok(fold(Ex::new(Kind::Func(if name == "LEAST" { Func::Least } else { Func::Greatest }, v), ty)));
            }
            "NOW" | "GETDATE" | "CURRENT_TIMESTAMP" => (Func::Now, "", Timestamp),
            "CURRENT_DATE" | "TODAY" => (Func::Today, "", Date),
            "YEAR" => (Func::Year, "d", BigInt),
            "QUARTER" => (Func::Quarter, "d", BigInt),
            "MONTH" => (Func::Month, "d", BigInt),
            "DAY" => (Func::Day, "d", BigInt),
            "HOUR" => (Func::Hour, "d", BigInt),
            "MINUTE" => (Func::Minute, "d", BigInt),
            "SECOND" => (Func::Second, "d", BigInt),
            "DAYOFWEEK" | "DOW" => (Func::DayOfWeek, "d", BigInt),
            "DAYOFYEAR" | "DOY" => (Func::DayOfYear, "d", BigInt),
            "DATEADD" => (Func::DateAdd, "sid", Null),
            "DATEDIFF" => (Func::DateDiff, "stt", BigInt),
            "DATE_TRUNC" | "DATETRUNC" => (Func::DateTrunc, "st", Timestamp),
            _ => return fail(format!("function {name} does not exist")),
        };
        let least = sig.bytes().filter(|c| c.is_ascii_lowercase()).count();
        if n < least || n > sig.len() {
            return fail(format!("{name} takes {} argument{}", if least == sig.len() { least.to_string() } else { format!("{least} to {}", sig.len()) }, if sig.len() == 1 { "" } else { "s" }));
        }
        for (x, k) in a.iter_mut().zip(sig.bytes()) {
            let e = std::mem::replace(x, Ex::bool(true));
            let free = is_text_const(&e) || e.ty == Null;
            let ok = |ty: DataType| free || e.ty == ty;
            *x = match k.to_ascii_lowercase() {
                b's' => {
                    if e.ty.is_text() { e } else { cast_to(e, text) }
                }
                b'i' if free || e.ty.is_int() => cast_to(e, BigInt),
                b'n' if free => cast_to(e, Float),
                b'n' if e.ty.is_num() => e,
                b't' if ok(Timestamp) || e.ty == Date => cast_to(e, Timestamp),
                b'd' if free => cast_to(e, Timestamp),
                b'd' if e.ty == Date || e.ty == Timestamp => e,
                _ => return fail(format!("{name} does not accept {}", e.ty.name())),
            };
        }
        let ty = match f {
            Func::Abs | Func::Ceil | Func::Floor | Func::Round => if a[0].ty == Float { Float } else { BigInt },
            Func::DateAdd => {
                // Adding hours to a date gives a point in time.
                let fine = matches!(&a[0].k, Kind::Const(Value::Str(u)) if ["HOUR", "HOURS", "HH", "MINUTE", "MINUTES", "MI", "N", "SECOND", "SECONDS", "SS", "S", "MILLISECOND", "MILLISECONDS", "MS"].contains(&&u[..]));
                if fine {
                    let d = a.pop().unwrap();
                    a.push(cast_to(d, Timestamp));
                }
                a[2].ty
            }
            _ => ty,
        };
        Ok(fold(Ex::new(Kind::Func(f, a), ty)))
    }

    // ------------------------------------------------------------ subqueries

    fn subquery(&mut self, q: &Query, key: Option<Ex>, exists: bool) -> Result<Ex> {
        let id = self.next_sub;
        self.next_sub += 1;
        let aggs = self.aggs.take();
        self.scopes.push(Scope::Frame(vec![]));
        // A single plain SELECT is kept as a block, so its correlation can be analyzed.
        let mut block = None;
        let r = match &q.body {
            Body::Select(s) if q.ctes.is_empty() => self.select(s, q).map(|(b, names)| {
                block = Some(b);
                (None, names.len())
            }),
            _ => self.query(q).map(|b| (Some(b.plan), b.names.len())),
        };
        let Some(Scope::Frame(params)) = self.scopes.pop() else { unreachable!() };
        self.aggs = aggs;
        let (plan, width) = r?;
        if !exists && width != 1 {
            return err!(Bind, "a subquery used as a value must return one column, not {width}");
        }
        let mut keyed = None;
        if let (Some(b), false) = (&block, params.is_empty()) {
            if key.is_none() {
                keyed = self.decorrelate(b, &params, exists, id)?;
            }
        }
        let plan = match (plan, block) {
            (Some(p), _) => p,
            (None, Some(mut b)) => {
                if exists && !b.grouped && b.limit.is_none() {
                    // One row settles the question.
                    b.select = vec![Ex::int(1)];
                    b.order.clear();
                    b.distinct = false;
                    b.limit = Some(Ex::int(1));
                }
                plan_block(b)?
            }
            _ => unreachable!(),
        };
        let out = if exists { DataType::Null } else { plan.types[0] };
        let (kind, ty, keys, plan) = match key {
            Some(k) => {
                // Bring both sides to one type.
                let col = Ex::new(Kind::Col(0), out);
                let (k, c) = coerce(k, col, "compare")?;
                (SubKind::In, DataType::Bool, vec![k], if matches!(c.k, Kind::Col(_)) { plan } else { project(plan, vec![c]) })
            }
            None if exists => (SubKind::Exists, DataType::Bool, vec![], plan),
            None => (SubKind::Scalar, out, vec![], plan),
        };
        Ok(Ex::new(Kind::Sub(Arc::new(SubQ { id, kind, plan, params, keys, keyed })), ty))
    }

    /// If a subquery depends on the outer row only through equalities, rewrites it to run
    /// once and be looked up by those keys.
    fn decorrelate(&mut self, b: &Block, params: &[Ex], exists: bool, id: usize) -> Result<Option<Arc<SubQ>>> {
        let simple = !b.distinct && b.limit.is_none() && b.offset.is_none() && b.having.is_empty();
        let shape = if exists { !b.grouped } else { b.grouped && b.group.is_empty() };
        fn tree_ok(t: &Tree) -> bool {
            match t {
                Tree::Join { l, r, on, .. } => !on.iter().any(has_param) && tree_ok(l) && tree_ok(r),
                Tree::Unit => false,
                Tree::Rel(_) => true,
            }
        }
        if !simple || !shape || !tree_ok(&b.tree) {
            return Ok(None);
        }
        if !exists && (b.select.iter().any(has_param) || b.aggs.iter().any(|a| a.0.arg.as_ref().is_some_and(has_param))) {
            return Ok(None);
        }
        let (mut inner, mut outer, mut rest) = (vec![], vec![], vec![]);
        for c in &b.filter {
            if !has_param(c) {
                rest.push(c.clone());
                continue;
            }
            let Kind::Cmp(BinOp::Eq, x, y) = &c.k else { return Ok(None) };
            let pure = |i: &Ex, o: &Ex| has_col(i) && !has_param(i) && has_param(o) && !has_col(o);
            let (i, o) = if pure(x, y) {
                (x, y)
            } else if pure(y, x) {
                (y, x)
            } else {
                return Ok(None);
            };
            inner.push((**i).clone());
            outer.push((**o).clone().map(&mut |e| if let Kind::Param(p) = e.k { params[p].clone() } else { e }));
        }
        if inner.is_empty() {
            return Ok(None);
        }
        let mut n = b.clone();
        n.filter = rest;
        n.order.clear();
        let kind = if exists {
            n.select = inner;
            SubKind::ExistsKey
        } else {
            // The value for an outer row without partners: the aggregate of no rows.
            let empty = b.select[0].clone().map(&mut |e| match e.k {
                Kind::Col(c) => {
                    let zero = b.aggs.iter().any(|a| a.1 == c && matches!(a.0.f, AggFn::Count | AggFn::CountStar));
                    Ex::new(Kind::Const(if zero { Value::Int(0) } else { Value::Null }), e.ty)
                }
                _ => e,
            });
            if empty.any(&|e| matches!(e.k, Kind::Sub(_) | Kind::Func(Func::Now | Func::Today | Func::Random, _))) {
                return Ok(None);
            }
            let Ok(v) = empty.eval_const(None) else { return Ok(None) };
            let mut sel = Vec::new();
            for k in inner {
                let c = self.cols(1);
                sel.push(Ex::new(Kind::Col(c), k.ty));
                n.group.push((k, c));
            }
            sel.append(&mut n.select);
            n.select = sel;
            SubKind::ScalarKey(v)
        };
        let plan = plan_block(n)?;
        Ok(Some(Arc::new(SubQ { id, kind, plan, params: vec![], keys: outer, keyed: None })))
    }

    // ------------------------------------------------------------ FROM

    fn table(&mut self, db: Option<&str>, name: &str) -> Result<Arc<Table>> {
        if db.is_some_and(|d| !d.eq_ignore_ascii_case(&self.db.name)) {
            return err!(Bind, "queries across databases are not supported; run USE {} first", db.unwrap());
        }
        self.db.table(self.txn, name, LockMode::Shared, self.cancel)
    }

    fn add_rel(&mut self, rels: &mut Vec<Rel>, alias: String, names: Vec<String>, types: Vec<DataType>, src: Src) -> Result<Tree> {
        if rels.iter().any(|r| r.alias.eq_ignore_ascii_case(&alias)) {
            return err!(Bind, "table name \"{alias}\" is used twice; give one of them an alias");
        }
        if rels.len() >= 100 {
            return err!(Bind, "too many tables in one query");
        }
        let base = self.cols(types.len() + 1);
        rels.push(Rel { alias, names, types, base, src });
        Ok(Tree::Rel(rels.len() - 1))
    }

    fn sub_rel(&mut self, rels: &mut Vec<Rel>, alias: String, cols: &[String], names: Vec<String>, plan: Plan) -> Result<Tree> {
        let mut names = names;
        if cols.len() > names.len() {
            return err!(Bind, "\"{alias}\" has {} columns, but {} names were given", names.len(), cols.len());
        }
        names.splice(..cols.len(), cols.iter().cloned());
        let types = plan.types.clone();
        self.add_rel(rels, alias, names, types, Src::Plan(plan))
    }

    fn from(&mut self, t: &TableRef, rels: &mut Vec<Rel>, hidden: &mut Vec<ColId>) -> Result<Tree> {
        match t {
            TableRef::Table { db, name, alias } => {
                let shown = alias.clone().unwrap_or_else(|| name.clone());
                if db.is_none() {
                    if let Some((_, names, plan)) = self.ctes.iter().rev().find(|c| c.0.eq_ignore_ascii_case(name)).cloned() {
                        return self.sub_rel(rels, shown, &[], names, plan);
                    }
                }
                let t = self.table(db.as_deref(), name)?;
                let names = t.def.cols.iter().map(|c| c.name.clone()).collect();
                let types = t.def.cols.iter().map(|c| c.ty).collect();
                self.add_rel(rels, shown, names, types, Src::Table(t))
            }
            TableRef::Sub { q, alias, cols } => {
                let b = self.walled(|s| s.query(q))?;
                self.sub_rel(rels, alias.clone(), cols, b.names, b.plan)
            }
            TableRef::Func { name, args, alias, cols } => {
                if !name.eq_ignore_ascii_case("generate_series") {
                    return err!(Bind, "table function {name} does not exist");
                }
                if !(2..=3).contains(&args.len()) {
                    return err!(Bind, "generate_series takes a start, an end and an optional step");
                }
                let mut a = Vec::new();
                for x in args {
                    let e = self.walled(|s| s.expr(x))?;
                    if !e.ty.is_int() {
                        return err!(Bind, "generate_series needs integers");
                    }
                    a.push(e);
                }
                let n = |i: usize| if let Some(Value::Int(v)) = a.get(i).and_then(|e| e.as_const()) { *v as f64 } else { 1.0 };
                let rows = ((n(1) - n(0)) / n(2) + 1.0).max(0.0);
                let plan = Plan { node: Node::Series(a), types: vec![DataType::BigInt], rows, cost: rows * 0.001 };
                self.sub_rel(rels, alias.clone().unwrap_or(name.clone()), cols, vec!["value".into()], plan)
            }
            TableRef::Join { l, r, kind, on, using } => {
                let lt = self.from(l, rels, hidden)?;
                let split = rels.len();
                let rt = self.from(r, rels, hidden)?;
                let mut conds = Vec::new();
                let first = rels_start(&lt);
                for u in using {
                    let find = |rs: &[Rel]| -> Result<Ex> {
                        let mut hits = rs.iter().flat_map(|r| {
                            r.names.iter().enumerate().filter(|(_, n)| n.eq_ignore_ascii_case(u)).map(|(i, _)| Ex::new(Kind::Col(r.base + i as u32), r.types[i]))
                        });
                        match (hits.next(), *kind) {
                            (_, JoinKind::Full) => err!(Bind, "USING is not supported with FULL JOIN; use ON"),
                            (Some(e), _) => Ok(e),
                            (None, _) => err!(Bind, "column \"{u}\" in USING does not exist on both sides"),
                        }
                    };
                    let (a, b) = (find(&rels[first..split])?, find(&rels[split..])?);
                    // The unqualified name means the side that is never padded with NULLs.
                    if let Kind::Col(c) = if *kind == JoinKind::Right { &a.k } else { &b.k } {
                        hidden.push(*c);
                    }
                    conds.push(cmp(BinOp::Eq, a, b)?);
                }
                if let Some(on) = on {
                    self.scopes.push(Scope::Rels { rels: rels[first..].to_vec(), hidden: hidden.clone() });
                    let e = self.cond(on);
                    self.scopes.pop();
                    conjuncts(e?, &mut conds);
                }
                Ok(Tree::Join { kind: *kind, l: Box::new(lt), r: Box::new(rt), on: conds })
            }
        }
    }

    fn walled<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let aggs = self.aggs.take();
        self.scopes.push(Scope::Wall);
        let r = f(self);
        self.scopes.pop();
        self.aggs = aggs;
        r
    }

    // ------------------------------------------------------------ SELECT

    /// Binds a SELECT together with the ORDER BY and LIMIT of its query.
    fn select(&mut self, s: &Select, q: &Query) -> Result<(Block, Vec<String>)> {
        let (mut rels, mut hidden) = (Vec::new(), Vec::new());
        let tree = match &s.from {
            Some(f) => self.from(f, &mut rels, &mut hidden)?,
            None => Tree::Unit,
        };
        self.scopes.push(Scope::Rels { rels: rels.clone(), hidden: hidden.clone() });
        let r = self.select_in_scope(s, q, rels, hidden, tree);
        self.scopes.pop();
        self.aggs = None;
        r
    }

    fn select_in_scope(&mut self, s: &Select, q: &Query, rels: Vec<Rel>, hidden: Vec<ColId>, tree: Tree) -> Result<(Block, Vec<String>)> {
        let mut filter = Vec::new();
        self.aggs = None;
        if let Some(f) = &s.filter {
            conjuncts(self.cond(f)?, &mut filter);
        }
        // Select list.
        self.aggs = Some(vec![]);
        let (mut select, mut names) = (Vec::new(), Vec::new());
        for it in &s.items {
            match it {
                SelectItem::Star(t) => {
                    let mut any = false;
                    for r in rels.iter().filter(|r| t.as_ref().is_none_or(|t| r.alias.eq_ignore_ascii_case(t))) {
                        any = true;
                        for (i, n) in r.names.iter().enumerate() {
                            let id = r.base + i as u32;
                            if t.is_none() && hidden.contains(&id) {
                                continue;
                            }
                            select.push(Ex::new(Kind::Col(id), r.types[i]));
                            names.push(n.clone());
                        }
                    }
                    if !any {
                        return match t {
                            Some(t) => err!(Bind, "table \"{t}\" is not part of this query"),
                            None => err!(Bind, "SELECT * needs a FROM clause"),
                        };
                    }
                }
                SelectItem::Expr(e, alias) => {
                    select.push(self.expr(e)?);
                    names.push(alias.clone().unwrap_or_else(|| match e {
                        Expr::Col { name, .. } => name.clone(),
                        Expr::Func { name, .. } => name.to_lowercase(),
                        _ => String::new(),
                    }));
                }
            }
        }
        let by_alias = |e: &Expr| -> Option<usize> {
            let Expr::Col { table: None, name, .. } = e else { return None };
            s.items.iter().any(|i| matches!(i, SelectItem::Expr(_, Some(a)) if a.eq_ignore_ascii_case(name))).then(|| names.iter().position(|n| n.eq_ignore_ascii_case(name)))?
        };
        let ordinal = |e: &Expr, what: &str| -> Result<Option<usize>> {
            let Expr::Lit(Value::Int(i), _) = e else { return Ok(None) };
            if *i < 1 || *i as usize > select.len() {
                return err!(Bind, "{what} position {i} is not in the select list");
            }
            Ok(Some(*i as usize - 1))
        };
        let mut having = Vec::new();
        if let Some(h) = &s.having {
            conjuncts(self.cond(h)?, &mut having);
        }
        let mut order = Vec::new();
        for (e, d) in &q.order_by {
            let x = match (ordinal(e, "ORDER BY")?, by_alias(e)) {
                (Some(i), _) | (_, Some(i)) => select[i].clone(),
                _ => self.expr(e)?,
            };
            order.push((x, *d));
        }
        let aggs = self.aggs.take().unwrap();
        let mut group = Vec::new();
        for g in &s.group_by {
            // A column wins over an alias of the same name here, unlike in ORDER BY.
            let x = match ordinal(g, "GROUP BY")? {
                Some(i) => select[i].clone(),
                None => match (self.expr(g), by_alias(g)) {
                    (Ok(x), _) => x,
                    (Err(_), Some(i)) => select[i].clone(),
                    (Err(e), None) => return Err(e),
                },
            };
            if x.any(&|e| matches!(e.k, Kind::Col(c) if aggs.iter().any(|a| a.1 == c))) {
                return err!(Bind, "aggregates are not allowed in GROUP BY");
            }
            let id = self.cols(1);
            group.push((x, id));
        }
        let grouped = !group.is_empty() || !aggs.is_empty() || s.having.is_some();
        if grouped {
            let mut stray = None;
            let mut fix = |e: Ex| {
                e.rewrite(&mut |e| {
                    if let Some(g) = group.iter().find(|g| g.0.same(e)) {
                        return Some(Ex::new(Kind::Col(g.1), e.ty));
                    }
                    if let Kind::Col(c) = e.k {
                        if !aggs.iter().any(|a| a.1 == c) {
                            stray.get_or_insert(c);
                        }
                    }
                    None
                })
            };
            select = select.into_iter().map(&mut fix).collect();
            having = having.into_iter().map(&mut fix).collect();
            order = order.into_iter().map(|(e, d)| (fix(e), d)).collect();
            if let Some(c) = stray {
                let name = rels
                    .iter()
                    .find(|r| c >= r.base && ((c - r.base) as usize) < r.names.len())
                    .map_or("?".into(), |r| r.names[(c - r.base) as usize].clone());
                return err!(Bind, "column \"{name}\" must appear in GROUP BY or inside an aggregate function");
            }
        }
        let mut limit = self.count(q.limit.as_ref(), "LIMIT")?;
        if let Some(t) = &s.top {
            if limit.is_some() {
                return err!(Bind, "use either TOP or LIMIT, not both");
            }
            limit = self.count(Some(t), "TOP")?;
        }
        let offset = self.count(q.offset.as_ref(), "OFFSET")?;
        // Constants do not affect the order.
        order.retain(|o| o.0.as_const().is_none());
        Ok((Block { rels, tree, filter, grouped, group, aggs, having, select, distinct: s.distinct, order, limit, offset }, names))
    }

    fn count(&mut self, e: Option<&Expr>, what: &str) -> Result<Option<Ex>> {
        let Some(e) = e else { return Ok(None) };
        let x = self.walled(|s| s.expr(e))?;
        if !x.ty.is_int() {
            return err!(Bind, "{what} must be a whole number");
        }
        if matches!(x.as_const(), Some(Value::Int(i)) if *i < 0) {
            return err!(Bind, "{what} must not be negative");
        }
        Ok(Some(x))
    }

    // ------------------------------------------------------------ whole queries

    pub fn query(&mut self, q: &Query) -> Result<Bound> {
        let depth = self.ctes.len();
        for c in &q.ctes {
            let b = self.walled(|s| s.query(&c.q))?;
            if !c.cols.is_empty() && c.cols.len() != b.names.len() {
                return err!(Bind, "\"{}\" has {} columns, but {} names were given", c.name, b.names.len(), c.cols.len());
            }
            let names = if c.cols.is_empty() { b.names } else { c.cols.clone() };
            self.ctes.push((c.name.clone(), names, b.plan));
        }
        let r = self.query_body(q);
        self.ctes.truncate(depth);
        r
    }

    fn query_body(&mut self, q: &Query) -> Result<Bound> {
        if let Body::Select(s) = &q.body {
            let (b, names) = self.select(s, q)?;
            return Ok(Bound { plan: plan_block(b)?, names });
        }
        let mut b = self.body(&q.body)?;
        if !q.order_by.is_empty() {
            // Only output columns can be used here.
            let mut keys = Vec::new();
            for (e, d) in &q.order_by {
                let i = match e {
                    Expr::Lit(Value::Int(i), _) => (*i as usize).checked_sub(1).filter(|i| *i < b.names.len()),
                    Expr::Col { table: None, name, .. } => b.names.iter().position(|n| n.eq_ignore_ascii_case(name)),
                    _ => None,
                };
                let Some(i) = i else { return err!(Bind, "ORDER BY after a set operation must name an output column") };
                keys.push((Ex::new(Kind::Col(i as u32), b.plan.types[i]), *d));
            }
            let l = self.count(q.limit.as_ref(), "LIMIT")?;
            let o = self.count(q.offset.as_ref(), "OFFSET")?;
            b.plan = sort_plan(b.plan, keys, l, o);
        }
        let l = self.count(q.limit.as_ref(), "LIMIT")?;
        let o = self.count(q.offset.as_ref(), "OFFSET")?;
        b.plan = limit_plan(b.plan, l, o);
        Ok(b)
    }

    fn body(&mut self, b: &Body) -> Result<Bound> {
        let bare = |b: &Body| Query { ctes: vec![], body: b.clone(), order_by: vec![], limit: None, offset: None };
        match b {
            Body::Select(_) => self.query_body(&bare(b)),
            Body::Nested(q) => self.query(q),
            Body::Values(rows) => {
                let w = rows[0].len();
                let mut cols: Vec<Vec<Ex>> = vec![vec![]; w];
                for r in rows {
                    if r.len() != w {
                        return err!(Bind, "VALUES rows have different lengths: {w} and {}", r.len());
                    }
                    for (c, e) in cols.iter_mut().zip(r) {
                        c.push(self.expr(e)?);
                    }
                }
                let mut types = Vec::new();
                let mut done = Vec::new();
                for c in cols {
                    let (c, t) = self.common(c, "VALUES column")?;
                    types.push(t);
                    done.push(c.into_iter());
                }
                let out: Vec<Vec<Ex>> = (0..rows.len()).map(|_| done.iter_mut().map(|c| c.next().unwrap()).collect()).collect();
                let names = (1..=w).map(|i| format!("column{i}")).collect();
                Ok(Bound { plan: Plan { rows: out.len() as f64, cost: out.len() as f64 * 0.1, node: Node::Values(out), types }, names })
            }
            Body::Set { op, all, l, r } => {
                let (l, r) = (self.body(l)?, self.body(r)?);
                if l.names.len() != r.names.len() {
                    return err!(Bind, "both sides of a set operation need the same number of columns, not {} and {}", l.names.len(), r.names.len());
                }
                let mut types = Vec::new();
                for (a, b) in l.plan.types.iter().zip(&r.plan.types) {
                    match unify(*a, *b) {
                        Some(t) => types.push(t),
                        None => return err!(Bind, "set operation mixes {} and {}", a.name(), b.name()),
                    }
                }
                let conv = |p: Plan| {
                    let e = p.types.iter().zip(&types).enumerate().map(|(i, (a, b))| cast_to(Ex::new(Kind::Col(i as u32), *a), *b)).collect();
                    let p = project(p, e);
                    Plan { types: types.clone(), ..p }
                };
                let (lp, rp) = (conv(l.plan), conv(r.plan));
                let (rows, cost) = (lp.rows + rp.rows, lp.cost + rp.cost);
                let plan = if *op == ast::SetOp::Union {
                    let mut v = Vec::new();
                    for p in [lp, rp] {
                        match p.node {
                            Node::Union(k) if p.types == types => v.extend(k),
                            _ => v.push(p),
                        }
                    }
                    let u = Plan { node: Node::Union(v), types, rows, cost };
                    if *all { u } else { distinct(u) }
                } else {
                    Plan { rows: lp.rows * 0.5, cost: cost + rows * 0.05, types, node: Node::SetOp { op: *op, all: *all, l: Box::new(lp), r: Box::new(rp) } }
                };
                Ok(Bound { plan, names: l.names })
            }
        }
    }

    // ------------------------------------------------------------ UPDATE and DELETE

    /// Plans the search for the rows to change. The plan returns each row's TID, followed
    /// for updates by the complete new row.
    pub fn target(
        &mut self,
        table: &Arc<Table>,
        alias: Option<&str>,
        sets: Option<&[(String, Expr)]>,
        from: Option<&TableRef>,
        filter: Option<&Expr>,
    ) -> Result<Plan> {
        let (mut rels, mut hidden) = (Vec::new(), Vec::new());
        let names = table.def.cols.iter().map(|c| c.name.clone()).collect();
        let types: Vec<DataType> = table.def.cols.iter().map(|c| c.ty).collect();
        let n = types.len();
        let mut tree = self.add_rel(&mut rels, alias.unwrap_or(&table.def.name).to_string(), names, types, Src::Table(table.clone()))?;
        if let Some(f) = from {
            let r = self.from(f, &mut rels, &mut hidden)?;
            tree = Tree::Join { kind: JoinKind::Inner, l: Box::new(tree), r: Box::new(r), on: vec![] };
        }
        let base = rels[0].base;
        self.scopes.push(Scope::Rels { rels: rels.clone(), hidden });
        let r = (|| {
            let mut conds = Vec::new();
            if let Some(f) = filter {
                conjuncts(self.cond(f)?, &mut conds);
            }
            let mut select = vec![Ex::new(Kind::Col(base + n as u32), DataType::BigInt)];
            if let Some(sets) = sets {
                let mut new: Vec<Option<Ex>> = vec![None; n];
                for (c, e) in sets {
                    let Some(i) = table.def.col(c) else {
                        return err!(Bind, "column \"{c}\" does not exist in table \"{}\"", table.def.name);
                    };
                    if new[i].is_some() {
                        return err!(Bind, "column \"{c}\" is set twice");
                    }
                    let e = self.expr(e)?;
                    new[i] = Some(assignable(e, &table.def.cols[i])?);
                }
                for (i, e) in new.into_iter().enumerate() {
                    select.push(e.unwrap_or(Ex::new(Kind::Col(base + i as u32), table.def.cols[i].ty)));
                }
            }
            Ok((conds, select))
        })();
        self.scopes.pop();
        let (filter, select) = r?;
        plan_block(Block {
            rels,
            tree,
            filter,
            grouped: false,
            group: vec![],
            aggs: vec![],
            having: vec![],
            select,
            distinct: false,
            order: vec![],
            limit: None,
            offset: None,
        })
    }
}

fn rels_start(t: &Tree) -> usize {
    match t {
        Tree::Rel(r) => *r,
        Tree::Join { l, .. } => rels_start(l),
        Tree::Unit => 0,
    }
}

/// Checks that an expression can be stored in a column. The conversion itself happens
/// when the row is written.
pub fn assignable(e: Ex, c: &crate::db::ColumnDef) -> Result<Ex> {
    let (a, b) = (e.ty, c.ty);
    let ok = a == DataType::Null
        || a.is_text()
        || a == b
        || (a.is_num() && b.is_num())
        || b.is_text()
        || matches!((a, b), (DataType::Date, DataType::Timestamp) | (DataType::Timestamp, DataType::Date))
        || (a.is_int() && b == DataType::Bool)
        || (a == DataType::Bool && b.is_int());
    if !ok {
        return err!(Bind, "column \"{}\" is {}, but the value is {}", c.name, b.name(), a.name());
    }
    Ok(e)
}
