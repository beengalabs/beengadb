//! Queries: joins, grouping, subqueries, functions, and the use of indexes.
//!
//! A query is bound first: every column name is resolved to a place in a
//! row, every function checked, and every subquery planned. Then it runs over
//! the rows in memory. Each level of a query (the query itself, and each
//! subquery inside it) has a row; a column of an outer level is reached by how
//! many levels up it is.
//!
//! Values are compared and computed exactly,
//! or refused. Nothing here rounds except ROUND, CAST, AVG and division, which
//! say so.

use crate::json::{self, Json};
use crate::db::{read_src, refuse, Error, OutCol, Src, State, R};
use crate::sql::{map_expr, AggF, Expr, From, JoinKind, Query, SelItem, Select, SetExpr};
use crate::types::*;
use crate::catalog::{Key, Row};
use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;

fn r<T>(x: Result<T, String>) -> R<T> {
    x.map_err(Error::Refused)
}

// ---- Bound expressions and plans ------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum B {
    Lit(Value),
    /// A value of the statement, by its place among them: only in a plan
    /// kept for a statement's shape, until `fill` puts the value in.
    Param(usize),
    /// A column: how many levels up, and its place in that level's row.
    Col(usize, usize),
    /// Evaluate against the first row of the current group.
    Rep(Box<B>),
    Neg(Box<B>),
    Not(Box<B>),
    Arith(Arith, Box<B>, Box<B>),
    Cmp(&'static str, Box<B>, Box<B>),
    And(Box<B>, Box<B>),
    Or(Box<B>, Box<B>),
    IsNull(Box<B>, bool),
    InList(Box<B>, Vec<B>, bool),
    Between(Box<B>, Box<B>, Box<B>, bool),
    Like(Box<B>, Box<B>, bool),
    Func(&'static str, Vec<B>),
    Case(Option<Box<B>>, Vec<(B, B)>, Option<Box<B>>),
    Cast(Box<B>, Type),
    Sub(Box<Plan>),
    InSub(Box<B>, Box<Plan>, bool),
    Exists(Box<Plan>, bool),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AggSpec {
    pub f: AggF,
    pub arg: Option<B>,
    pub distinct: bool,
    /// GROUP_CONCAT only: the order of its values (descending if true) and what goes between them.
    pub order: Vec<(B, bool)>,
    pub sep: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OrderKey {
    /// An output column.
    Out(usize),
    /// A value computed only for sorting.
    Extra(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Plan {
    /// Numbers plans within a statement, for remembering subquery results.
    pub id: usize,
    pub body: Body,
    pub order: Vec<(OrderKey, bool)>,
    pub limit: Option<u64>,
    pub offset: u64,
    /// In a plan kept for a shape: which of the statement's values LIMIT and
    /// OFFSET are, until `fill` puts them in.
    pub limit_params: (Option<usize>, Option<usize>),
    pub columns: Vec<OutCol>,
    /// Outer columns the plan reads: (levels up from the plan's own level, place).
    pub outer: Vec<(usize, usize)>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Body {
    Select(Box<SelPlan>),
    /// The two sides, whether to keep repeats, and digits to widen each column to.
    Union(Box<Body>, Box<Body>, bool, Vec<Option<u8>>),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SelPlan {
    pub source: Option<Source>,
    pub filter: Option<B>,
    pub group: Option<GroupPlan>,
    pub having: Option<B>,
    pub items: Vec<B>,
    pub extras: Vec<B>,
    pub distinct: bool,
    /// ROW_NUMBER, RANK and DENSE_RANK: worked out after HAVING, before
    /// DISTINCT and ORDER BY. Window j's value goes at the row's end, j from
    /// the last place, and `_win(j)` reads it.
    pub windows: Vec<WinSpec>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WinSpec {
    pub f: String,
    pub partition: Vec<B>,
    pub order: Vec<(B, bool)>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GroupPlan {
    pub keys: Vec<B>,
    pub width: usize,
    pub aggs: Vec<AggSpec>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Source {
    Scan(Box<Scan>),
    Derived { plan: Box<Plan>, alias: String },
    Join { kind: JoinKind, left: Box<Source>, right: Box<Source>, on: Option<B>, start: usize, mid: usize, end: usize, method: Method },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Method {
    Nested,
    /// The right side is a LATERAL query: run it for each left row.
    Lateral,
    /// Build a table of the right rows by these values; look up each left row's.
    Hash { left: Vec<B>, right: Vec<B> },
    /// For each left row, find the right rows through the right table's id,
    /// owner or an index, by a value from the left row.
    Lookup { left: B, via: Via },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Via {
    Id,
    /// The owner this many levels from the top.
    Owner(usize),
    Index(String),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Scan {
    pub table: String,
    pub alias: String,
    pub tag: u32,
    /// These two, `need` and `slots` hold no value of the statement's, so the
    /// copies made of a kept plan share them.
    pub srcs: Arc<Vec<Src>>,
    pub types: Arc<Vec<Type>>,
    /// Place of the first column in the level's row.
    pub offset: usize,
    /// Where the scan's rows can be missing (the right of a LEFT JOIN).
    pub nullable: bool,
    /// Conditions on this table alone, by the table's own column places.
    pub filters: Vec<B>,
    pub access: Access,
    /// For each of `srcs`, whether the query reads it. A column it doesn't
    /// read is given as NULL and never copied. None: every column is read.
    pub need: Option<Arc<Vec<bool>>>,
    /// With `need`: for each stored value of a row, whether the query reads it.
    pub slots: Option<Arc<Vec<bool>>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Access {
    All,
    Id(B),
    Ids(Vec<B>),
    /// The rows owned, directly or further down, by one row of the owner
    /// this many levels from the top.
    Owner(usize, B),
    /// Equal values for the first columns of an index, then perhaps a range on the next.
    Index { name: String, eq: Vec<B>, lo: Option<B>, hi: Option<B> },
    /// Spans of values, both ends in (None: open), of an index's first column,
    /// or of the id: `id BETWEEN`, `k IN (...)`, `k < 5 OR k BETWEEN 7 AND 9`.
    Spans { index: Option<String>, spans: Vec<Span> },
}

type Span = (Option<B>, Option<B>);

/// What an access found: ids to fetch, or the rows themselves when finding
/// them meant walking past them anyway.
enum Cand<'a> {
    Ids(Vec<u64>),
    Rows(Vec<(Cow<'a, Key>, Cow<'a, Row>)>),
    /// The rows with ids from the first to the last, both in, of a table
    /// whose rows lie in id order with nothing between them. The last: how many.
    Run(u64, u64, usize),
    /// Ids, each with the scan's own values, read from an index that holds
    /// all the query reads: no row is looked up.
    /// With true, each is known to pass every condition of the scan.
    Read(Vec<(u64, Vec<Value>)>, bool),
}

impl Cand<'_> {
    fn len(&self) -> usize {
        match self {
            Cand::Ids(v) => v.len(),
            Cand::Rows(v) => v.len(),
            Cand::Run(_, _, n) => *n,
            Cand::Read(v, _) => v.len(),
        }
    }
}

// ---- Binding -------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Col {
    qual: String,
    name: String,
    ty: Option<Type>,
    inst: usize,
    is_id: bool,
    /// The stored table's tag, and whether the column is NOT NULL (None and false through a query in FROM).
    tag: Option<u32>,
    not_null: bool,
    /// Its place among its table's columns in `*`.
    rank: usize,
    /// The name as declared, or as the query in FROM wrote it, if not all in lower case.
    shown: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// Expressions over the rows FROM gives: WHERE, ON, GROUP BY, inside aggregates.
    Source,
    /// Expressions over groups: the SELECT list, HAVING, ORDER BY.
    Post,
}

struct Group {
    keys: Vec<B>,
    width: usize,
    /// Columns with one value per group: grouped on, or fixed by those.
    det: BTreeSet<usize>,
    aggs: Vec<AggSpec>,
}

impl Group {
    /// A GROUP BY value written twice binds to its first place.
    fn first_place(&self, k: usize) -> usize {
        self.keys.iter().position(|x| *x == self.keys[k]).unwrap_or(k)
    }
}

struct Level {
    cols: Vec<Col>,
    group: Option<Group>,
    mode: Mode,
    refs: BTreeSet<(usize, usize)>,
    aggs_allowed: bool,
    /// Window functions may be used (the SELECT list and ORDER BY), and those found.
    wins_allowed: bool,
    wins: Vec<WinSpec>,
    /// What the queries in FROM say fixes what among their columns.
    fds: Vec<Fd>,
    /// The columns some expression reads, here or in a query inside this one.
    used: BTreeSet<usize>,
}

/// Tell each table read in a SELECT's FROM which of its columns the SELECT reads.
fn mark_needed(s: &mut Source, used: &BTreeSet<usize>) {
    match s {
        Source::Scan(sc) => {
            let need: Vec<bool> = (0..sc.srcs.len()).map(|k| used.contains(&(sc.offset + k))).collect();
            let mut slots = Vec::new();
            for (s, on) in sc.srcs.iter().zip(&need) {
                if let (true, Src::Link(i) | Src::Col(i)) = (*on, s) {
                    if slots.len() <= *i {
                        slots.resize(*i + 1, false);
                    }
                    slots[*i] = true;
                }
            }
            sc.need = Some(Arc::new(need));
            sc.slots = Some(Arc::new(slots));
        }
        Source::Join { left, right, .. } => {
            mark_needed(left, used);
            mark_needed(right, used);
        }
        Source::Derived { .. } => {}
    }
}

/// A functional dependence: the columns `lhs` fix the columns `rhs`.
#[derive(Clone, Debug)]
struct Fd {
    lhs: Vec<usize>,
    rhs: Vec<usize>,
}

struct Binder<'a> {
    st: &'a State,
    levels: Vec<Level>,
    next_inst: usize,
    next_plan: usize,
    /// Set by each SELECT planned: what fixes what among its output columns.
    out_fds: Vec<Fd>,
    /// Planning a statement's shape: the type of each value it comes with.
    /// A placeholder past these has no value.
    ptypes: Vec<Option<Type>>,
}

pub(crate) const FUNCS: &[(&str, usize, usize)] = &[
    ("coalesce", 1, 255),
    ("ifnull", 2, 2),
    ("nullif", 2, 2),
    ("if", 3, 3),
    ("concat", 1, 255),
    ("concat_ws", 2, 255),
    ("lower", 1, 1),
    ("upper", 1, 1),
    ("length", 1, 1),
    ("char_length", 1, 1),
    ("substring", 2, 3),
    ("trim", 1, 2),
    ("ltrim", 1, 2),
    ("rtrim", 1, 2),
    ("replace", 3, 3),
    ("left", 2, 2),
    ("right", 2, 2),
    ("lpad", 3, 3),
    ("rpad", 3, 3),
    ("repeat", 2, 2),
    ("reverse", 1, 1),
    ("instr", 2, 2),
    ("locate", 2, 3),
    ("abs", 1, 1),
    ("sign", 1, 1),
    ("ceil", 1, 1),
    ("floor", 1, 1),
    ("round", 1, 2),
    ("truncate", 2, 2),
    ("mod", 2, 2),
    ("div", 2, 2),
    ("power", 2, 2),
    ("sqrt", 1, 1),
    ("greatest", 2, 255),
    ("least", 2, 255),
    ("year", 1, 1),
    ("quarter", 1, 1),
    ("month", 1, 1),
    ("day", 1, 1),
    ("hour", 1, 1),
    ("minute", 1, 1),
    ("second", 1, 1),
    ("microsecond", 1, 1),
    ("dayofweek", 1, 1),
    ("dayofyear", 1, 1),
    ("date", 1, 1),
    ("datediff", 2, 2),
    ("date_add", 3, 3),
    ("now", 0, 1),
    ("curdate", 0, 0),
    ("timestampdiff", 3, 3),
    ("rand", 0, 1),
    ("uuid", 0, 0),
    // @v := value inside a statement, and @v read in such a statement.
    ("_setvar", 2, 2),
    ("_getvar", 1, 1),
    ("database", 0, 0),
    ("json_array", 0, usize::MAX),
    ("json_object", 0, usize::MAX),
    ("json_extract", 2, usize::MAX),
    ("json_unquote", 1, 1),
    ("json_quote", 1, 1),
    ("json_valid", 1, 1),
    ("json_type", 1, 1),
    ("json_length", 1, 2),
    ("json_keys", 1, 2),
    ("json_contains", 2, 3),
    ("json_contains_path", 3, usize::MAX),
    ("json_set", 3, usize::MAX),
    ("json_insert", 3, usize::MAX),
    ("json_replace", 3, usize::MAX),
    ("json_remove", 2, usize::MAX),
    ("json_merge_patch", 2, usize::MAX),
];

thread_local! {
    /// @variables a running statement assigns (`@v := value`), by name with
    /// the @. Whoever runs the statement puts their values here before it
    /// and takes them back after.
    pub static LIVE_VARS: std::cell::RefCell<std::collections::HashMap<String, Value>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Other names MySQL gives the same functions.
fn canonical(name: &str) -> &str {
    match name {
        "lcase" => "lower",
        "ucase" => "upper",
        "octet_length" => "length",
        "character_length" => "char_length",
        "ceiling" => "ceil",
        "pow" => "power",
        "dayofmonth" => "day",
        "current_timestamp" | "localtimestamp" | "localtime" | "sysdate" | "utc_timestamp" => "now",
        "current_date" => "curdate",
        "schema" => "database",
        "substr" | "mid" => "substring",
        other => other,
    }
}

/// Whether an expression holds an aggregate outside any subquery.
fn has_agg(e: &Expr) -> bool {
    let mut found = false;
    let _ = map_expr(e, &mut |x: &Expr| {
        match x {
            Expr::Agg { .. } => found = true,
            Expr::Sub(_) | Expr::Exists(..) => return Ok(Some(x.clone())),
            _ => {}
        }
        Ok(None)
    });
    found
}

fn has_sub(e: &Expr) -> bool {
    let mut found = false;
    let _ = map_expr(e, &mut |x: &Expr| {
        if matches!(x, Expr::Sub(_) | Expr::Exists(..) | Expr::InSub(..)) {
            found = true;
        }
        Ok(None)
    });
    found
}

fn b_has_sub(b: &B) -> bool {
    let mut found = false;
    walk(b, &mut |x| {
        if matches!(x, B::Sub(_) | B::InSub(..) | B::Exists(..)) {
            found = true;
        }
    });
    found
}

/// Visit every part of a bound expression, not going into subqueries.
fn walk(b: &B, f: &mut dyn FnMut(&B)) {
    f(b);
    match b {
        B::Lit(_) | B::Param(_) | B::Col(..) | B::Sub(_) | B::Exists(..) => {}
        B::Rep(a) | B::Neg(a) | B::Not(a) | B::IsNull(a, _) | B::Cast(a, _) | B::InSub(a, _, _) => walk(a, f),
        B::Arith(_, a, c) | B::Cmp(_, a, c) | B::And(a, c) | B::Or(a, c) | B::Like(a, c, _) => {
            walk(a, f);
            walk(c, f);
        }
        B::Between(a, c, d, _) => {
            walk(a, f);
            walk(c, f);
            walk(d, f);
        }
        B::InList(a, l, _) => {
            walk(a, f);
            l.iter().for_each(|x| walk(x, f));
        }
        B::Func(_, l) => l.iter().for_each(|x| walk(x, f)),
        B::Case(o, w, e) => {
            if let Some(o) = o {
                walk(o, f);
            }
            for (c, v) in w {
                walk(c, f);
                walk(v, f);
            }
            if let Some(e) = e {
                walk(e, f);
            }
        }
    }
}

/// The current level's columns an expression reads.
fn local_refs(b: &B) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    walk(b, &mut |x| {
        if let B::Col(0, i) = x {
            out.insert(*i);
        }
    });
    out
}

/// Move the current level's column places down by `by`, for an expression
/// that will run on part of the row. Holds no subqueries (checked by callers).
fn shift(b: &B, by: usize) -> B {
    fn go(b: &B, by: usize) -> B {
        let bx = |x: &B| Box::new(go(x, by));
        match b {
            B::Col(0, i) => B::Col(0, i - by),
            B::Lit(_) | B::Param(_) | B::Col(..) | B::Sub(_) | B::Exists(..) | B::InSub(..) => b.clone(),
            B::Rep(a) => B::Rep(bx(a)),
            B::Neg(a) => B::Neg(bx(a)),
            B::Not(a) => B::Not(bx(a)),
            B::IsNull(a, n) => B::IsNull(bx(a), *n),
            B::Cast(a, t) => B::Cast(bx(a), t.clone()),
            B::Arith(o, a, c) => B::Arith(*o, bx(a), bx(c)),
            B::Cmp(o, a, c) => B::Cmp(o, bx(a), bx(c)),
            B::And(a, c) => B::And(bx(a), bx(c)),
            B::Or(a, c) => B::Or(bx(a), bx(c)),
            B::Like(a, c, n) => B::Like(bx(a), bx(c), *n),
            B::Between(a, c, d, n) => B::Between(bx(a), bx(c), bx(d), *n),
            B::InList(a, l, n) => B::InList(bx(a), l.iter().map(|x| go(x, by)).collect(), *n),
            B::Func(f, l) => B::Func(f, l.iter().map(|x| go(x, by)).collect()),
            B::Case(o, w, e) => B::Case(
                o.as_ref().map(|x| bx(x)),
                w.iter().map(|(c, v)| (go(c, by), go(v, by))).collect(),
                e.as_ref().map(|x| bx(x)),
            ),
        }
    }
    go(b, by)
}

fn args_of(b: &B) -> &[B] {
    match b {
        B::Func(_, a) => a,
        _ => &[],
    }
}

/// The digits after the point MySQL gives a result chosen from several
/// exact numbers (COALESCE, CASE, UNION and the like): the most any of them
/// has. None when any isn't a known exact number, or none has a fraction.
fn common_scale(types: &[Option<Type>]) -> Option<u8> {
    match merge_types(types)? {
        Type::Decimal { s, .. } if s > 0 => Some(s),
        _ => None,
    }
}

/// One type for values chosen from several (None for NULL), as MySQL
/// aggregates them: whole numbers and decimals make a decimal with the most
/// digits after the point; dates and timestamps a timestamp.
fn merge_types(types: &[Option<Type>]) -> Option<Type> {
    let known: Vec<&Type> = types.iter().flatten().collect();
    let first = *known.first()?;
    let all = |f: fn(&Type) -> bool| known.iter().all(|t| f(t));
    if all(|t| matches!(t, Type::Int { .. })) {
        return Some(if known.iter().all(|t| *t == first) { first.clone() } else { Type::Int { bits: 64, unsigned: false } });
    }
    if all(|t| matches!(t, Type::Int { .. } | Type::Decimal { .. })) {
        let s = known.iter().map(|t| if let Type::Decimal { s, .. } = t { *s } else { 0 }).max().unwrap();
        return Some(Type::Decimal { p: MAX_PRECISION, s });
    }
    if all(|t| matches!(t, Type::Int { .. } | Type::Decimal { .. } | Type::Double)) {
        return Some(Type::Double);
    }
    if all(|t| *t == Type::Json) {
        return Some(Type::Json);
    }
    if known.len() > 1 && all(|t| matches!(t, Type::Enum(_))) && known.iter().all(|t| *t == first) {
        return Some(first.clone());
    }
    if all(|t| matches!(t, Type::Text { .. } | Type::Enum(_))) {
        return Some(Type::Text { max: None });
    }
    if all(|t| matches!(t, Type::Date)) {
        return Some(Type::Date);
    }
    if all(|t| matches!(t, Type::Date | Type::Timestamp)) {
        return Some(Type::Timestamp);
    }
    if all(|t| matches!(t, Type::Bool)) {
        return Some(Type::Bool);
    }
    None
}


/// A value with at least `s` digits after the point, exactly.
fn widen(v: Value, s: u8) -> Value {
    match v {
        Value::Int(n) => rescale_up(n as i128, 0, s).map(|x| Value::Dec { v: x, s }).unwrap_or(Value::Int(n)),
        Value::Dec { v: x, s: sx } if sx < s => rescale_up(x, sx, s).map(|y| Value::Dec { v: y, s }).unwrap_or(Value::Dec { v: x, s: sx }),
        other => other,
    }
}

fn conjuncts(b: &B) -> Vec<&B> {
    match b {
        B::And(a, c) => {
            let mut v = conjuncts(a);
            v.extend(conjuncts(c));
            v
        }
        other => vec![other],
    }
}

/// What fixes what among the level's columns, as MySQL 9.5 works it out
/// (ONLY_FULL_GROUP_BY):
/// - a table's id, or a unique index whose columns are all NOT NULL, fixes
///   every column of that table;
/// - `a = b` in WHERE or an inner join's ON: each fixes the other, and
///   `a = constant` fixes a;
/// - in a LEFT JOIN, ON's `inner = kept column or constant` fixes the inner
///   column only given every kept-side column ON reads (whether a kept row
///   finds a match, or gets NULLs, rests on all of them), and the same holds
///   for the equalities of inner joins inside the side NULLs may fill;
/// - what a query in FROM says (`Level::fds`).
/// `a IN (x)` with one value is `a = x`, and so are `NOT (a <> x)` and
/// `NOT (a NOT IN (x))`, as MySQL reads them.
fn as_equality(x: &B) -> Option<(&B, &B)> {
    match x {
        B::Cmp("=", a, b) => Some((a, b)),
        B::InList(a, l, false) if l.len() == 1 => Some((a, &l[0])),
        B::Not(y) => match y.as_ref() {
            B::Cmp("<>", a, b) => Some((a, b)),
            B::InList(a, l, true) if l.len() == 1 => Some((a, &l[0])),
            _ => None,
        },
        _ => None,
    }
}

/// Whether WHERE can't be true when every column in [lo, hi) is NULL, as
/// for the rows a LEFT JOIN fills with NULLs. Then that LEFT JOIN gives no
/// such rows and works as an inner join, as MySQL treats it. A comparison,
/// LIKE, BETWEEN, IN, IS NOT NULL or NOT (.. IS NULL) that reads such a column, with no
/// function, CASE, IS NULL, OR or NOT on the way, can't be true; an AND is
/// rejected if either side is, an OR only if both are.
fn rejects_side(filter: Option<&B>, lo: usize, hi: usize) -> bool {
    fn hit(x: &B, lo: usize, hi: usize) -> bool {
        let mut plain = true;
        walk(x, &mut |y| {
            if !std::ptr::eq(x, y) && matches!(y, B::Func(..) | B::Case(..) | B::IsNull(..) | B::Or(..) | B::Not(..) | B::Exists(..)) {
                plain = false;
            }
        });
        plain && local_refs(x).iter().any(|i| *i >= lo && *i < hi)
    }
    fn go(x: &B, lo: usize, hi: usize) -> bool {
        match x {
            B::And(a, b) => go(a, lo, hi) || go(b, lo, hi),
            B::Or(a, b) => go(a, lo, hi) && go(b, lo, hi),
            B::Not(y) if matches!(y.as_ref(), B::Cmp(..) | B::Like(..) | B::Between(..) | B::InList(..) | B::IsNull(_, false)) => hit(y, lo, hi),
            // NOT IN over a subquery doesn't count, as in MySQL.
            B::IsNull(_, true) | B::Cmp(..) | B::Like(..) | B::Between(..) | B::InList(..) | B::InSub(_, _, false) => hit(x, lo, hi),
            _ => false,
        }
    }
    filter.is_some_and(|f| go(f, lo, hi))
}

fn build_fds(st: &State, cols: &[Col], src: Option<&Source>, filter: Option<&B>, extra: &[Fd]) -> Vec<Fd> {
    let mut out: Vec<Fd> = extra.to_vec();

    // Columns never NULL in a row where their table's row is there (not
    // filled with NULLs by a LEFT JOIN): NOT NULL ones, and those `=` needs
    // true in WHERE, an inner join's ON, or for the inner side of a LEFT
    // JOIN, its ON. A unique index on such columns is a key, as in MySQL.
    let mut nn: BTreeSet<usize> = (0..cols.len()).filter(|i| cols[*i].not_null).collect();
    fn eq_cols(c: &B, keep: &dyn Fn(usize) -> bool, nn: &mut BTreeSet<usize>) {
        for x in conjuncts(c) {
            if let Some((a, b)) = as_equality(x) {
                for side in [a, b] {
                    if let B::Col(0, i) = side {
                        if keep(*i) {
                            nn.insert(*i);
                        }
                    }
                }
            }
        }
    }
    fn nn_src(s: &Source, nn: &mut BTreeSet<usize>, filter: Option<&B>) {
        if let Source::Join { kind, left, right, on, mid, end, .. } = s {
            nn_src(left, nn, filter);
            nn_src(right, nn, filter);
            if let Some(c) = on {
                let (mid, end) = (*mid, *end);
                if *kind == JoinKind::Left && !rejects_side(filter, mid, end) {
                    eq_cols(c, &|i| i >= mid && i < end, nn);
                } else {
                    eq_cols(c, &|_| true, nn);
                }
            }
        }
    }
    if let Some(s) = src {
        nn_src(s, &mut nn, filter);
    }
    if let Some(f) = filter {
        eq_cols(f, &|_| true, &mut nn);
    }
    let insts: BTreeSet<(usize, u32)> = cols.iter().filter_map(|c| c.tag.map(|t| (c.inst, t))).collect();
    for (inst, tag) in insts {
        let all: Vec<usize> = (0..cols.len()).filter(|i| cols[*i].inst == inst).collect();
        let at = |n: &str| all.iter().copied().find(|i| cols[*i].name == n);
        for &i in &all {
            if cols[i].is_id {
                out.push(Fd { lhs: vec![i], rhs: all.clone() });
            }
        }
        for ix in st.indexes.get(&tag).into_iter().flatten().filter(|ix| ix.unique) {
            let lhs: Option<Vec<usize>> = ix.cols.iter().map(|n| at(n).filter(|i| nn.contains(i))).collect();
            if let Some(lhs) = lhs {
                out.push(Fd { lhs, rhs: all.clone() });
            }
        }
    }
    // Equalities of a condition every row meets, given the columns `given`.
    fn eqs(c: &B, given: &[usize], out: &mut Vec<Fd>) {
        for x in conjuncts(c) {
            let Some((a, b)) = as_equality(x) else { continue };
            match (a, b) {
                (B::Col(0, i), B::Col(0, j)) => {
                    out.push(Fd { lhs: [given, &[*i]].concat(), rhs: vec![*j] });
                    out.push(Fd { lhs: [given, &[*j]].concat(), rhs: vec![*i] });
                }
                (B::Col(0, i), k) | (k, B::Col(0, i)) if is_const(k) => out.push(Fd { lhs: given.to_vec(), rhs: vec![*i] }),
                _ => {}
            }
        }
    }
    fn walk_src(s: &Source, given: &[usize], out: &mut Vec<Fd>, filter: Option<&B>) {
        let Source::Join { kind, left, right, on, start, mid, end, .. } = s else { return };
        walk_src(left, given, out, filter);
        if *kind != JoinKind::Left || rejects_side(filter, *mid, *end) {
            walk_src(right, given, out, filter);
            if let Some(c) = on {
                eqs(c, given, out);
            }
            return;
        }
        let Some(c) = on else { return };
        if b_has_sub(c) {
            return;
        }
        // When ON can't be true with its kept-side columns NULL (it has
        // `x = kept column`), a row NULLs fill from further out looks the
        // same as one this ON fails, so what is given further out isn't needed.
        let kept = |i: usize| i >= *start && i < *mid;
        let rejects_null = conjuncts(c).iter().any(|x| matches!(x, B::Cmp("=", a, b) if matches!(a.as_ref(), B::Col(0, i) if kept(*i)) || matches!(b.as_ref(), B::Col(0, i) if kept(*i))));
        let mut g: BTreeSet<usize> = if rejects_null { BTreeSet::new() } else { given.iter().copied().collect() };
        g.extend(local_refs(c).into_iter().filter(|i| kept(*i)));
        let g: Vec<usize> = g.into_iter().collect();
        walk_src(right, &g, out, filter);
        let inner = |i: usize| i >= *mid && i < *end;
        for x in conjuncts(c) {
            let Some((a, b)) = as_equality(x) else { continue };
            match (a, b) {
                (B::Col(0, i), B::Col(0, j)) if inner(*i) && !inner(*j) => out.push(Fd { lhs: g.clone(), rhs: vec![*i] }),
                (B::Col(0, j), B::Col(0, i)) if inner(*i) && !inner(*j) => out.push(Fd { lhs: g.clone(), rhs: vec![*i] }),
                (B::Col(0, i), k) | (k, B::Col(0, i)) if inner(*i) && is_const(k) => out.push(Fd { lhs: g.clone(), rhs: vec![*i] }),
                _ => {}
            }
        }
    }
    if let Some(s) = src {
        walk_src(s, &[], &mut out, filter);
    }
    if let Some(f) = filter {
        eqs(f, &[], &mut out);
    }
    out
}

/// The columns `start` fixes, through `fds`.
fn closure(start: BTreeSet<usize>, fds: &[Fd]) -> BTreeSet<usize> {
    let mut det = start;
    loop {
        let before = det.len();
        for fd in fds {
            if fd.lhs.iter().all(|i| det.contains(i)) {
                det.extend(fd.rhs.iter().copied());
            }
        }
        if det.len() == before {
            return det;
        }
    }
}

/// A value that may differ between two rows with the same columns: RAND,
/// UUID, a window function, or a subquery.
fn unsteady(b: &B) -> bool {
    let mut found = false;
    walk(b, &mut |x| {
        if matches!(x, B::Sub(_) | B::InSub(..) | B::Exists(..) | B::Func("rand" | "uuid" | "_win" | "now" | "_setvar" | "_getvar", _)) {
            found = true;
        }
    });
    found
}

/// The columns of the tables beside it that a query in FROM reads (LATERAL),
/// by their places in the row of the level FROM belongs to.
fn reads_beside(p: &Plan) -> impl Iterator<Item = usize> + '_ {
    p.outer.iter().filter(|(d, _)| *d == 1).map(|(_, i)| *i)
}

/// A value that stays the same for the whole of one run of the level: no
/// column of the level, no subquery.
/// The type a value written in a statement has.
fn lit_type(v: &Value) -> Option<Type> {
    match v {
        Value::Int(_) => Some(Type::Int { bits: 64, unsigned: false }),
        Value::Dec { s, .. } => Some(Type::Decimal { p: MAX_PRECISION, s: *s }),
        Value::Double(_) => Some(Type::Double),
        Value::Text(_) => Some(Type::Text { max: None }),
        Value::Bool(_) => Some(Type::Bool),
        Value::Date(_) => Some(Type::Date),
        Value::Ts(_) => Some(Type::Timestamp),
        Value::Json(_) => Some(Type::Json),
        Value::Null => None,
    }
}

fn is_const(b: &B) -> bool {
    let mut live = false;
    walk(b, &mut |x| live |= matches!(x, B::Func("_setvar" | "_getvar", _)));
    !live && local_refs(b).is_empty() && !b_has_sub(b) && !matches!(b, B::Rep(_))
}

/// The kinds of value an equality can find through a hash table, where
/// equal by `compare` is the same as equal hash keys.
fn hash_class(t: &Type) -> u8 {
    match t {
        Type::Int { .. } | Type::Decimal { .. } => 1,
        Type::Text { .. } | Type::Enum(_) => 2,
        Type::Date | Type::Timestamp => 3,
        Type::Bool => 4,
        Type::Double => 5,
        Type::Json => 6,
    }
}

impl<'a> Binder<'a> {
    fn top(&mut self) -> &mut Level {
        self.levels.last_mut().unwrap()
    }

    fn push_level(&mut self) {
        self.levels.push(Level { cols: Vec::new(), group: None, mode: Mode::Source, refs: BTreeSet::new(), aggs_allowed: false, wins_allowed: false, wins: Vec::new(), fds: Vec::new(), used: BTreeSet::new() });
    }

    /// Where a column is, as a bound expression.
    fn resolve(&mut self, qual: Option<&str>, name: &str) -> R<B> {
        let t = self.levels.len() - 1;
        for l in (0..=t).rev() {
            let found: Vec<usize> = self.levels[l]
                .cols
                .iter()
                .enumerate()
                .filter(|(_, c)| c.name == name && qual.is_none_or(|q| c.qual == q))
                .map(|(i, _)| i)
                .collect();
            if found.len() > 1 {
                return refuse(format!("column {name} is in more than one table here: write which, as table.{name}"));
            }
            let Some(&i) = found.first() else { continue };
            self.levels[l].used.insert(i);
            let level = &self.levels[l];
            let place = match (&level.group, level.mode) {
                (Some(g), Mode::Post) => {
                    if let Some(k) = g.keys.iter().position(|k| *k == B::Col(0, i)) {
                        k
                    } else if g.det.contains(&i) {
                        g.keys.len() + i
                    } else {
                        let shown = qual.map(|q| format!("{q}.{name}")).unwrap_or(name.to_string());
                        return refuse(format!("{shown} isn't in GROUP BY: group by it, or use it inside an aggregate such as MIN({shown}) or ANY_VALUE({shown})"));
                    }
                }
                _ => i,
            };
            for k in l + 1..=t {
                self.levels[k].refs.insert((k - l, place));
            }
            return Ok(B::Col(t - l, place));
        }
        match qual {
            Some(q) => refuse(format!("there's no column {q}.{name} here")),
            None => refuse(format!("there's no column {name} here")),
        }
    }

    fn grouped_post(&self) -> bool {
        let l = self.levels.last().unwrap();
        l.group.is_some() && l.mode == Mode::Post
    }

    fn with_mode<T>(&mut self, m: Mode, f: impl FnOnce(&mut Self) -> R<T>) -> R<T> {
        let before = self.top().mode;
        self.top().mode = m;
        let out = f(self);
        self.top().mode = before;
        out
    }

    fn bind(&mut self, e: &Expr) -> R<B> {
        // Over groups, an expression the same as a GROUP BY expression is that key.
        if self.grouped_post() && !matches!(e, Expr::Lit(_) | Expr::Agg { .. } | Expr::Param(_)) && !has_agg(e) && !has_sub(e) {
            if let Ok(b) = self.with_mode(Mode::Source, |s| s.bind_inner(e)) {
                let g = self.levels.last().unwrap().group.as_ref().unwrap();
                if let Some(k) = g.keys.iter().position(|k| *k == b) {
                    return Ok(B::Col(0, k));
                }
            }
        }
        self.bind_inner(e)
    }

    fn bx(&mut self, e: &Expr) -> R<Box<B>> {
        self.bind(e).map(Box::new)
    }

    fn bind_inner(&mut self, e: &Expr) -> R<B> {
        Ok(match e {
            Expr::Lit(v) => B::Lit(v.clone()),
            // Only in VALUES, where the insert takes it as a value not given.
            Expr::Default => B::Lit(Value::Null),
            Expr::Param(i) if *i < self.ptypes.len() => B::Param(*i),
            Expr::Param(i) => return refuse(format!("placeholder {} has no value", i + 1)),
            Expr::Col(q, n) => self.resolve(q.as_deref(), n)?,
            Expr::Neg(x) => match self.bind(x)? {
                // -1 is a number, not an expression, so ROUND(x, -1) knows its digits.
                B::Lit(Value::Int(n)) if n != i64::MIN => B::Lit(Value::Int(-n)),
                B::Lit(Value::Dec { v, s }) => B::Lit(Value::Dec { v: -v, s }),
                other => B::Neg(Box::new(self.widened(other))),
            },
            Expr::Not(x) => B::Not(self.bx(x)?),
            Expr::Arith(op, a, b) => {
                let (a, b) = (self.bind(a)?, self.bind(b)?);
                B::Arith(*op, Box::new(self.widened(a)), Box::new(self.widened(b)))
            }
            Expr::Cmp(op, a, b) => B::Cmp(op, self.bx(a)?, self.bx(b)?),
            Expr::And(a, b) => B::And(self.bx(a)?, self.bx(b)?),
            Expr::Or(a, b) => B::Or(self.bx(a)?, self.bx(b)?),
            Expr::IsNull(x, n) => B::IsNull(self.bx(x)?, *n),
            Expr::InList(x, l, n) => {
                let x = self.bx(x)?;
                B::InList(x, l.iter().map(|y| self.bind(y)).collect::<R<_>>()?, *n)
            }
            Expr::Between(x, lo, hi, n) => B::Between(self.bx(x)?, self.bx(lo)?, self.bx(hi)?, *n),
            Expr::Like(x, p, n) => B::Like(self.bx(x)?, self.bx(p)?, *n),
            Expr::Case { operand, whens, els } => {
                let o = match operand {
                    Some(x) => Some(self.bx(x)?),
                    None => None,
                };
                let mut w = Vec::new();
                for (c, v) in whens {
                    w.push((self.bind(c)?, self.bind(v)?));
                }
                let e = match els {
                    Some(x) => Some(self.bx(x)?),
                    None => None,
                };
                // As in MySQL, a CASE gives the chosen value as it is; what
                // computes with it uses the digits of CASE's type (`widened`).
                B::Case(o, w, e)
            }
            Expr::Cast(x, Type::Json) => {
                let b = self.bind(x)?;
                // true is true in JSON; a BOOLEAN column is 1 or 0.
                let bool_col = self.type_of(&b, self.levels.last().unwrap().mode) == Some(Type::Bool);
                B::Cast(Box::new(if bool_col { self.json_arg(b) } else { b }), Type::Json)
            }
            Expr::Cast(x, t) => B::Cast(self.bx(x)?, t.clone()),
            Expr::Agg { f, arg, distinct } => {
                let lvl = self.levels.last().unwrap();
                if !lvl.aggs_allowed {
                    return refuse(format!("{}() can't be used here: aggregates go in the SELECT list, HAVING or ORDER BY", f.name()));
                }
                if lvl.mode == Mode::Source {
                    return refuse(format!("{}() can't be inside another aggregate", f.name()));
                }
                let (mut order, mut sep) = (Vec::new(), String::new());
                let arg = match arg.as_deref() {
                    // GROUP_CONCAT: _gc(value, separator, key, desc, ...)
                    Some(Expr::Func(gc, parts)) if *f == AggF::GroupConcat && gc == "_gc" => {
                        if let Expr::Lit(Value::Text(t)) = &parts[1] {
                            sep = t.clone();
                        }
                        for pair in parts[2..].chunks(2) {
                            let k = self.with_mode(Mode::Source, |s| s.bind(&pair[0]))?;
                            let k = self.sort_key(k, Mode::Source);
                            order.push((k, matches!(pair[1], Expr::Lit(Value::Bool(true)))));
                        }
                        Some(self.with_mode(Mode::Source, |s| s.bind(&parts[0]))?)
                    }
                    Some(a) => Some(self.with_mode(Mode::Source, |s| {
                        let b = s.bind(a)?;
                        Ok(match f {
                            AggF::Count => b,
                            AggF::JsonArrayagg => s.json_arg(b),
                            _ => s.widened(b),
                        })
                    })?),
                    None => None,
                };
                let spec = AggSpec { f: *f, arg, distinct: *distinct, order, sep };
                let g = self.top().group.as_mut().unwrap();
                let j = match g.aggs.iter().position(|a| *a == spec) {
                    Some(j) => j,
                    None => {
                        g.aggs.push(spec);
                        g.aggs.len() - 1
                    }
                };
                B::Col(0, g.keys.len() + g.width + j)
            }
            Expr::Func(name, args) if name == "any_value" => {
                if args.len() != 1 {
                    return refuse("ANY_VALUE() takes one value");
                }
                if self.grouped_post() {
                    B::Rep(Box::new(self.with_mode(Mode::Source, |s| s.bind(&args[0]))?))
                } else {
                    self.bind(&args[0])?
                }
            }
            Expr::Func(name, args) if name == "_window" => {
                let lvl = self.levels.last().unwrap();
                let Expr::Lit(Value::Text(f)) = &args[0] else { unreachable!() };
                if !lvl.wins_allowed || lvl.mode != Mode::Post {
                    return refuse(format!("{}() goes in the SELECT list or ORDER BY", f.to_uppercase()));
                }
                let Expr::Lit(Value::Int(np)) = args[1] else { unreachable!() };
                let np = np as usize;
                self.top().wins_allowed = false; // none inside another
                let out = (|| -> R<WinSpec> {
                    let partition = args[2..2 + np].iter().map(|e| self.bind(e)).collect::<R<Vec<_>>>()?;
                    let mut order = Vec::new();
                    for pair in args[2 + np..].chunks(2) {
                        let k = self.bind(&pair[0])?;
                        order.push((self.sort_key(k, Mode::Post), matches!(pair[1], Expr::Lit(Value::Bool(true)))));
                    }
                    Ok(WinSpec { f: f.clone(), partition, order })
                })();
                self.top().wins_allowed = true;
                let spec = out?;
                let lvl = self.top();
                let j = match lvl.wins.iter().position(|w| *w == spec) {
                    Some(j) => j,
                    None => {
                        lvl.wins.push(spec);
                        lvl.wins.len() - 1
                    }
                };
                B::Func("_win", vec![B::Lit(Value::Int(j as i64))])
            }
            Expr::Func(name, args) => {
                let c = canonical(name);
                let Some(&(fname, lo, hi)) = FUNCS.iter().find(|(f, _, _)| *f == c) else {
                    return refuse(format!("{}() isn't a function this engine has yet", name.to_uppercase()));
                };
                if args.len() < lo || args.len() > hi {
                    let want = if lo == hi { format!("{lo}") } else if hi >= 255 { format!("at least {lo}") } else { format!("{lo} to {hi}") };
                    return refuse(format!("{}() takes {want} values, and was given {}", fname.to_uppercase(), args.len()));
                }
                let bound: Vec<B> = args.iter().map(|a| self.bind(a)).collect::<R<_>>()?;
                // COALESCE and IFNULL give the most digits after the point any
                // choice has, as MySQL does (IF and CASE don't).
                let mut bound = bound;
                if matches!(fname, "round" | "truncate" | "abs" | "ceil" | "floor" | "sign" | "mod" | "div") {
                    let n = if matches!(fname, "mod" | "div") { 2 } else { 1 };
                    for a in bound.iter_mut().take(n) {
                        *a = self.widened(std::mem::replace(a, B::Lit(Value::Null)));
                    }
                }
                // The arguments that go into the document, not the document or a path.
                let goes_in = |i: usize| match fname {
                    "json_array" => true,
                    "json_object" => i % 2 == 1,
                    "json_set" | "json_insert" | "json_replace" => i > 0 && i % 2 == 0,
                    _ => false,
                };
                bound = bound.into_iter().enumerate().map(|(i, b)| if goes_in(i) { self.json_arg(b) } else { b }).collect();
                let choices: &[B] = match fname {
                    "coalesce" | "ifnull" | "greatest" | "least" => &bound,
                    _ => &[],
                };
                let mode = self.levels.last().unwrap().mode;
                let tys: Option<Vec<Option<Type>>> = choices.iter().map(|v| if matches!(v, B::Lit(Value::Null)) { Some(None) } else { self.type_of(v, mode).map(Some) }).collect();
                // Text beside a number: COALESCE and IFNULL give text, as in
                // MySQL (IFNULL(name, 0) is '0', which a client reads as text).
                let mixed = matches!(fname, "coalesce" | "ifnull")
                    && tys.as_ref().is_some_and(|t| {
                        let known = || t.iter().flatten();
                        known().any(|x| matches!(x, Type::Text { .. } | Type::Enum(_))) && known().any(|x| matches!(x, Type::Int { .. } | Type::Decimal { .. } | Type::Double | Type::Bool))
                    });
                let sc = tys.and_then(|t| common_scale(&t));
                let b = B::Func(fname, bound);
                match sc {
                    _ if mixed => B::Func("_text", vec![b]),
                    Some(sc) => B::Func("_scale", vec![b, B::Lit(Value::Int(sc as i64))]),
                    None => b,
                }
            }
            Expr::Sub(q) => {
                let p = self.plan_query(q)?;
                if p.columns.len() != 1 {
                    return refuse(format!("a subquery used as a value must give one column, and this gives {}", p.columns.len()));
                }
                B::Sub(Box::new(p))
            }
            Expr::InSub(x, q, n) => {
                let x = self.bx(x)?;
                let p = self.plan_query(q)?;
                if p.columns.len() != 1 {
                    return refuse(format!("a subquery after IN must give one column, and this gives {}", p.columns.len()));
                }
                B::InSub(x, Box::new(p), *n)
            }
            Expr::Exists(q, n) => B::Exists(Box::new(self.plan_query(q)?), *n),
        })
    }

    /// An IF or CASE about to be computed with: MySQL computes with the
    /// digits of its type (the most any choice has), so `IF(c, price, 1) + 0`
    /// is 1.00, though the IF alone gives 1.
    fn widened(&self, b: B) -> B {
        if !matches!(&b, B::Case(..) | B::Func("if" | "nullif", _)) {
            return b;
        }
        match self.type_of(&b, self.levels.last().unwrap().mode) {
            Some(Type::Decimal { s, .. }) if s > 0 => B::Func("_scale", vec![b, B::Lit(Value::Int(s as i64))]),
            _ => b,
        }
    }

    /// A value about to go into JSON. A comparison goes in as true or false;
    /// a BOOLEAN column, a number in MySQL, as 1 or 0.
    fn json_arg(&self, b: B) -> B {
        let mode = self.levels.last().unwrap().mode;
        let truth = !matches!(b, B::Col(..) | B::Rep(_) | B::Sub(_)) && self.type_of(&b, mode) == Some(Type::Bool);
        B::Func("_json", vec![b, B::Lit(Value::Bool(truth))])
    }

    /// What a value is sorted by: an ENUM's place in its list, or itself.
    fn sort_key(&self, b: B, mode: Mode) -> B {
        match self.type_of(&b, mode) {
            Some(Type::Enum(l)) => B::Func("_enum", std::iter::once(b).chain(l.into_iter().map(|v| B::Lit(Value::Text(v)))).collect()),
            _ => b,
        }
    }

    // ---- Types of results ----

    /// The type of a bound expression in the current level, where it's known.
    fn type_of(&self, b: &B, mode: Mode) -> Option<Type> {
        let lvl = self.levels.last().unwrap();
        match b {
            B::Col(0, i) => match (&lvl.group, mode) {
                (Some(g), Mode::Post) => {
                    let (nk, w) = (g.keys.len(), g.width);
                    if *i < nk {
                        self.type_of(&g.keys[*i], Mode::Source)
                    } else if *i < nk + w {
                        lvl.cols[i - nk].ty.clone()
                    } else {
                        let a = &g.aggs[i - nk - w];
                        let at = a.arg.as_ref().and_then(|x| self.type_of(x, Mode::Source));
                        match a.f {
                            AggF::Count => Some(Type::Int { bits: 64, unsigned: false }),
                            AggF::GroupConcat => Some(Type::Text { max: None }),
                            AggF::JsonArrayagg | AggF::JsonObjectagg => Some(Type::Json),
                            AggF::Min | AggF::Max => at,
                            AggF::Sum => match at? {
                                Type::Int { .. } => Some(Type::Decimal { p: MAX_PRECISION, s: 0 }),
                                Type::Decimal { s, .. } => Some(Type::Decimal { p: MAX_PRECISION, s }),
                                Type::Double => Some(Type::Double),
                                _ => None,
                            },
                            AggF::Avg => match at? {
                                Type::Int { .. } => Some(Type::Decimal { p: MAX_PRECISION, s: DIV_EXTRA_SCALE }),
                                Type::Decimal { s, .. } => Some(Type::Decimal { p: MAX_PRECISION, s: (s + DIV_EXTRA_SCALE).min(MAX_PRECISION) }),
                                Type::Double => Some(Type::Double),
                                _ => None,
                            },
                        }
                    }
                }
                _ => lvl.cols.get(*i).and_then(|c| c.ty.clone()),
            },
            B::Rep(x) => self.type_of(x, Mode::Source),
            B::Neg(x) => self.type_of(x, mode).filter(|t| matches!(t, Type::Int { .. } | Type::Decimal { .. } | Type::Double)),
            B::Case(_, w, e) => {
                let tys: Vec<Option<Type>> = w
                    .iter()
                    .map(|(_, v)| v)
                    .chain(e.iter().map(|x| x.as_ref()))
                    .map(|x| if matches!(x, B::Lit(Value::Null)) { Some(None) } else { self.type_of(x, mode).map(Some) })
                    .collect::<Option<_>>()?;
                merge_types(&tys)
            }
            B::Lit(v) => lit_type(v),
            B::Param(i) => self.ptypes.get(*i).cloned().flatten(),
            B::Arith(op, a, c) => {
                let scale = |t: &Type| match t {
                    Type::Int { .. } => Some(0u8),
                    Type::Decimal { s, .. } => Some(*s),
                    _ => None,
                };
                let (x, y) = (self.type_of(a, mode)?, self.type_of(c, mode)?);
                let (sx, sy) = (scale(&x)?, scale(&y)?);
                let s = match op {
                    Arith::Mul => sx.checked_add(sy)?,
                    Arith::Div => return Some(Type::Decimal { p: MAX_PRECISION, s: (sx + DIV_EXTRA_SCALE).min(MAX_PRECISION) }),
                    _ => sx.max(sy),
                };
                if s == 0 && matches!((&x, &y), (Type::Int { .. }, Type::Int { .. })) {
                    Some(Type::Int { bits: 64, unsigned: false })
                } else {
                    Some(Type::Decimal { p: MAX_PRECISION, s })
                }
            }
            B::Cast(_, t) => Some(t.clone()),
            B::Cmp(..) | B::And(..) | B::Or(..) | B::Not(_) | B::IsNull(..) | B::InList(..) | B::Between(..) | B::Like(..) | B::InSub(..) | B::Exists(..) => Some(Type::Bool),
            B::Sub(p) => p.columns[0].ty.clone(),
            B::Func(f, _) => match *f {
                "year" | "quarter" | "month" | "day" | "hour" | "minute" | "second" | "microsecond" | "dayofweek" | "dayofyear" | "datediff" | "length" | "char_length" | "instr" | "locate" | "sign" | "timestampdiff" | "_win" => {
                    Some(Type::Int { bits: 64, unsigned: false })
                }
                "date" | "curdate" => Some(Type::Date),
                "now" => Some(Type::Timestamp),
                "rand" => Some(Type::Double),
                "uuid" => Some(Type::Text { max: Some(36) }),
                "database" => Some(Type::Text { max: Some(64) }),
                "lower" | "upper" | "concat" | "concat_ws" | "substring" | "trim" | "ltrim" | "rtrim" | "replace" | "left" | "right" | "lpad" | "rpad" | "repeat" | "reverse" | "json_unquote" | "json_quote" | "json_type" => {
                    Some(Type::Text { max: None })
                }
                "json_array" | "json_object" | "json_extract" | "json_set" | "json_insert" | "json_replace" | "json_remove" | "json_merge_patch" | "json_keys" | "_json" => Some(Type::Json),
                "json_valid" | "json_contains" | "json_contains_path" => Some(Type::Bool),
                "json_length" => Some(Type::Int { bits: 64, unsigned: false }),
                "sqrt" | "power" => Some(Type::Double),
                "round" | "truncate" => {
                    let a = args_of(b);
                    let n = match a.get(1) {
                        None => 0,
                        Some(B::Lit(Value::Int(n))) => *n,
                        Some(_) => return None,
                    };
                    match self.type_of(&a[0], mode)? {
                        t @ Type::Int { .. } => Some(t),
                        Type::Decimal { p, s } => Some(Type::Decimal { p, s: s.min(n.clamp(0, MAX_PRECISION as i64) as u8) }),
                        _ => None,
                    }
                }
                "abs" => self.type_of(&args_of(b)[0], mode),
                "ceil" | "floor" => match self.type_of(&args_of(b)[0], mode)? {
                    Type::Int { .. } | Type::Decimal { .. } => Some(Type::Int { bits: 64, unsigned: false }),
                    _ => None,
                },
                "coalesce" | "ifnull" | "greatest" | "least" | "nullif" | "if" | "mod" => {
                    let a = args_of(b);
                    let choices = match *f {
                        "nullif" => &a[..1],
                        "if" => &a[1..],
                        _ => a,
                    };
                    let tys: Vec<Option<Type>> = choices.iter().map(|x| if matches!(x, B::Lit(Value::Null)) { Some(None) } else { self.type_of(x, mode).map(Some) }).collect::<Option<_>>()?;
                    merge_types(&tys)
                }
                "_scale" => match &args_of(b)[1] {
                    B::Lit(Value::Int(s)) => Some(Type::Decimal { p: MAX_PRECISION, s: *s as u8 }),
                    _ => None,
                },
                "_text" => Some(Type::Text { max: None }),
                _ => None,
            },
            _ => None,
        }
    }

    // ---- Queries ----

    fn plan_query(&mut self, q: &Query) -> R<Plan> {
        let id = self.next_plan;
        self.next_plan += 1;
        match &q.body {
            SetExpr::Select(sel) => {
                let (sp, columns, order, outer) = self.plan_select(sel, &q.order)?;
                Ok(Plan { id, body: Body::Select(Box::new(sp)), order, limit: q.limit, offset: q.offset, limit_params: q.limit_params, columns, outer })
            }
            SetExpr::Union { .. } => {
                let (body, columns, outer) = self.plan_set(&q.body)?;
                self.out_fds.clear();
                // ORDER BY after UNION names output columns, by name or place.
                let mut order = Vec::new();
                for (e, desc) in &q.order {
                    let k = match e {
                        Expr::Lit(Value::Int(n)) if *n >= 1 && (*n as usize) <= columns.len() => *n as usize - 1,
                        Expr::Col(None, n) => match columns.iter().position(|c| &c.name == n) {
                            Some(k) => k,
                            None => return refuse(format!("ORDER BY {n}: after UNION, order by a column of the result")),
                        },
                        _ => return refuse("after UNION, ORDER BY takes the name or place of a column of the result"),
                    };
                    order.push((OrderKey::Out(k), *desc));
                }
                Ok(Plan { id, body, order, limit: q.limit, offset: q.offset, limit_params: q.limit_params, columns, outer })
            }
        }
    }

    fn plan_set(&mut self, s: &SetExpr) -> R<(Body, Vec<OutCol>, Vec<(usize, usize)>)> {
        match s {
            SetExpr::Select(sel) => {
                let (sp, cols, _, outer) = self.plan_select(sel, &[])?;
                Ok((Body::Select(Box::new(sp)), cols, outer))
            }
            SetExpr::Union { left, right, all } => {
                let (lb, lc, lo) = self.plan_set(left)?;
                let (rb, rc, ro) = self.plan_set(right)?;
                if lc.len() != rc.len() {
                    return refuse(format!("the two sides of UNION give {} and {} columns", lc.len(), rc.len()));
                }
                let scales: Vec<Option<u8>> = lc.iter().zip(&rc).map(|(a, b)| common_scale(&[a.ty.clone(), b.ty.clone()]).filter(|_| a.ty.is_some() && b.ty.is_some())).collect();
                let cols = lc
                    .iter()
                    .zip(&rc)
                    .zip(&scales)
                    .map(|((a, b), sc)| OutCol {
                        name: a.name.clone(),
                        ty: match sc {
                            Some(s) => Some(Type::Decimal { p: MAX_PRECISION, s: *s }),
                            None if a.ty == b.ty => a.ty.clone(),
                            None => None,
                        },
                        shown: a.shown.clone(),
                    })
                    .collect();
                let mut outer: Vec<(usize, usize)> = lo.into_iter().chain(ro).collect();
                outer.sort();
                outer.dedup();
                Ok((Body::Union(Box::new(lb), Box::new(rb), *all, scales), cols, outer))
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn plan_select(&mut self, sel: &Select, order: &[(Expr, bool)]) -> R<(SelPlan, Vec<OutCol>, Vec<(OrderKey, bool)>, Vec<(usize, usize)>)> {
        self.push_level();
        let out = self.plan_select_in(sel, order);
        let lvl = self.levels.pop().unwrap();
        let (mut sp, cols, ord) = out?;
        // Every expression of the SELECT is bound by now, and each column
        // one of them names went through `resolve`.
        if let Some(src) = sp.source.as_mut() {
            mark_needed(src, &lvl.used);
        }
        if let Some(g) = lvl.group {
            sp.group = Some(GroupPlan { keys: g.keys, width: g.width, aggs: g.aggs });
        }
        Ok((sp, cols, ord, lvl.refs.into_iter().collect()))
    }

    #[allow(clippy::type_complexity)]
    fn plan_select_in(&mut self, sel: &Select, order: &[(Expr, bool)]) -> R<(SelPlan, Vec<OutCol>, Vec<(OrderKey, bool)>)> {
        // Inner joins start from the table WHERE picks a few rows of. Not
        // with a bare `*`, whose columns come in the order the tables are written.
        let moved = match &sel.from {
            Some(f) if !sel.items.iter().any(|i| matches!(i, SelItem::Star(None))) => reorder_joins(self.st, f, sel.filter.as_ref()),
            _ => None,
        };
        let mut source = match moved.as_ref().or(sel.from.as_ref()) {
            Some(f) => Some(self.plan_from(f, false)?),
            None => None,
        };
        let filter = match &sel.filter {
            Some(e) => Some(self.bind(e)?),
            None => None,
        };

        // Names in GROUP BY and HAVING are columns first, then aliases of the
        // SELECT list; in ORDER BY, aliases first. Places count from 1.
        let aliases: Vec<(String, Expr)> = sel
            .items
            .iter()
            .filter_map(|i| match i {
                SelItem::Expr(e, Some(a), _) => Some((a.clone(), e.clone())),
                _ => None,
            })
            .collect();
        let is_col = |s: &Self, n: &str| s.levels.last().unwrap().cols.iter().any(|c| c.name == n);
        let alias_after_cols = |s: &Self, e: &Expr| -> Expr {
            map_expr(e, &mut |x: &Expr| match x {
                Expr::Col(None, n) if !is_col(s, n) => Ok(aliases.iter().find(|(a, _)| a == n).map(|(_, e)| e.clone())),
                Expr::Sub(_) | Expr::Exists(..) | Expr::InSub(..) => Ok(Some(x.clone())),
                _ => Ok(None),
            })
            .unwrap()
        };
        let mut group_exprs = Vec::new();
        for g in &sel.group {
            group_exprs.push(match g {
                Expr::Lit(Value::Int(n)) => match sel.items.get((*n as usize).wrapping_sub(1)) {
                    Some(SelItem::Expr(e, _, _)) if *n >= 1 => e.clone(),
                    _ => return refuse(format!("GROUP BY {n}: there's no column {n} in the SELECT list")),
                },
                other => alias_after_cols(self, other),
            });
        }
        let having = sel.having.as_ref().map(|h| alias_after_cols(self, h));
        let any_agg = sel.items.iter().any(|i| matches!(i, SelItem::Expr(e, _, _) if has_agg(e))) || having.as_ref().is_some_and(has_agg) || order.iter().any(|(e, _)| has_agg(e));
        let grouped = !group_exprs.is_empty() || any_agg;
        if grouped {
            let keys = group_exprs.iter().map(|e| self.bind(e)).collect::<R<Vec<_>>>()?;
            let st = self.st;
            let lvl = self.levels.last_mut().unwrap();
            let width = lvl.cols.len();
            // Columns with one value per group: those grouped on, and what
            // they fix (see `build_fds`).
            let start: BTreeSet<usize> = (0..width).filter(|i| keys.contains(&B::Col(0, *i))).collect();
            let det = closure(start, &build_fds(st, &lvl.cols, source.as_ref(), filter.as_ref(), &lvl.fds));
            lvl.group = Some(Group { keys, width, det, aggs: Vec::new() });
        }
        self.top().mode = Mode::Post;
        self.top().aggs_allowed = grouped;
        self.top().wins_allowed = true;

        // The SELECT list.
        let mut items = Vec::new();
        let mut columns = Vec::new();
        for it in &sel.items {
            match it {
                SelItem::Star(q) => {
                    let mut cols: Vec<Col> = self.levels.last().unwrap().cols.iter().filter(|c| !(c.is_id && c.name == "_row")).filter(|c| q.as_ref().is_none_or(|q| &c.qual == q)).cloned().collect();
                    if cols.is_empty() {
                        return match q {
                            Some(q) => refuse(format!("there's no table {q} in FROM")),
                            None => refuse("SELECT * needs a FROM"),
                        };
                    }
                    // Tables in the order of FROM, each one's columns as declared.
                    cols.sort_by_key(|c| (c.inst, c.rank));
                    for c in cols {
                        let b = self.resolve(Some(&c.qual), &c.name)?;
                        columns.push(OutCol { name: c.name.clone(), ty: c.ty.clone(), shown: c.shown.clone() });
                        items.push(b);
                    }
                }
                SelItem::Expr(e, alias, written) => {
                    let b = self.bind(e)?;
                    let name = match (alias, e) {
                        (Some(a), _) => a.clone(),
                        (None, Expr::Col(_, n)) => n.clone(),
                        (None, _) => written.clone(),
                    };
                    let shown = (*written != name).then(|| written.clone());
                    columns.push(OutCol { name, ty: self.type_of(&b, Mode::Post), shown });
                    items.push(b);
                }
            }
        }
        self.top().wins_allowed = false;
        let having = match &having {
            Some(h) => Some(self.bind(h)?),
            None => None,
        };
        self.top().wins_allowed = true;
        // ORDER BY: a place, an alias, or any expression.
        let mut ord = Vec::new();
        let mut extras = Vec::new();
        for (e, desc) in order {
            let key = match e {
                Expr::Lit(Value::Int(n)) => {
                    let k = usize::try_from(*n).ok().filter(|k| *k >= 1 && *k <= columns.len()).ok_or_else(|| Error::Refused(format!("ORDER BY {n}: there are {} columns", columns.len())))?;
                    OrderKey::Out(k - 1)
                }
                Expr::Col(None, n) if aliases.iter().any(|(a, _)| a == n) => OrderKey::Out(columns.iter().position(|c| &c.name == n).unwrap()),
                other => {
                    let b = self.bind(other)?;
                    match items.iter().position(|i| *i == b) {
                        Some(k) => OrderKey::Out(k),
                        None if sel.distinct && !self.fixed_by_items(&b, &items) => {
                            return refuse("with SELECT DISTINCT, ORDER BY can only use what the SELECT list shows (over groups, anything once every GROUP BY value is shown)")
                        }
                        None => {
                            extras.push(b);
                            OrderKey::Extra(extras.len() - 1)
                        }
                    }
                }
            };
            // An ENUM sorts by its place in the list, not as text.
            let b = match &key {
                OrderKey::Out(k) => &items[*k],
                OrderKey::Extra(k) => &extras[*k],
            };
            let by = self.sort_key(b.clone(), Mode::Post);
            let key = if by == *b {
                key
            } else {
                extras.push(by);
                OrderKey::Extra(extras.len() - 1)
            };
            ord.push((key, *desc));
        }
        if let Some(src) = source.as_mut() {
            let cols = self.levels.last().unwrap().cols.clone();
            optimize(self.st, src, filter.as_ref(), &cols);
        }
        let windows = std::mem::take(&mut self.top().wins);
        self.top().wins_allowed = false;
        self.out_fds = self.output_fds(&items, source.as_ref(), filter.as_ref());
        Ok((SelPlan { source, filter, group: None, having, items, extras, distinct: sel.distinct, windows }, columns, ord))
    }

    /// With DISTINCT, whether ORDER BY may use an expression that isn't in
    /// the SELECT list, as MySQL 9.5 has it: over groups, when every GROUP BY
    /// value is in the SELECT list (each row of the result is one group);
    /// otherwise when every column it reads, here or in a subquery, is itself
    /// in the SELECT list.
    fn fixed_by_items(&self, b: &B, items: &[B]) -> bool {
        let lvl = self.levels.last().unwrap();
        if let Some(g) = &lvl.group {
            return (0..g.keys.len()).all(|k| items.contains(&B::Col(0, g.first_place(k))));
        }
        let shown: BTreeSet<usize> = items.iter().filter_map(|i| if let B::Col(0, k) = i { Some(*k) } else { None }).collect();
        let mut reads = local_refs(b);
        walk(b, &mut |x| {
            if let B::Sub(p) | B::InSub(_, p, _) | B::Exists(p, _) = x {
                reads.extend(p.outer.iter().filter(|(d, _)| *d == 1).map(|(_, i)| *i));
            }
        });
        reads.is_subset(&shown)
    }

    /// What fixes what among the SELECT list's values, for a query that
    /// uses this one in FROM: over groups, the GROUP BY values (when all are
    /// shown) fix every value; otherwise each shown column, and nothing at
    /// all, fix what `build_fds` says they do.
    fn output_fds(&self, items: &[B], src: Option<&Source>, filter: Option<&B>) -> Vec<Fd> {
        let lvl = self.levels.last().unwrap();
        let steady: Vec<usize> = (0..items.len()).filter(|j| !unsteady(&items[*j])).collect();
        if let Some(g) = &lvl.group {
            let lhs: Option<Vec<usize>> = (0..g.keys.len()).map(|k| items.iter().position(|b| *b == B::Col(0, g.first_place(k)))).collect();
            return lhs.map(|lhs| vec![Fd { lhs, rhs: steady }]).unwrap_or_default();
        }
        let fds = build_fds(self.st, &lvl.cols, src, filter, &lvl.fds);
        let mut starts: Vec<(Vec<usize>, BTreeSet<usize>)> = vec![(Vec::new(), BTreeSet::new())];
        for (i, b) in items.iter().enumerate() {
            if let B::Col(0, k) = b {
                starts.push((vec![i], BTreeSet::from([*k])));
            }
        }
        let mut out = Vec::new();
        for (lhs, start) in starts {
            let det = closure(start, &fds);
            let rhs: Vec<usize> = steady.iter().copied().filter(|j| local_refs(&items[*j]).is_subset(&det)).collect();
            if !rhs.is_empty() {
                out.push(Fd { lhs, rhs });
            }
        }
        out
    }

    /// Add the columns FROM gives to the current level.
    fn plan_from(&mut self, f: &From, nullable: bool) -> R<Source> {
        match f {
            From::Table { name, alias } => {
                let t = self.st.tables.get(name).ok_or_else(|| Error::Refused(format!("there's no table {name}")))?;
                let qual = alias.clone().unwrap_or_else(|| name.clone());
                if self.levels.last().unwrap().cols.iter().any(|c| c.qual == qual) {
                    return refuse(format!("{qual} is named twice in FROM: give one an alias"));
                }
                let inst = self.next_inst;
                self.next_inst += 1;
                let vis_kept = self.st.tables.meta(t);
                let vis = &vis_kept.vis;
                let offset = self.levels.last().unwrap().cols.len();
                let mut rank = vec![0; vis.len()];
                for (k, i) in crate::db::column_order(t, &vis).into_iter().enumerate() {
                    rank[i] = k;
                }
                for (i, v) in vis.iter().enumerate() {
                    self.top().cols.push(Col { qual: qual.clone(), name: v.name.clone(), ty: Some(v.ty.clone()), inst, is_id: v.src == Src::Id, tag: Some(t.tag), not_null: !v.nullable, rank: rank[i], shown: (v.shown != v.name).then(|| v.shown.clone()) });
                }
                Ok(Source::Scan(Box::new(Scan {
                    table: name.clone(),
                    alias: qual,
                    tag: t.tag,
                    srcs: Arc::new(vis.iter().map(|v| v.src).collect()),
                    types: Arc::new(vis.iter().map(|v| v.ty.clone()).collect()),
                    offset,
                    nullable,
                    filters: Vec::new(),
                    access: Access::All,
                    need: None,
                    slots: None,
                })))
            }
            From::Sub { query, alias, lateral } => {
                if self.levels.last().unwrap().cols.iter().any(|c| &c.qual == alias) {
                    return refuse(format!("{alias} is named twice in FROM"));
                }
                // A query in FROM can't see the tables beside it, only levels
                // outside; with LATERAL it sees those written before it.
                let plan = if *lateral {
                    self.plan_query(query)?
                } else {
                    let saved = std::mem::take(&mut self.top().cols);
                    let plan = self.plan_query(query);
                    self.top().cols = saved;
                    plan?
                };
                if reads_beside(&plan).next().is_some() {
                    // What it says fixes what holds for one row beside it only.
                    self.out_fds.clear();
                }
                let inst = self.next_inst;
                self.next_inst += 1;
                let mut seen = BTreeSet::new();
                for c in &plan.columns {
                    if !seen.insert(c.name.clone()) {
                        return refuse(format!("the query named {alias} gives two columns named {}: give one an alias", c.name));
                    }
                    self.top().cols.push(Col { qual: alias.clone(), name: c.name.clone(), ty: c.ty.clone(), inst, is_id: false, tag: None, not_null: false, rank: 0, shown: c.shown.clone() });
                }
                let base = self.levels.last().unwrap().cols.len() - plan.columns.len();
                let fds: Vec<Fd> = std::mem::take(&mut self.out_fds)
                    .into_iter()
                    .map(|fd| Fd { lhs: fd.lhs.iter().map(|i| base + i).collect(), rhs: fd.rhs.iter().map(|i| base + i).collect() })
                    .collect();
                self.top().fds.extend(fds);
                Ok(Source::Derived { plan: Box::new(plan), alias: alias.clone() })
            }
            From::Join { kind, left, right, on } => {
                let start = self.levels.last().unwrap().cols.len();
                let l = self.plan_from(left, nullable)?;
                let mid = self.levels.last().unwrap().cols.len();
                let r = self.plan_from(right, nullable || *kind == JoinKind::Left)?;
                let end = self.levels.last().unwrap().cols.len();
                let beside = |s: &Source| -> Vec<usize> {
                    match s {
                        Source::Derived { plan, .. } => reads_beside(plan).collect(),
                        _ => Vec::new(),
                    }
                };
                let reads = beside(&r);
                if !beside(&l).is_empty() || reads.iter().any(|i| *i < start || *i >= mid) {
                    return refuse("a LATERAL query can only read the tables on the left of its own join: move it out of the brackets");
                }
                let method = if reads.is_empty() { Method::Nested } else { Method::Lateral };
                let on = match on {
                    Some(e) => Some(self.bind(e)?),
                    None => None,
                };
                // ON reads the tables of its own join only (and levels outside).
                if let Some(b) = &on {
                    let mut outside = local_refs(b).into_iter().any(|i| i < start || i >= end);
                    walk(b, &mut |x| {
                        if let B::Sub(p) | B::InSub(_, p, _) | B::Exists(p, _) = x {
                            outside |= p.outer.iter().any(|(d, i)| *d == 1 && (*i < start || *i >= end));
                        }
                    });
                    if outside {
                        return refuse("ON can only use the tables of its own join: move the condition to WHERE");
                    }
                }
                Ok(Source::Join { kind: *kind, left: Box::new(l), right: Box::new(r), on, start, mid, end, method })
            }
        }
    }
}

// ---- Choosing how to read ----------------------------------------------------------

/// Inner joins of plain tables, written in an order that reads one table
/// whole while WHERE names one row of another (`a JOIN b ON ... JOIN c ON
/// ... WHERE c.code = 'x'`): the same joins starting from the table WHERE
/// finds through an index, each next table one that ON ties to those before
/// it. None when the order written is as good, or the joins aren't of this kind.
fn reorder_joins(st: &State, from: &From, filter: Option<&Expr>) -> Option<From> {
    // LEFT JOINs written after the inner joins stay where they are, in their order:
    // the inner joins before them are reordered among themselves.
    if let From::Join { kind: JoinKind::Left, left, right, on } = from {
        let inner = reorder_joins(st, left, filter)?;
        return Some(From::Join { kind: JoinKind::Left, left: Box::new(inner), right: right.clone(), on: on.clone() });
    }
    fn flatten<'a>(f: &'a From, tables: &mut Vec<&'a From>, ons: &mut Vec<&'a Expr>) -> bool {
        match f {
            From::Table { .. } => {
                tables.push(f);
                true
            }
            From::Sub { .. } => false,
            From::Join { kind, left, right, on } => {
                if *kind == JoinKind::Left || !flatten(left, tables, ons) || !flatten(right, tables, ons) {
                    return false;
                }
                if let Some(e) = on {
                    split(e, ons);
                }
                true
            }
        }
    }
    fn split<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
        match e {
            Expr::And(a, b) => {
                split(a, out);
                split(b, out);
            }
            other => out.push(other),
        }
    }
    let (mut leaves, mut ons) = (Vec::new(), Vec::new());
    if !flatten(from, &mut leaves, &mut ons) || leaves.len() < 2 || leaves.len() > 8 {
        return None;
    }
    // Each table: its name here, its columns, and those an index starts with (true: one row at most).
    struct T {
        qual: String,
        cols: Vec<String>,
        keyed: Vec<(String, bool)>,
    }
    let mut ts = Vec::new();
    for l in &leaves {
        let From::Table { name, alias } = l else { return None };
        let t = st.tables.get(name)?;
        let mut keyed = vec![(t.row_name().to_string(), true)];
        for ix in st.indexes.get(&t.tag)? {
            keyed.push((ix.cols.first()?.clone(), ix.unique && ix.cols.len() == 1));
        }
        ts.push(T { qual: alias.clone().unwrap_or_else(|| name.clone()), cols: st.tables.meta(t).vis.iter().map(|v| v.name.clone()).collect(), keyed });
    }
    // The table a column belongs to: by its qualifier, or the one table that has it.
    let owner = |q: &Option<String>, n: &str| -> Option<usize> {
        match q {
            Some(q) => ts.iter().position(|t| &t.qual == q),
            None => {
                let mut has = ts.iter().enumerate().filter(|(_, t)| t.cols.iter().any(|c| c == n));
                let first = has.next()?.0;
                if has.next().is_some() { None } else { Some(first) }
            }
        }
    };
    // The tables an expression reads. None if it can't be told (an inner query, a name not found).
    let reads = |e: &Expr| -> Option<BTreeSet<usize>> {
        let mut set = BTreeSet::new();
        let mut ok = true;
        let _ = crate::sql::map_expr(e, &mut |x: &Expr| {
            match x {
                Expr::Sub(_) | Expr::InSub(..) | Expr::Exists(..) => {
                    ok = false;
                    return Ok(Some(x.clone()));
                }
                Expr::Col(q, n) => match owner(q, n) {
                    Some(i) => {
                        set.insert(i);
                    }
                    None => ok = false,
                },
                _ => {}
            }
            Ok(None)
        });
        ok.then_some(set)
    };
    let on_reads: Vec<BTreeSet<usize>> = ons.iter().map(|e| reads(e)).collect::<Option<_>>()?;
    // How well WHERE finds each table: 2 through a unique index, 1 through another.
    let mut found = vec![0u8; ts.len()];
    let mut wheres = Vec::new();
    if let Some(f) = filter {
        split(f, &mut wheres);
    }
    for c in &wheres {
        let Expr::Cmp("=", a, b) = c else { continue };
        for (col, val) in [(a, b), (b, a)] {
            if let (Expr::Col(q, n), Expr::Lit(_) | Expr::Param(_)) = (col.as_ref(), val.as_ref()) {
                if let Some(i) = owner(q, n) {
                    let best = ts[i].keyed.iter().filter(|(c, _)| c == n).map(|(_, one)| if *one { 2 } else { 1 }).max().unwrap_or(0);
                    found[i] = found[i].max(best);
                }
            }
        }
    }
    let start = (0..ts.len()).max_by_key(|i| (found[*i], std::cmp::Reverse(*i)))?;
    if found[start] == 0 || found[0] >= found[start] {
        return None;
    }
    // Each next table: one an ON equality ties to those placed, through an index of its own if any.
    let mut placed = vec![start];
    let mut used = vec![false; ons.len()];
    let mut out = leaves[start].clone();
    while placed.len() < ts.len() {
        let rank = |r: usize| -> u8 {
            let mut best = 0;
            for (k, e) in ons.iter().enumerate() {
                let rs = &on_reads[k];
                if used[k] || !rs.contains(&r) || rs.len() < 2 || !rs.iter().all(|i| *i == r || placed.contains(i)) {
                    continue;
                }
                best = best.max(1);
                if let Expr::Cmp("=", a, b) = e {
                    for side in [a, b] {
                        if let Expr::Col(q, n) = side.as_ref() {
                            if owner(q, n) == Some(r) && ts[r].keyed.iter().any(|(c, _)| c == n) {
                                best = 2;
                            }
                        }
                    }
                }
            }
            best
        };
        let next = (0..ts.len()).filter(|i| !placed.contains(i)).max_by_key(|i| (rank(*i), std::cmp::Reverse(*i)))?;
        placed.push(next);
        let mut on: Option<Expr> = None;
        for (k, e) in ons.iter().enumerate() {
            if !used[k] && on_reads[k].iter().all(|i| placed.contains(i)) {
                used[k] = true;
                on = Some(match on {
                    None => (*e).clone(),
                    Some(p) => Expr::And(Box::new(p), Box::new((*e).clone())),
                });
            }
        }
        let kind = if on.is_some() { JoinKind::Inner } else { JoinKind::Cross };
        out = From::Join { kind, left: Box::new(out), right: Box::new(leaves[next].clone()), on };
    }
    Some(out)
}

/// Whether every condition of a WHERE is one the scan of its only table asks
/// of each row it gives: then there is nothing left to ask.
fn asked(src: &Source, filter: &B) -> bool {
    matches!(src, Source::Scan(sc) if !sc.nullable && sc.filters.len() == conjuncts(filter).len())
}

/// Give a condition to the scan of the one table it reads, if a scan can use it.
fn push_down(s: &mut Source, c: &B, refs: &BTreeSet<usize>) {
    match s {
        Source::Scan(sc) => {
            let (lo, hi) = (sc.offset, sc.offset + sc.srcs.len());
            if refs.iter().all(|i| *i >= lo && *i < hi) {
                sc.filters.push(shift(c, lo));
            }
        }
        Source::Derived { .. } => {}
        Source::Join { kind, left, right, mid, start, end, .. } => {
            if refs.iter().all(|i| *i >= *start && *i < *mid) {
                push_down(left, c, refs);
            } else if *kind != JoinKind::Left && refs.iter().all(|i| *i >= *mid && *i < *end) {
                push_down(right, c, refs);
            }
        }
    }
}

fn optimize(st: &State, src: &mut Source, filter: Option<&B>, cols: &[Col]) {
    if let Some(f) = filter {
        for c in conjuncts(f) {
            if !b_has_sub(c) {
                let refs = local_refs(c);
                if !refs.is_empty() {
                    push_down(src, c, &refs);
                }
            }
        }
    }
    optimize_joins(st, src, cols);
}

fn optimize_joins(st: &State, src: &mut Source, cols: &[Col]) {
    let Source::Join { kind, left, right, on, start, mid, end, method } = src else {
        if let Source::Scan(sc) = src {
            choose_access(st, sc);
        }
        return;
    };
    // Conditions in ON that read one side only.
    if let Some(on) = on.as_ref() {
        for c in conjuncts(on) {
            if b_has_sub(c) {
                continue;
            }
            let refs = local_refs(c);
            if refs.is_empty() {
                continue;
            }
            if refs.iter().all(|i| *i >= *mid && *i < *end) {
                push_down(right, c, &refs);
            } else if *kind != JoinKind::Left && refs.iter().all(|i| *i >= *start && *i < *mid) {
                push_down(left, c, &refs);
            }
        }
    }
    optimize_joins(st, left, cols);
    optimize_joins(st, right, cols);
    if *method == Method::Lateral {
        return;
    }
    let Some(on) = on.as_ref() else { return };
    // Pairs of a left column and a right column that must be equal.
    let mut pairs = Vec::new();
    for c in conjuncts(on) {
        if let B::Cmp("=", a, b) = c {
            if let (B::Col(0, i), B::Col(0, j)) = (a.as_ref(), b.as_ref()) {
                let (i, j) = if *i < *mid { (*i, *j) } else { (*j, *i) };
                if i >= *start && i < *mid && j >= *mid && j < *end {
                    pairs.push((i, j));
                }
            }
        }
    }
    if pairs.is_empty() {
        return;
    }
    // Through the right table's id, owner or an index, if it has one on the column.
    if let Source::Scan(sc) = right.as_ref() {
        for &(i, j) in &pairs {
            let local = j - sc.offset;
            let via = match sc.srcs[local] {
                Src::Id => Some(Via::Id),
                Src::Owner(d) => Some(Via::Owner(d)),
                s => st.indexes.get(&sc.tag).and_then(|l| l.iter().find(|ix| ix.srcs[0] == s)).map(|ix| Via::Index(ix.name.clone())),
            };
            if let Some(via) = via {
                *method = Method::Lookup { left: B::Col(0, i - *start), via };
                return;
            }
        }
    }
    let same: Vec<(usize, usize)> = pairs
        .into_iter()
        .filter(|(i, j)| match (&cols[*i].ty, &cols[*j].ty) {
            // 1 and 1.0 are equal in JSON, and their text isn't.
            (Some(a), Some(b)) => hash_class(a) == hash_class(b) && *a != Type::Json,
            _ => false,
        })
        .collect();
    if !same.is_empty() {
        *method = Method::Hash { left: same.iter().map(|(i, _)| B::Col(0, i - *start)).collect(), right: same.iter().map(|(_, j)| B::Col(0, j - *mid)).collect() };
    }
}

/// The scan's values from an index entry, by `Exec::held`.
fn from_entry(places: &[Option<usize>], (vals, id): &(Entry, u64)) -> Vec<Value> {
    places.iter().map(|p| p.map_or(Value::Null, |p| vals.get(p).map_or_else(|| Value::Int(*id as i64), |v| v.0.clone()))).collect()
}

/// Whether the spans of `spans_of` say all the condition does: a row whose
/// value lies in one of them passes.
fn spans_say_all(f: &B) -> bool {
    match f {
        B::Cmp("=", ..) | B::Between(..) | B::InList(..) => true,
        B::Or(a, b) => spans_say_all(a) && spans_say_all(b),
        _ => false,
    }
}

/// The one column a condition holds to some spans of constants, and those
/// spans: every row that passes has its value in one of them.
fn spans_of(f: &B) -> Option<(usize, Vec<Span>)> {
    let one = |k: &B| Some(k.clone());
    match f {
        B::Cmp(op, a, b) => {
            let (i, k, turned) = match (a.as_ref(), b.as_ref()) {
                (B::Col(0, i), k) if is_const(k) => (*i, k, false),
                (k, B::Col(0, i)) if is_const(k) => (*i, k, true),
                _ => return None,
            };
            Some((
                i,
                vec![match (*op, turned) {
                    ("=", _) => (one(k), one(k)),
                    (">" | ">=", false) | ("<" | "<=", true) => (one(k), None),
                    ("<" | "<=", false) | (">" | ">=", true) => (None, one(k)),
                    _ => return None,
                }],
            ))
        }
        B::Between(a, l, h, false) if is_const(l) && is_const(h) => match a.as_ref() {
            B::Col(0, i) => Some((*i, vec![(one(l), one(h))])),
            _ => None,
        },
        B::InList(a, l, false) if l.iter().all(is_const) => match a.as_ref() {
            B::Col(0, i) => Some((*i, l.iter().map(|k| (one(k), one(k))).collect())),
            _ => None,
        },
        B::Or(a, b) => {
            let ((i, mut x), (j, y)) = (spans_of(a)?, spans_of(b)?);
            x.extend(y);
            (i == j).then_some((i, x))
        }
        B::And(a, b) => spans_of(a).or_else(|| spans_of(b)),
        _ => None,
    }
}

fn choose_access(st: &State, sc: &mut Scan) {
    // Equal-to-a-constant and range conditions on each column.
    let mut eq: HashMap<usize, B> = HashMap::new();
    let mut lo: HashMap<usize, B> = HashMap::new();
    let mut hi: HashMap<usize, B> = HashMap::new();
    let mut ids: Option<Vec<B>> = None;
    for f in &sc.filters {
        match f {
            B::Cmp(op, a, b) => {
                let (col, k, op) = match (a.as_ref(), b.as_ref()) {
                    (B::Col(0, i), k) if is_const(k) => (*i, k, *op),
                    (k, B::Col(0, i)) if is_const(k) => (
                        *i,
                        k,
                        match *op {
                            "<" => ">",
                            "<=" => ">=",
                            ">" => "<",
                            ">=" => "<=",
                            o => o,
                        },
                    ),
                    _ => continue,
                };
                match op {
                    "=" => {
                        eq.entry(col).or_insert_with(|| k.clone());
                    }
                    ">" | ">=" => {
                        lo.entry(col).or_insert_with(|| k.clone());
                    }
                    "<" | "<=" => {
                        hi.entry(col).or_insert_with(|| k.clone());
                    }
                    _ => {}
                }
            }
            B::Between(a, l, h, false) => {
                if let B::Col(0, i) = a.as_ref() {
                    if is_const(l) && is_const(h) {
                        lo.entry(*i).or_insert_with(|| (**l).clone());
                        hi.entry(*i).or_insert_with(|| (**h).clone());
                    }
                }
            }
            B::InList(a, l, false) if matches!(a.as_ref(), B::Col(0, 0)) && l.iter().all(is_const) => {
                ids = Some(l.clone());
            }
            _ => {}
        }
    }
    if let Some(k) = eq.get(&0) {
        sc.access = Access::Id(k.clone());
        return;
    }
    if let Some(l) = ids {
        sc.access = Access::Ids(l);
        return;
    }
    // The index that fixes the most columns, then one with a range.
    let mut best: Option<(usize, bool, Access)> = None;
    for ix in st.indexes.get(&sc.tag).into_iter().flatten() {
        let places: Vec<usize> = ix.srcs.iter().map(|s| sc.srcs.iter().position(|x| x == s).unwrap()).collect();
        let mut e = Vec::new();
        for p in &places {
            match eq.get(p) {
                Some(k) => e.push(k.clone()),
                None => break,
            }
        }
        let next = places.get(e.len());
        let (l, h) = match next {
            Some(p) => (lo.get(p).cloned(), hi.get(p).cloned()),
            None => (None, None),
        };
        if e.is_empty() && l.is_none() && h.is_none() {
            continue;
        }
        let full_unique = ix.unique && e.len() == places.len();
        let score = (if full_unique { 1000 } else { 0 }) + e.len() * 10 + (l.is_some() || h.is_some()) as usize;
        if best.as_ref().is_none_or(|(s, _, _)| score > *s) {
            best = Some((score, full_unique, Access::Index { name: ix.name.clone(), eq: e, lo: l, hi: h }));
        }
    }
    if let Some((_, true, a)) = best {
        sc.access = a;
        return;
    }
    // The deepest owner fixed: its rows are the fewest, and stored together.
    let owner = sc.srcs.iter().enumerate().filter_map(|(p, s)| match s {
        Src::Owner(d) => eq.get(&p).map(|k| (*d, k)),
        _ => None,
    }).max_by_key(|(d, _)| *d);
    if let Some((d, k)) = owner {
        sc.access = Access::Owner(d, k.clone());
        return;
    }
    // An index with a value for its first column, then the ids between two,
    // then values of an index's first column, a range of one, ids from or up to one.
    if let Some((score, _, a)) = &best {
        if *score >= 10 {
            sc.access = a.clone();
            return;
        }
    }
    if let (Some(l), Some(h)) = (lo.get(&0), hi.get(&0)) {
        sc.access = Access::Spans { index: None, spans: vec![(Some(l.clone()), Some(h.clone()))] };
        return;
    }
    let several: Vec<(usize, Vec<Span>)> = sc.filters.iter().filter_map(spans_of).filter(|(_, s)| s.len() > 1).collect();
    for (i, spans) in &several {
        let index = match sc.srcs[*i] {
            Src::Id => None,
            s => match st.indexes.get(&sc.tag).and_then(|l| l.iter().find(|ix| ix.srcs[0] == s)) {
                Some(ix) => Some(ix.name.clone()),
                None => continue,
            },
        };
        sc.access = Access::Spans { index, spans: spans.clone() };
        return;
    }
    if let Some((_, _, a)) = best {
        sc.access = a;
        return;
    }
    if lo.contains_key(&0) || hi.contains_key(&0) {
        sc.access = Access::Spans { index: None, spans: vec![(lo.get(&0).cloned(), hi.get(&0).cloned())] };
    }
}

// ---- Running -------------------------------------------------------------------

/// The rows an expression can see: the current level's, then each level out.
#[derive(Clone, Copy)]
pub(crate) struct Env<'a> {
    row: &'a [Value],
    up: Option<&'a Env<'a>>,
}

impl<'a> Env<'a> {
    fn at(&self, depth: usize) -> &'a [Value] {
        let mut e = self;
        for _ in 0..depth {
            e = e.up.expect("a column of a level that isn't there");
        }
        e.row
    }
}

/// What a subquery gave, kept for the rest of the statement.
struct SubResult {
    rows: Vec<Vec<Value>>,
    set: RefCell<Option<(BTreeSet<OrdVal>, bool)>>,
}

/// Rows other open transactions have changed, as they were last committed:
/// by table and id, each with its key and values, or None for one that isn't
/// committed at all. A read given this sees those in place of what is stored
/// now, and waits for no one.
#[derive(Default)]
pub(crate) struct Past<'a>(HashMap<u32, BTreeMap<u64, Option<(&'a Key, &'a Row)>>>);

impl<'a> Past<'a> {
    /// All of it copied, one note for each key, to give to `add` again.
    pub(crate) fn own(&self) -> Vec<(Key, Option<Row>)> {
        let gone = |tag: u32, id: u64| Key::from([(tag, id)]);
        self.0.iter().flat_map(|(tag, m)| m.iter().map(move |(id, was)| was.map_or_else(|| (gone(*tag, *id), None), |(k, r)| (k.clone(), Some(r.clone()))))).collect()
    }

    /// A transaction's first note of a key. A row that was moved has two, one
    /// for each key: where it was is where it is, for others.
    pub(crate) fn add(&mut self, key: &'a Key, was: Option<&'a Row>) {
        let &(tag, id) = key.last().expect("a key");
        let at = self.0.entry(tag).or_default().entry(id).or_insert(None);
        if let Some(row) = was {
            *at = Some((key, row));
        }
    }
}

pub(crate) struct Exec<'a> {
    st: &'a State,
    past: Option<&'a Past<'a>>,
    /// The statement's values, when its shape's plan is run as it is kept
    /// (`RowsPlan::runs_kept`). Otherwise empty: a placeholder then stops the statement.
    vals: &'a [Value],
    /// With it: how kept totals answer the plan's one select, found out before.
    way: Option<Option<&'a KeptQ>>,
    /// NOW() for the whole statement: microseconds since 1970, UTC.
    now: i64,
    memo: RefCell<BTreeMap<(usize, Vec<OrdVal>), Rc<SubResult>>>,
    /// RAND()'s state for each place it's written and seed given (None: no
    /// seed). Each RAND(n) in a statement runs its own sequence, as in MySQL.
    rand: RefCell<HashMap<(usize, Option<i64>), (u64, u64)>>,
    /// Stored rows fetched so far, for EXPLAIN ANALYZE.
    read: std::cell::Cell<u64>,
    /// Selects answered from kept totals or a top list, for EXPLAIN ANALYZE and checks.
    pub kept_used: std::cell::Cell<u64>,
    /// For EXPLAIN: say how many rows an access finds, even where running needn't know.
    counting: std::cell::Cell<bool>,
    /// While a query sorted on a table's id with a LIMIT runs: that table's
    /// scan (by its address in the plan) and the ids it gives this time.
    drive: RefCell<Option<(usize, Vec<u64>)>>,
    /// The rows of the query's one table, gathered before (`gather`): nothing
    /// stored is looked at.
    given: Option<RefCell<Rows>>,
}

/// A query that can stop early: sorted first on the id of the table every
/// join starts from, with a LIMIT. Rows then come out in id order, a few of
/// that table's rows at a time, until there are enough.
pub(crate) struct TopById<'p> {
    scan: &'p Scan,
    desc: bool,
    /// Every row of the table is a candidate. False when a range on an index
    /// was chosen: that may find few rows, so walking by id gives up after a while.
    wide: bool,
    /// The ids its conditions hold it to, if they do.
    span: Option<&'p Span>,
}

pub(crate) fn top_by_id<'p>(st: &State, p: &'p Plan) -> Option<TopById<'p>> {
    if p.offset.saturating_add(p.limit?) == 0 {
        return None;
    }
    let Body::Select(sp) = &p.body else { return None };
    if sp.distinct || !sp.windows.is_empty() || kept_query(st, sp).is_some() {
        return None;
    }
    // The left side of every join gives the order of the joined rows.
    let mut s = sp.source.as_ref()?;
    while let Source::Join { left, .. } = s {
        s = left;
    }
    let Source::Scan(sc) = s else { return None };
    let wide = match &sc.access {
        Access::All => true,
        Access::Index { eq, .. } if eq.is_empty() => false,
        Access::Spans { index, .. } => index.is_none(),
        _ => return None,
    };
    let span = match &sc.access {
        Access::Spans { index: None, spans } if spans.len() == 1 => spans.first(),
        _ => None,
    };
    if sc.nullable {
        return None;
    }
    let col = sc.offset + sc.srcs.iter().position(|x| *x == Src::Id)?;
    let (k, desc) = p.order.first()?;
    let b = match k {
        OrderKey::Out(i) => &sp.items[*i],
        OrderKey::Extra(i) => &sp.extras[*i],
    };
    let sorted_on_id = match &sp.group {
        None => *b == B::Col(0, col),
        // Grouped on the id: no group holds rows of two of the table's rows.
        Some(g) => {
            let k = g.keys.iter().position(|x| *x == B::Col(0, col))?;
            *b == B::Col(0, k) || *b == B::Col(0, g.keys.len() + col)
        }
    };
    // `@v := ...` counts every row it meets: all of them must be met.
    let mut sets = false;
    for x in sp.items.iter().chain(&sp.extras).chain(&sp.filter).chain(&sp.having) {
        walk(x, &mut |y| sets |= matches!(y, B::Func("_setvar", _)));
    }
    (sorted_on_id && !sets).then_some(TopById { scan: sc, desc: *desc, wide, span })
}

/// Seeds for RAND() and UUID() that differ between statements and processes.
static RAND_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

const RAND_MAX: u64 = 0x3FFF_FFFF;

pub(crate) type Rows = Vec<Vec<Value>>;

fn truth(v: Value, what: &str) -> R<Option<bool>> {
    match v {
        Value::Bool(b) => Ok(Some(b)),
        Value::Null => Ok(None),
        Value::Json(s) if s == "true" || s == "false" => Ok(Some(s == "true")),
        other => refuse(format!("{what} needs true or false, and this gives {}", other.kind())),
    }
}

fn cmp_op(op: &str, ord: Ordering) -> bool {
    match op {
        "=" => ord == Ordering::Equal,
        "<>" => ord != Ordering::Equal,
        "<" => ord == Ordering::Less,
        "<=" => ord != Ordering::Greater,
        ">" => ord == Ordering::Greater,
        _ => ord != Ordering::Less,
    }
}

fn text_arg(v: &Value) -> R<Option<String>> {
    match v {
        Value::Null => Ok(None),
        Value::Text(s) | Value::Json(s) => Ok(Some(s.clone())),
        Value::Int(_) | Value::Dec { .. } | Value::Double(_) | Value::Date(_) | Value::Ts(_) => Ok(Some(v.to_string())),
        Value::Bool(b) => Ok(Some(if *b { "1" } else { "0" }.into())),
    }
}

fn int_arg(v: &Value, f: &str) -> R<Option<i64>> {
    match v {
        Value::Null => Ok(None),
        other => match fit(other, &Type::Int { bits: 64, unsigned: false }) {
            Ok(Value::Int(n)) => Ok(Some(n)),
            _ => refuse(format!("{}() needs a whole number here, not {}", f.to_uppercase(), describe(other))),
        },
    }
}

fn ts_arg(v: &Value, f: &str) -> R<Option<i64>> {
    match v {
        Value::Null => Ok(None),
        Value::Ts(t) => Ok(Some(*t)),
        Value::Date(d) => Ok(Some(*d as i64 * 86_400_000_000)),
        Value::Text(_) => match fit(v, &Type::Timestamp) {
            Ok(Value::Ts(t)) => Ok(Some(t)),
            _ => refuse(format!("{}() needs a date or timestamp, not {}", f.to_uppercase(), describe(v))),
        },
        Value::Json(s) => match r(Json::stored(s))? {
            Json::Str(t) => ts_arg(&Value::Text(t), f),
            _ => refuse(format!("{}() needs a date or timestamp, not {}", f.to_uppercase(), describe(v))),
        },
        other => refuse(format!("{}() needs a date or timestamp, not {}", f.to_uppercase(), other.kind())),
    }
}

const DAY_US: i64 = 86_400_000_000;

/// Add months to a day count, keeping the day of month where it exists and
/// using the last day of the month where it doesn't, as MySQL does.
fn add_months(days: i64, months: i64) -> Option<i64> {
    let (y, m, d) = civil_from_days(days);
    let total = y.checked_mul(12)?.checked_add(m as i64 - 1)?.checked_add(months)?;
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) as u32 + 1);
    let last = (days_from_civil(if nm == 12 { ny + 1 } else { ny }, if nm == 12 { 1 } else { nm + 1 }, 1) - days_from_civil(ny, nm, 1)) as u32;
    Some(days_from_civil(ny, nm, d.min(last)))
}

fn in_range_ts(t: i64) -> bool {
    // 0001-01-01 to 9999-12-31 23:59:59.999999
    (-62_135_596_800_000_000..=253_402_300_799_999_999).contains(&t)
}

impl<'a> Exec<'a> {
    pub fn new(st: &'a State) -> Exec<'a> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0);
        Exec { st, past: None, vals: &[], way: None, now, memo: RefCell::new(BTreeMap::new()), rand: RefCell::new(HashMap::new()), read: std::cell::Cell::new(0), kept_used: std::cell::Cell::new(0), counting: std::cell::Cell::new(false), drive: RefCell::new(None), given: None }
    }

    fn sub(&self, p: &Plan, env: &Env) -> R<Rc<SubResult>> {
        // A subquery's own level sits one below the current row.
        let key: Vec<OrdVal> = p.outer.iter().map(|(d, i)| OrdVal(env.at(d - 1)[*i].clone())).collect();
        if let Some(r) = self.memo.borrow().get(&(p.id, key.clone())) {
            return Ok(Rc::clone(r));
        }
        let rows = self.run_plan(p, Some(env))?;
        let res = Rc::new(SubResult { rows, set: RefCell::new(None) });
        self.memo.borrow_mut().insert((p.id, key), Rc::clone(&res));
        Ok(res)
    }

    /// A value to be looked at only: a column or a constant is lent, not copied.
    fn look<'v>(&self, b: &'v B, env: &'v Env) -> R<Cow<'v, Value>> {
        Ok(match b {
            B::Lit(v) => Cow::Borrowed(v),
            B::Col(d, i) => Cow::Borrowed(&env.at(*d)[*i]),
            _ => Cow::Owned(self.eval(b, env)?),
        })
    }

    pub fn eval(&self, b: &B, env: &Env) -> R<Value> {
        Ok(match b {
            B::Lit(v) => v.clone(),
            B::Param(i) => return fill_value(self.vals, *i),
            B::Col(d, i) => env.at(*d)[*i].clone(),
            B::Rep(x) => unreachable!("Rep is evaluated by the group: {x:?}"),
            B::Neg(x) => match self.eval(x, env)? {
                Value::Int(n) => Value::Int(n.checked_neg().ok_or_else(|| Error::Refused("the result is too large".into()))?),
                Value::Dec { v, s } => Value::Dec { v: -v, s },
                Value::Double(x) => Value::Double(-x),
                other => r(arith(Arith::Sub, &Value::Int(0), &other))?,
            },
            B::Not(x) => match truth(self.eval(x, env)?, "NOT")? {
                Some(t) => Value::Bool(!t),
                None => Value::Null,
            },
            B::Arith(op, a, c) => r(arith(*op, &*self.look(a, env)?, &*self.look(c, env)?))?,
            B::Cmp(op, a, c) => match r(compare(&*self.look(a, env)?, &*self.look(c, env)?))? {
                Some(o) => Value::Bool(cmp_op(op, o)),
                None => Value::Null,
            },
            B::And(a, c) => {
                let x = truth(self.eval(a, env)?, "AND")?;
                if x == Some(false) {
                    return Ok(Value::Bool(false));
                }
                match (x, truth(self.eval(c, env)?, "AND")?) {
                    (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                }
            }
            B::Or(a, c) => {
                let x = truth(self.eval(a, env)?, "OR")?;
                if x == Some(true) {
                    return Ok(Value::Bool(true));
                }
                match (x, truth(self.eval(c, env)?, "OR")?) {
                    (_, Some(true)) => Value::Bool(true),
                    (Some(false), Some(false)) => Value::Bool(false),
                    _ => Value::Null,
                }
            }
            B::IsNull(x, neg) => Value::Bool(self.look(x, env)?.is_null() != *neg),
            B::InList(x, l, neg) => {
                let v = self.look(x, env)?;
                let mut unknown = v.is_null();
                for item in l {
                    match r(compare(&*v, &*self.look(item, env)?))? {
                        Some(Ordering::Equal) => return Ok(Value::Bool(!neg)),
                        None => unknown = true,
                        _ => {}
                    }
                }
                if unknown { Value::Null } else { Value::Bool(*neg) }
            }
            B::Between(x, lo, hi, neg) => {
                let v = self.look(x, env)?;
                let a = r(compare(&*v, &*self.look(lo, env)?))?.map(|o| o != Ordering::Less);
                let c = r(compare(&*v, &*self.look(hi, env)?))?.map(|o| o != Ordering::Greater);
                match (a, c) {
                    (Some(false), _) | (_, Some(false)) => Value::Bool(*neg),
                    (Some(true), Some(true)) => Value::Bool(!neg),
                    _ => Value::Null,
                }
            }
            B::Like(x, p, neg) => match (&*self.look(x, env)?, &*self.look(p, env)?) {
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                (Value::Text(s) | Value::Json(s), Value::Text(p) | Value::Json(p)) => Value::Bool(crate::db::like(s, p) != *neg),
                (a, _) => return refuse(format!("LIKE works on text, not {}", a.kind())),
            },
            B::Case(operand, whens, els) => {
                let o = match operand {
                    Some(o) => Some(self.eval(o, env)?),
                    None => None,
                };
                for (c, v) in whens {
                    let hit = match &o {
                        Some(o) => r(compare(o, &self.eval(c, env)?))? == Some(Ordering::Equal),
                        None => truth(self.eval(c, env)?, "WHEN")? == Some(true),
                    };
                    if hit {
                        return self.eval(v, env);
                    }
                }
                match els {
                    Some(e) => self.eval(e, env)?,
                    None => Value::Null,
                }
            }
            B::Cast(x, t) => cast(&self.eval(x, env)?, t)?,
            B::Func(f, args) => self.func(f, args, env)?,
            B::Sub(p) => {
                let res = self.sub(p, env)?;
                match res.rows.len() {
                    0 => Value::Null,
                    1 => res.rows[0][0].clone(),
                    n => return refuse(format!("a subquery used as a value gave {n} rows; it must give at most one")),
                }
            }
            B::InSub(x, p, neg) => {
                let v = self.eval(x, env)?;
                let res = self.sub(p, env)?;
                if res.set.borrow().is_none() {
                    let mut set = BTreeSet::new();
                    let mut nulls = false;
                    for row in &res.rows {
                        if row[0].is_null() {
                            nulls = true;
                        } else {
                            set.insert(OrdVal(row[0].clone()));
                        }
                    }
                    *res.set.borrow_mut() = Some((set, nulls));
                }
                let guard = res.set.borrow();
                let (set, nulls) = guard.as_ref().unwrap();
                if res.rows.is_empty() {
                    Value::Bool(*neg)
                } else if v.is_null() {
                    Value::Null
                } else if set.contains(&OrdVal(v.clone())) || set.iter().any(|x| matches!(compare(&v, &x.0), Ok(Some(Ordering::Equal)))) {
                    Value::Bool(!neg)
                } else if *nulls {
                    Value::Null
                } else {
                    Value::Bool(*neg)
                }
            }
            B::Exists(p, neg) => {
                let res = self.sub(p, env)?;
                Value::Bool(res.rows.is_empty() == *neg)
            }
        })
    }

    fn func(&self, f: &str, args: &[B], env: &Env) -> R<Value> {
        // Functions that don't look at every value.
        match f {
            "coalesce" => {
                for a in args {
                    let v = self.eval(a, env)?;
                    if !v.is_null() {
                        return Ok(v);
                    }
                }
                return Ok(Value::Null);
            }
            "ifnull" => {
                let v = self.eval(&args[0], env)?;
                return if v.is_null() { self.eval(&args[1], env) } else { Ok(v) };
            }
            "if" => {
                return if truth(self.eval(&args[0], env)?, "IF()")? == Some(true) { self.eval(&args[1], env) } else { self.eval(&args[2], env) };
            }
            _ if f.starts_with("json_") => {
                let v: Vec<Value> = args.iter().map(|a| self.eval(a, env)).collect::<R<_>>()?;
                return r(json::call(f, &v));
            }
            "_enum" => {
                let v = self.eval(&args[0], env)?;
                return Ok(if v.is_null() { v } else { Value::Int(args[1..].iter().position(|a| matches!(a, B::Lit(x) if *x == v)).map_or(0, |i| i as i64 + 1)) });
            }
            "_json" => {
                let v = self.eval(&args[0], env)?;
                return Ok(match (&v, &args[1]) {
                    (Value::Json(_), _) => v,
                    (Value::Bool(b), B::Lit(Value::Bool(false))) => Json::of(&Value::Int(*b as i64)).value_of(),
                    _ => Json::of(&v).value_of(),
                });
            }
            "now" => {
                // NOW() is to the second and NOW(n) to n digits of it, as in MySQL.
                let mut digits = 0u32;
                if let Some(a) = args.first() {
                    match int_arg(&self.eval(a, env)?, f)? {
                        Some(n @ 0..=6) => digits = n as u32,
                        _ => return refuse("NOW() takes 0 to 6 digits of fraction"),
                    }
                }
                let step = 10i64.pow(6 - digits);
                return Ok(Value::Ts(self.now - self.now.rem_euclid(step)));
            }
            "curdate" => return Ok(Value::Date(self.now.div_euclid(DAY_US) as i32)),
            "_win" => {
                let B::Lit(Value::Int(j)) = args[0] else { unreachable!() };
                return Ok(env.row[env.row.len() - 1 - j as usize].clone());
            }
            "rand" => {
                // MySQL's generator: RAND(n) gives its sequence for n, one value
                // a call; RAND() starts somewhere new each statement.
                let seed = match args.first() {
                    Some(a) => match int_arg(&self.eval(a, env)?, f)? {
                        Some(n) => Some(n),
                        None => Some(0),
                    },
                    None => None,
                };
                let mut states = self.rand.borrow_mut();
                let st = states.entry((args.as_ptr() as usize, seed)).or_insert_with(|| match seed {
                    Some(n) => {
                        let n = n as u32 as u64;
                        ((n.wrapping_mul(0x10001).wrapping_add(55_555_555) & 0xFFFF_FFFF) % RAND_MAX, (n.wrapping_mul(0x1000_0001) & 0xFFFF_FFFF) % RAND_MAX)
                    }
                    None => {
                        let k = RAND_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let h = crate::sha256::sha256(&[self.now.to_le_bytes(), k.to_le_bytes(), (std::process::id() as u64).to_le_bytes()].concat());
                        (u64::from_le_bytes(h[..8].try_into().unwrap()) % RAND_MAX, u64::from_le_bytes(h[8..16].try_into().unwrap()) % RAND_MAX)
                    }
                });
                st.0 = (st.0 * 3 + st.1) % RAND_MAX;
                st.1 = (st.0 + st.1 + 33) % RAND_MAX;
                return Ok(Value::Double(st.0 as f64 / RAND_MAX as f64));
            }
            "database" => return Ok(Value::Text(self.st.name.clone().unwrap_or_else(|| "beenga".into()))),
            "_setvar" | "_getvar" => {
                let B::Lit(Value::Text(name)) = &args[0] else { return refuse("a variable's name is missing") };
                if f == "_getvar" {
                    return Ok(LIVE_VARS.with(|m| m.borrow().get(name).cloned().unwrap_or(Value::Null)));
                }
                let v = self.eval(&args[1], env)?;
                LIVE_VARS.with(|m| m.borrow_mut().insert(name.clone(), v.clone()));
                return Ok(v);
            }
            "uuid" => {
                // Random (version 4). MySQL's are version 1, made from the time and the machine.
                let k = RAND_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut h = crate::sha256::sha256(&[self.now.to_le_bytes(), k.to_le_bytes(), (std::process::id() as u64).to_le_bytes()].concat());
                h[6] = (h[6] & 0x0f) | 0x40;
                h[8] = (h[8] & 0x3f) | 0x80;
                let x: String = h[..16].iter().map(|b| format!("{b:02x}")).collect();
                return Ok(Value::Text(format!("{}-{}-{}-{}-{}", &x[..8], &x[8..12], &x[12..16], &x[16..20], &x[20..32])));
            }
            _ => {}
        }
        // A number in JSON is that number to any function here.
        let plain = |v: Value| match &v {
            Value::Json(s) => match Json::stored(s).ok().and_then(|j| j.scalar()) {
                Some(n @ (Value::Int(_) | Value::Dec { .. } | Value::Double(_))) => n,
                _ => v,
            },
            _ => v,
        };
        let v: Vec<Value> = args.iter().map(|a| self.eval(a, env).map(plain)).collect::<R<_>>()?;
        let up = f.to_uppercase();
        // Most functions give NULL for any NULL.
        let null_in = v.iter().any(|x| x.is_null());
        if null_in && !matches!(f, "concat_ws" | "nullif" | "greatest" | "least") {
            return Ok(Value::Null);
        }
        let text = |i: usize| -> R<String> { Ok(text_arg(&v[i])?.unwrap_or_default()) };
        let int = |i: usize| -> R<i64> { Ok(int_arg(&v[i], f)?.unwrap_or(0)) };
        let ts = |i: usize| -> R<i64> { Ok(ts_arg(&v[i], f)?.unwrap_or(0)) };
        Ok(match f {
            "_scale" => widen(v[0].clone(), int(1)? as u8),
            "_text" => match &v[0] {
                Value::Int(_) | Value::Dec { .. } | Value::Double(_) => Value::Text(v[0].to_string()),
                Value::Bool(b) => Value::Text(if *b { "1" } else { "0" }.into()),
                other => other.clone(),
            },
            "nullif" => match compare(&v[0], &v[1]) {
                Ok(Some(Ordering::Equal)) => Value::Null,
                Ok(_) => v[0].clone(),
                Err(m) => return refuse(m),
            },
            "concat" => Value::Text((0..v.len()).map(text).collect::<R<Vec<_>>>()?.concat()),
            "concat_ws" => {
                if v[0].is_null() {
                    return Ok(Value::Null);
                }
                let sep = text(0)?;
                let parts: Vec<String> = (1..v.len()).filter(|i| !v[*i].is_null()).map(text).collect::<R<_>>()?;
                Value::Text(parts.join(&sep))
            }
            "lower" => Value::Text(text(0)?.to_lowercase()),
            "upper" => Value::Text(text(0)?.to_uppercase()),
            "length" => Value::Int(text(0)?.len() as i64),
            "char_length" => Value::Int(text(0)?.chars().count() as i64),
            "substring" => {
                let s: Vec<char> = text(0)?.chars().collect();
                let n = s.len() as i64;
                let pos = int(1)?;
                // Counted from 1; a negative start counts from the end; 0 gives ''.
                let start = if pos > 0 { pos - 1 } else if pos < 0 { n + pos } else { return Ok(Value::Text(String::new())) };
                if start < 0 || start >= n {
                    return Ok(Value::Text(String::new()));
                }
                let len = if v.len() == 3 { int(2)?.max(0) } else { n };
                Value::Text(s[start as usize..(start.saturating_add(len)).min(n) as usize].iter().collect())
            }
            "trim" | "ltrim" | "rtrim" => {
                let s = text(0)?;
                let pat = if v.len() == 2 { text(1)? } else { " ".into() };
                if pat.is_empty() {
                    return Ok(Value::Text(s));
                }
                let mut out: &str = &s;
                if f != "rtrim" {
                    while let Some(rest) = out.strip_prefix(pat.as_str()) {
                        out = rest;
                    }
                }
                if f != "ltrim" {
                    while let Some(rest) = out.strip_suffix(pat.as_str()) {
                        out = rest;
                    }
                }
                Value::Text(out.to_string())
            }
            "replace" => {
                let (s, from, to) = (text(0)?, text(1)?, text(2)?);
                Value::Text(if from.is_empty() { s } else { s.replace(&from, &to) })
            }
            "left" | "right" => {
                let s: Vec<char> = text(0)?.chars().collect();
                let n = (int(1)?.max(0) as usize).min(s.len());
                Value::Text(if f == "left" { s[..n].iter().collect() } else { s[s.len() - n..].iter().collect() })
            }
            "lpad" | "rpad" => {
                let s: Vec<char> = text(0)?.chars().collect();
                let n = int(1)?;
                let pad: Vec<char> = text(2)?.chars().collect();
                if n < 0 {
                    return Ok(Value::Null);
                }
                let n = n as usize;
                if n > 1 << 24 {
                    return refuse(format!("{up}() would make text longer than 16 MB"));
                }
                if s.len() >= n {
                    return Ok(Value::Text(s[..n].iter().collect()));
                }
                if pad.is_empty() {
                    return Ok(Value::Null);
                }
                let fill: String = pad.iter().cycle().take(n - s.len()).collect();
                let s: String = s.iter().collect();
                Value::Text(if f == "lpad" { fill + &s } else { s + &fill })
            }
            "repeat" => {
                let s = text(0)?;
                let n = int(1)?.max(0) as usize;
                if s.len().saturating_mul(n) > 1 << 24 {
                    return refuse("REPEAT() would make text longer than 16 MB");
                }
                Value::Text(s.repeat(n))
            }
            "reverse" => Value::Text(text(0)?.chars().rev().collect()),
            "instr" => {
                let (s, sub) = (text(0)?, text(1)?);
                Value::Int(match s.find(&sub) {
                    Some(b) => s[..b].chars().count() as i64 + 1,
                    None => 0,
                })
            }
            // INSTR the other way round, and from a place on.
            "locate" => {
                let (sub, s) = (text(0)?, text(1)?);
                let from = match v.get(2) {
                    Some(p) => match r(fit(p, &Type::Int { bits: 64, unsigned: false }))? {
                        Value::Int(n) => n,
                        _ => return Ok(Value::Null),
                    },
                    None => 1,
                };
                // Where that character begins; one past the last is a place too.
                let start = if from < 1 { None } else { s.char_indices().map(|(i, _)| i).chain([s.len()]).nth(from as usize - 1) };
                Value::Int(match start.and_then(|b| s[b..].find(&sub).map(|i| b + i)) {
                    Some(b) => s[..b].chars().count() as i64 + 1,
                    None => 0,
                })
            }
            "abs" => match &v[0] {
                Value::Int(n) => Value::Int(n.checked_abs().ok_or_else(|| Error::Refused("the result is too large".into()))?),
                Value::Dec { v, s } => Value::Dec { v: v.abs(), s: *s },
                Value::Double(x) => Value::Double(x.abs()),
                other => {
                    let n = r(arith(Arith::Add, other, &Value::Int(0)))?;
                    return self.func(f, &[B::Lit(n)], env);
                }
            },
            "sign" => match r(compare(&v[0], &Value::Int(0)))? {
                Some(o) => Value::Int(o as i64),
                None => Value::Null,
            },
            "ceil" | "floor" => {
                let n = r(arith(Arith::Add, &v[0], &Value::Int(0)))?;
                match n {
                    Value::Int(_) => n,
                    Value::Dec { v: x, s } => {
                        let p = pow10(s).unwrap();
                        let (q, rem) = (x / p, x % p);
                        let q = if f == "ceil" && rem > 0 { q + 1 } else if f == "floor" && rem < 0 { q - 1 } else { q };
                        match i64::try_from(q) {
                            Ok(i) => Value::Int(i),
                            Err(_) => Value::Dec { v: q, s: 0 },
                        }
                    }
                    Value::Double(x) => Value::Double(if f == "ceil" { x.ceil() } else { x.floor() }),
                    _ => unreachable!(),
                }
            }
            "round" => r(round(&v[0], if v.len() == 2 { int(1)? } else { 0 }))?,
            "truncate" => {
                let n = int(1)?;
                match r(arith(Arith::Add, &v[0], &Value::Int(0)))? {
                    Value::Int(x) if n >= 0 => Value::Int(x),
                    Value::Double(x) => {
                        let p = 10f64.powi(n.clamp(-308, 308) as i32);
                        Value::Double((x * p).trunc() / p)
                    }
                    other => {
                        let (x, s) = match other {
                            Value::Int(x) => (x as i128, 0u8),
                            Value::Dec { v, s } => (v, s),
                            _ => unreachable!(),
                        };
                        if n >= s as i64 {
                            Value::Dec { v: x, s }
                        } else {
                            let drop = (s as i64 - n).min(MAX_PRECISION as i64) as u8;
                            let p = pow10(drop).ok_or_else(|| Error::Refused("the result is too large".into()))?;
                            let q = x / p;
                            if n >= 0 {
                                Value::Dec { v: q, s: n as u8 }
                            } else {
                                Value::Dec { v: q.checked_mul(pow10((-n) as u8).unwrap_or(0)).ok_or_else(|| Error::Refused("the result is too large".into()))?, s: 0 }
                            }
                        }
                    }
                }
            }
            "mod" => r(arith(Arith::Rem, &v[0], &v[1]))?,
            "div" => {
                // Whole-number division, toward zero.
                let q = r(arith(Arith::Div, &v[0], &v[1]))?;
                match q {
                    Value::Dec { v: x, s } => {
                        let w = x / pow10(s).unwrap();
                        Value::Int(i64::try_from(w).map_err(|_| Error::Refused("the result is too large".into()))?)
                    }
                    Value::Double(x) => {
                        let t = x.trunc();
                        if t.abs() < 9.2e18 { Value::Int(t as i64) } else { return refuse("the result is too large") }
                    }
                    other => other,
                }
            }
            "power" | "sqrt" => {
                let x = match fit(&v[0], &Type::Double) {
                    Ok(Value::Double(x)) => x,
                    _ => return refuse(format!("{up}() needs a number, not {}", describe(&v[0]))),
                };
                let y = if f == "power" {
                    match fit(&v[1], &Type::Double) {
                        Ok(Value::Double(y)) => x.powf(y),
                        _ => return refuse(format!("POWER() needs a number, not {}", describe(&v[1]))),
                    }
                } else if x < 0.0 {
                    return Ok(Value::Null);
                } else {
                    x.sqrt()
                };
                if !y.is_finite() {
                    return refuse(format!("{up}() gives a result too large to hold"));
                }
                Value::Double(y)
            }
            "greatest" | "least" => {
                if null_in {
                    return Ok(Value::Null);
                }
                let mut best = v[0].clone();
                for x in &v[1..] {
                    let o = r(compare(x, &best))?.unwrap();
                    if (f == "greatest" && o == Ordering::Greater) || (f == "least" && o == Ordering::Less) {
                        best = x.clone();
                    }
                }
                best
            }
            "year" | "quarter" | "month" | "day" | "dayofyear" | "dayofweek" => {
                let t = ts(0)?;
                let days = t.div_euclid(DAY_US);
                let (y, m, d) = civil_from_days(days);
                Value::Int(match f {
                    "year" => y,
                    "quarter" => (m as i64 - 1) / 3 + 1,
                    "month" => m as i64,
                    "day" => d as i64,
                    "dayofyear" => days - days_from_civil(y, 1, 1) + 1,
                    // 1 is Sunday, as in MySQL. 1970-01-01 was a Thursday.
                    _ => (days + 4).rem_euclid(7) + 1,
                })
            }
            "hour" | "minute" | "second" | "microsecond" => {
                let t = ts(0)?.rem_euclid(DAY_US);
                Value::Int(match f {
                    "hour" => t / 3_600_000_000,
                    "minute" => t / 60_000_000 % 60,
                    "second" => t / 1_000_000 % 60,
                    _ => t % 1_000_000,
                })
            }
            "date" => Value::Date(ts(0)?.div_euclid(DAY_US) as i32),
            "timestampdiff" => {
                // b - a in whole units, toward zero. Months count only when the
                // day and time of b have reached those of a, as in MySQL.
                let unit = text(0)?;
                let (a, b) = (ts(1)?, ts(2)?);
                let per: i64 = match unit.as_str() {
                    "microsecond" => 1,
                    "second" => 1_000_000,
                    "minute" => 60_000_000,
                    "hour" => 3_600_000_000,
                    "day" => DAY_US,
                    "week" => 7 * DAY_US,
                    "month" | "quarter" | "year" => 0,
                    u => return refuse(format!("{u} isn't a unit TIMESTAMPDIFF takes")),
                };
                if per > 0 {
                    Value::Int((b - a) / per)
                } else {
                    let (ya, ma, da) = civil_from_days(a.div_euclid(DAY_US));
                    let (yb, mb, db) = civil_from_days(b.div_euclid(DAY_US));
                    let mut months = (yb - ya) * 12 + mb as i64 - ma as i64;
                    let rest_a = (da, a.rem_euclid(DAY_US));
                    let rest_b = (db, b.rem_euclid(DAY_US));
                    if months > 0 && rest_b < rest_a {
                        months -= 1;
                    } else if months < 0 && rest_b > rest_a {
                        months += 1;
                    }
                    Value::Int(match unit.as_str() {
                        "month" => months,
                        "quarter" => months / 3,
                        _ => months / 12,
                    })
                }
            }
            "datediff" => Value::Int(ts(0)?.div_euclid(DAY_US) - ts(1)?.div_euclid(DAY_US)),
            "date_add" => {
                let n = int(1)?;
                let unit = text(2)?;
                let is_date = matches!(v[0], Value::Date(_)) || matches!(&v[0], Value::Text(t) if crate::types::parse_date(t).is_some());
                let t = ts(0)?;
                let out = match unit.as_str() {
                    "month" | "quarter" | "year" => {
                        let months = n.checked_mul(match unit.as_str() {
                            "month" => 1,
                            "quarter" => 3,
                            _ => 12,
                        });
                        let days = months.and_then(|m| add_months(t.div_euclid(DAY_US), m));
                        days.and_then(|d| d.checked_mul(DAY_US)).and_then(|x| x.checked_add(t.rem_euclid(DAY_US)))
                    }
                    u => {
                        let per: i64 = match u {
                            "microsecond" => 1,
                            "second" => 1_000_000,
                            "minute" => 60_000_000,
                            "hour" => 3_600_000_000,
                            "day" => DAY_US,
                            "week" => 7 * DAY_US,
                            _ => return refuse(format!("{u} isn't a unit DATE_ADD takes")),
                        };
                        n.checked_mul(per).and_then(|d| t.checked_add(d))
                    }
                };
                let Some(out) = out.filter(|x| in_range_ts(*x)) else { return refuse("the date is out of range (0001-01-01 to 9999-12-31)") };
                let whole_days = matches!(unit.as_str(), "day" | "week" | "month" | "quarter" | "year");
                if is_date && whole_days { Value::Date(out.div_euclid(DAY_US) as i32) } else { Value::Ts(out) }
            }
            _ => return refuse(format!("{up}() isn't a function this engine has yet")),
        })
    }

    // ---- Reading tables ----

    /// The ids a scan's access gives: a superset of the rows its conditions
    /// select, or None for every row.
    fn candidates(&self, sc: &Scan, access: &Access, env: &Env) -> R<Option<Cand<'_>>> {
        let ids = &self.st.ids[&sc.tag];
        // A value from JSON looks for what it holds: the condition itself,
        // checked on each row found, knows that JSON's "5" isn't 5.
        let held = |v: Value| -> Option<Value> {
            match &v {
                Value::Json(s) => Json::stored(s).ok()?.scalar(),
                _ => Some(v),
            }
        };
        let id_of = |v: &Value| -> Option<u64> {
            match fit(v, &crate::db::ID_TYPE) {
                Ok(Value::Int(n)) => Some(n as u64),
                _ => None,
            }
        };
        Ok(match access {
            Access::All => None,
            Access::Id(k) => {
                let v = self.eval(k, env)?;
                if v.is_null() {
                    Some(Cand::Ids(Vec::new()))
                } else {
                    id_of(&v).map(|id| {
                        self.note(|s| {
                            s.rows.insert((sc.tag, id));
                        });
                        Cand::Ids(ids.contains_key(&id).then_some(id).into_iter().collect())
                    })
                }
            }
            Access::Ids(list) => {
                let mut out = BTreeSet::new();
                for k in list {
                    let v = self.eval(k, env)?;
                    if v.is_null() {
                        continue;
                    }
                    match id_of(&v) {
                        Some(id) => {
                            self.note(|s| {
                                s.rows.insert((sc.tag, id));
                            });
                            if ids.contains_key(&id) {
                                out.insert(id);
                            }
                        }
                        None => return Ok(None),
                    }
                }
                Some(Cand::Ids(out.into_iter().collect()))
            }
            Access::Owner(d, k) => {
                let v = self.eval(k, env)?;
                if v.is_null() {
                    return Ok(Some(Cand::Ids(Vec::new())));
                }
                let Some(pid) = id_of(&v) else { return Ok(None) };
                Some(Cand::Rows(self.owned_by(sc, *d, pid)))
            }
            Access::Spans { index: None, spans } => {
                self.note_scan(sc);
                let mut found = Vec::new();
                for s in spans {
                    match self.id_span(s, env)? {
                        Ok(Some(x)) => found.push(x),
                        Ok(None) => {}
                        Err(()) => return Ok(None),
                    }
                }
                if let ([(lo, hi)], true) = (found.as_slice(), self.st.lies_alone(sc.tag)) {
                    let n = if self.counting.get() { ids.range(*lo..=*hi).count() } else { 0 };
                    return Ok(Some(Cand::Run(*lo, *hi, n)));
                }
                let mut out = Vec::new();
                for (lo, hi) in found {
                    for (id, _) in ids.range(lo..=hi) {
                        out.push(*id);
                        if self.too_many(sc, out.len()) {
                            return Ok(None);
                        }
                    }
                }
                out.sort_unstable();
                out.dedup();
                Some(Cand::Ids(out))
            }
            Access::Spans { index: Some(name), spans } => {
                self.note_scan(sc);
                let ix = self.st.indexes[&sc.tag].iter().find(|i| &i.name == name).unwrap();
                self.st.fresh_index(sc.tag, ix)?;
                let ty = &sc.types[sc.srcs.iter().position(|s| *s == ix.srcs[0]).unwrap()];
                let held = self.held(sc, ix);
                if let (Some(places), Some(runs)) = (&held, self.runs_of(sc, ix, env)?) {
                    let mut read = Vec::new();
                    self.walk_runs(ix, &runs, &mut |entry| read.push((entry.1, from_entry(places, entry))))?;
                    read.sort_unstable_by_key(|(id, _)| *id);
                    return Ok(Some(Cand::Read(read, true)));
                }
                let (mut out, mut read) = (Vec::new(), Vec::new());
                'spans: for (lo, hi) in spans {
                    let mut ends = [None, None];
                    for (end, k) in ends.iter_mut().zip([lo, hi]) {
                        let Some(k) = k else { continue };
                        let v = self.eval(k, env)?;
                        // Nothing is equal to NULL, above it or below it.
                        if v.is_null() {
                            continue 'spans;
                        }
                        // As for one range (`Access::Index`): JSON has an order
                        // of its own, and a value the column can't hold still
                        // compares with those it can.
                        if matches!(v, Value::Json(_)) {
                            return Ok(None);
                        }
                        match fit(&v, ty) {
                            Ok(x) => *end = Some(OrdVal(x)),
                            Err(_) => return Ok(None),
                        }
                    }
                    let [l, h] = ends;
                    for (entry, _) in ix.map.range((l.into_iter().collect::<Entry>(), 0)..) {
                        if h.as_ref().is_some_and(|h| entry.0[0] > *h) {
                            break;
                        }
                        if let Some(places) = &held {
                            self.st.tick()?;
                            read.push((entry.1, from_entry(places, &entry)));
                            continue;
                        }
                        out.push(entry.1);
                        if self.too_many(sc, out.len()) {
                            return Ok(None);
                        }
                    }
                }
                if held.is_some() {
                    read.sort_by_key(|(id, _)| *id);
                    read.dedup_by_key(|(id, _)| *id);
                    return Ok(Some(Cand::Read(read, false)));
                }
                // By id, as from the table itself, and a row in two spans once.
                out.sort_unstable();
                out.dedup();
                Some(Cand::Ids(out))
            }
            Access::Index { name, eq, lo, hi } => {
                // An index read waits for any change to the table.
                self.note_scan(sc);
                let ix = self.st.indexes[&sc.tag].iter().find(|i| &i.name == name).unwrap();
                self.st.fresh_index(sc.tag, ix)?;
                let place = |n: usize| sc.srcs.iter().position(|s| *s == ix.srcs[n]).unwrap();
                let mut prefix = Vec::new();
                for (n, k) in eq.iter().enumerate() {
                    let v = self.eval(k, env)?;
                    if v.is_null() {
                        return Ok(Some(Cand::Ids(Vec::new())));
                    }
                    let Some(v) = held(v) else { return Ok(None) };
                    match fit(&v, &sc.types[place(n)]) {
                        Ok(x) => prefix.push(OrdVal(x)),
                        Err(_) => return Ok(None),
                    }
                }
                enum Bound {
                    Open,
                    At(OrdVal),
                    /// NULL: nothing is above or below it.
                    Null,
                    /// A value the column's type can't hold (-1 for an unsigned
                    /// column, 1.5 for a whole number, a number past its range):
                    /// it still compares with the column's values, so the index
                    /// can't find the rows; read every row and let the condition pick.
                    Outside,
                }
                let bound = |k: &Option<B>| -> R<Bound> {
                    let Some(k) = k else { return Ok(Bound::Open) };
                    let v = self.eval(k, env)?;
                    if v.is_null() {
                        return Ok(Bound::Null);
                    }
                    // JSON puts every string after every number, which an index doesn't.
                    if matches!(v, Value::Json(_)) {
                        return Ok(Bound::Outside);
                    }
                    Ok(match fit(&v, &sc.types[place(eq.len())]) {
                        Ok(x) => Bound::At(OrdVal(x)),
                        Err(_) => Bound::Outside,
                    })
                };
                let (l, h) = match (bound(lo)?, bound(hi)?) {
                    (Bound::Null, _) | (_, Bound::Null) => return Ok(Some(Cand::Ids(Vec::new()))),
                    (Bound::Outside, _) | (_, Bound::Outside) => return Ok(None),
                    (l, h) => (
                        match l {
                            Bound::At(x) => Some(x),
                            _ => None,
                        },
                        match h {
                            Bound::At(x) => Some(x),
                            _ => None,
                        },
                    ),
                };
                let mut start = prefix.clone();
                if let Some(l) = &l {
                    start.push(l.clone());
                }
                let held = self.held(sc, ix);
                let (mut out, mut read) = (Vec::new(), Vec::new());
                for (entry, _) in ix.map.range((Entry::from(start), 0)..) {
                    let key = &entry.0;
                    if key[..prefix.len()] != prefix[..] {
                        break;
                    }
                    if let Some(h) = &h {
                        if key[prefix.len()] > *h {
                            break;
                        }
                    }
                    match &held {
                        Some(places) => {
                            self.st.tick()?;
                            read.push((entry.1, from_entry(places, &entry)));
                        }
                        None => out.push(entry.1),
                    }
                }
                Some(if held.is_some() { Cand::Read(read, false) } else { Cand::Ids(out) })
            }
        })
    }

    /// The runs of whole numbers in an index's first column that a scan's only
    /// condition asks for, in order and none touching another, where they say
    /// all of it: every entry in one of them passes, and no other does.
    fn runs_of(&self, sc: &Scan, ix: &crate::db::Index, env: &Env) -> R<Option<Vec<(i64, i64)>>> {
        let [f] = sc.filters.as_slice() else { return Ok(None) };
        if !spans_say_all(f) {
            return Ok(None);
        }
        let Some((col, spans)) = spans_of(f) else { return Ok(None) };
        if sc.srcs[col] != ix.srcs[0] || !matches!(sc.types[col], Type::Int { .. }) {
            return Ok(None);
        }
        let mut runs = Vec::with_capacity(spans.len());
        for (lo, hi) in &spans {
            let (Some(lo), Some(hi)) = (lo, hi) else { return Ok(None) };
            match (self.eval(lo, env)?, self.eval(hi, env)?) {
                (Value::Int(a), Value::Int(b)) if a <= b => runs.push((a, b)),
                // An empty span, and one with an end of NULL, hold nothing.
                (Value::Int(_) | Value::Null, Value::Int(_) | Value::Null) => {}
                _ => return Ok(None),
            }
        }
        runs.sort_unstable();
        let mut out: Vec<(i64, i64)> = Vec::with_capacity(runs.len());
        for (a, b) in runs {
            match out.last_mut() {
                Some(l) if a <= l.1.saturating_add(1) => l.1 = l.1.max(b),
                _ => out.push((a, b)),
            }
        }
        Ok(Some(out))
    }

    /// Show `f` every entry of an index in some runs, where it lies.
    fn walk_runs(&self, ix: &crate::db::Index, runs: &[(i64, i64)], f: &mut dyn FnMut(&(Entry, u64))) -> R<()> {
        let mut late = Ok(());
        for (a, b) in runs {
            ix.map.for_each_in((Entry::One(OrdVal(Value::Int(*a))), 0).., &mut |entry, _| {
                if !matches!(entry.0[0].0, Value::Int(n) if n <= *b) {
                    return false;
                }
                late = self.st.tick();
                f(entry);
                late.is_ok()
            });
            std::mem::replace(&mut late, Ok(()))?;
        }
        Ok(())
    }

    /// The one row of a query that only counts the rows an index's runs hold,
    /// laid out as `group` gives it: the entries are counted, and nothing is read.
    fn counted(&self, sp: &SelPlan, up: Option<&Env>) -> R<Option<Rows>> {
        // With its rows given, there is no index to look in.
        if self.given.is_some() {
            return Ok(None);
        }
        let Some((sc, ix)) = counts(self.st, sp).filter(|(sc, _)| self.past_of(sc.tag).is_none()) else { return Ok(None) };
        self.st.fresh_index(sc.tag, ix)?;
        let Some(runs) = self.runs_of(sc, ix, &Env { row: &[], up })? else { return Ok(None) };
        self.note_scan(sc);
        let mut n = 0;
        self.walk_runs(ix, &runs, &mut |_| n += 1)?;
        self.read.set(self.read.get() + n as u64);
        let g = sp.group.as_ref().expect("it counts");
        let mut row = vec![Value::Null; g.width];
        row.extend(g.aggs.iter().map(|_| Value::Int(n)));
        Ok(Some(vec![row]))
    }

    /// Where an index's entries hold each value a scan reads: for each of its
    /// columns None (not read), or the place in an entry, past its values for
    /// the id. None if the query reads anything an entry doesn't hold. Types
    /// where two equal values may differ (0 and -0 in a DOUBLE) are left out,
    /// to be safe: no way was found to store one over the other.
    fn held(&self, sc: &Scan, ix: &crate::db::Index) -> Option<Vec<Option<usize>>> {
        let need = sc.need.as_ref()?;
        let one = |((s, ty), needed): ((&Src, &Type), &bool)| match s {
            _ if !needed => Some(None),
            Src::Id => Some(Some(ix.srcs.len())),
            Src::Col(_) if !matches!(ty, Type::Int { .. } | Type::Bool | Type::Text { .. } | Type::Date | Type::Timestamp) => None,
            s => ix.srcs.iter().position(|x| x == s).map(Some),
        };
        sc.srcs.iter().zip(sc.types.iter()).zip(need.iter()).map(one).collect()
    }

    /// The ids a span allows, first and last. Ok(None): none. Err: it can't be
    /// said (a value the id's type can't hold), and every row must be asked.
    fn id_span(&self, (lo, hi): &Span, env: &Env) -> R<Result<Option<(u64, u64)>, ()>> {
        let mut out = [0, u64::MAX];
        for (n, k) in [lo, hi].into_iter().enumerate() {
            let Some(k) = k else { continue };
            let v = self.eval(k, env)?;
            out[n] = match v {
                Value::Null => return Ok(Ok(None)),
                Value::Int(x @ 0..) => x as u64,
                // Every id is above it.
                Value::Int(_) if n == 0 => 0,
                Value::Int(_) => return Ok(Ok(None)),
                Value::Json(_) => return Ok(Err(())),
                v => match fit(&v, &crate::db::ID_TYPE) {
                    Ok(Value::Int(x @ 0..)) => x as u64,
                    _ => return Ok(Err(())),
                },
            };
        }
        Ok(Ok((out[0] <= out[1]).then_some((out[0], out[1]))))
    }

    /// So many rows found one by one that reading the whole table, in the
    /// order it lies, is the better way.
    fn too_many(&self, sc: &Scan, found: usize) -> bool {
        found > 1000 && found % 256 == 0 && found as u64 > self.st.ids[&sc.tag].len() / 4
    }

    /// The rows of a scan's table owned by one row of the owner `d` levels
    /// from the top, in id order, taken as the walk passes them.
    fn owned_by(&self, sc: &Scan, d: usize, pid: u64) -> Vec<(Cow<'_, Key>, Cow<'_, Row>)> {
        let t = self.st.table_of_tag(sc.tag).unwrap();
        let up_kept = self.st.tables.meta(t);
        let up = &up_kept.chain;
        let owner = &self.st.tables[&up[d]];
        self.note(|s| {
            s.under.insert((owner.tag, pid));
        });
        let Some(pk) = self.st.ids[&owner.tag].get(&pid).map(|k| k.into_owned()) else { return Vec::new() };
        let mut out = Vec::new();
        // Everything a row owns is stored right after it.
        for (k, row) in self.st.rows.range(pk.clone()..) {
            if !k.starts_with(&pk) {
                break;
            }
            if k.len() == up.len() + 1 && k.last().unwrap().0 == sc.tag {
                out.push((k, row));
            }
        }
        out.sort_unstable_by_key(|(k, _)| k.last().unwrap().1);
        out
    }

    fn past_of(&self, tag: u32) -> Option<&'a BTreeMap<u64, Option<(&'a Key, &'a Row)>>> {
        self.past.and_then(|p| p.0.get(&tag))
    }

    /// `scan_rows` with others' changes taken away: the rows found that no one
    /// else has changed, and of those changed, each as it was committed, if it
    /// passes. The conditions say all there is to say about which rows are
    /// wanted: how they were looked for only leaves some out sooner. `lot`: only
    /// these ids are wanted now (`top_rows`).
    fn passes(&self, sc: &Scan, vals: &[Value], up: Option<&Env>) -> R<bool> {
        let env = Env { row: vals, up };
        for f in &sc.filters {
            if truth(self.eval(f, &env)?, "a condition")? != Some(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn scan_past(&self, sc: &Scan, ids: Option<Cand<'_>>, lot: Option<&BTreeSet<u64>>, past: &BTreeMap<u64, Option<(&Key, &Row)>>, up: Option<&Env>) -> R<Rows> {
        let all = &self.st.ids[&sc.tag];
        let mut found: Vec<(u64, Vec<Value>)> = Vec::new();
        let mut look = |key: &Key, row: &Row| -> R<()> {
            self.read.set(self.read.get() + 1);
            self.st.tick()?;
            let vals: Vec<Value> = sc.srcs.iter().enumerate().map(|(k, s)| if sc.need.as_ref().is_none_or(|n| n[k]) { read_src(*s, key, row) } else { Value::Null }).collect();
            let env = Env { row: &vals, up };
            for f in &sc.filters {
                if truth(self.eval(f, &env)?, "a condition")? != Some(true) {
                    return Ok(());
                }
            }
            found.push((key.last().expect("a key").1, vals));
            Ok(())
        };
        let mut by_id = |id: u64| -> R<()> {
            if let Some(key) = all.get(&id).filter(|_| !past.contains_key(&id)) {
                look(&key, &self.st.rows.get(&key).expect("every id has its row"))?;
            }
            Ok(())
        };
        let mut held = Vec::new();
        match ids {
            Some(Cand::Read(l, _)) => held = l.into_iter().filter(|(id, _)| !past.contains_key(id)).collect(),
            Some(Cand::Ids(l)) => l.into_iter().try_for_each(&mut by_id)?,
            Some(Cand::Run(lo, hi, _)) => all.range(lo..=hi).try_for_each(|(id, _)| by_id(*id))?,
            Some(Cand::Rows(rows)) => {
                for (key, row) in rows {
                    if !past.contains_key(&key.last().expect("a key").1) {
                        look(&key, &row)?;
                    }
                }
            }
            None => {
                for (key, row) in self.st.table_rows_with(sc.tag, None).1 {
                    if !past.contains_key(&key.last().expect("a key").1) {
                        look(&key, &row)?;
                    }
                }
            }
        }
        for (id, was) in past {
            if let Some((key, row)) = was.filter(|_| lot.is_none_or(|l| l.contains(id))) {
                look(key, row)?;
            }
        }
        drop(look);
        for (id, vals) in held {
            self.read.set(self.read.get() + 1);
            if self.passes(sc, &vals, up)? {
                found.push((id, vals));
            }
        }
        found.sort_by_key(|(id, _)| *id);
        Ok(found.into_iter().map(|(_, vals)| vals).collect())
    }

    fn scan_rows(&self, sc: &Scan, ids: Option<Cand<'_>>, up: Option<&Env>) -> R<Rows> {
        if let Some(p) = self.past_of(sc.tag) {
            return self.scan_past(sc, ids, None, p, up);
        }
        use std::ops::Bound::Included;
        let all = &self.st.ids[&sc.tag];
        let mut out = Vec::new();
        // The stored values the query reads; the rest are never copied.
        let slots = &sc.slots;
        let part = |row: &Row| -> Row {
            let slots = slots.as_ref().expect("only with a list of what is read");
            row.iter().enumerate().map(|(i, v)| if slots.get(i).copied().unwrap_or(false) { v.clone() } else { Value::Null }).collect()
        };
        let part: Option<&dyn Fn(&Row) -> Row> = if slots.is_some() { Some(&part) } else { None };
        let keep = |key: &crate::catalog::Key, row: Cow<'_, Row>| -> R<Option<Vec<Value>>> {
            self.read.set(self.read.get() + 1);
            self.st.tick()?;
            let vals: Vec<Value> = sc.srcs.iter().enumerate().map(|(k, s)| if sc.need.as_ref().is_none_or(|n| n[k]) { read_src(*s, key, &row) } else { Value::Null }).collect();
            let env = Env { row: &vals, up };
            for f in &sc.filters {
                if truth(self.eval(f, &env)?, "a condition")? != Some(true) {
                    return Ok(None);
                }
            }
            Ok(Some(vals))
        };
        // The same for a row looked at where it lies: its values are copied
        // only into the query's row, and a row that doesn't pass leaves its
        // buffer for the next.
        let keep_in_place = |key: &crate::catalog::Key, row: &Row, spare: &mut Vec<Value>| -> R<Option<Vec<Value>>> {
            self.read.set(self.read.get() + 1);
            self.st.tick()?;
            let mut vals = std::mem::take(spare);
            vals.clear();
            vals.extend(sc.srcs.iter().enumerate().map(|(k, s)| if sc.need.as_ref().is_none_or(|n| n[k]) { read_src(*s, key, row) } else { Value::Null }));
            let env = Env { row: &vals, up };
            for f in &sc.filters {
                if truth(self.eval(f, &env)?, "a condition")? != Some(true) {
                    *spare = vals;
                    return Ok(None);
                }
            }
            Ok(Some(vals))
        };
        let run = match &ids {
            Some(Cand::Run(lo, hi, _)) => Some((Included(Key::from([(sc.tag, *lo)])), Included(Key::from([(sc.tag, *hi)])), 1)),
            _ => None,
        };
        match ids {
            None | Some(Cand::Run(..)) => {
                self.note_scan(sc);
                if let Some((lo, hi, depth)) = run.or_else(|| self.st.table_span(sc.tag)) {
                    // Read in key order; given in id order, as by id.
                    let (mut found, mut failed, mut spare) = (Vec::new(), None, Vec::new());
                    self.st.rows.for_each_in((lo, hi), &mut |key, row| {
                        if key.len() != depth || key[depth - 1].0 != sc.tag {
                            return true;
                        }
                        match keep_in_place(key, row, &mut spare) {
                            // One level deep, keys lie in id order already.
                            Ok(Some(vals)) if depth == 1 => out.push(vals),
                            Ok(Some(vals)) => found.push((key[depth - 1].1, vals)),
                            Ok(None) => {}
                            Err(e) => {
                                failed = Some(e);
                                return false;
                            }
                        }
                        true
                    });
                    if let Some(e) = failed {
                        return Err(e);
                    }
                    found.sort_by_key(|(id, _)| *id);
                    out.extend(found.into_iter().map(|(_, vals)| vals));
                    return Ok(out);
                }
                let (by_id, rows) = self.st.table_rows_with(sc.tag, part);
                if by_id {
                    for (key, row) in rows {
                        out.extend(keep(&key, row)?);
                    }
                } else {
                    // Read in key order; given in id order, as by id.
                    let mut found = Vec::new();
                    for (key, row) in rows {
                        if let Some(vals) = keep(&key, row)? {
                            found.push((key.last().expect("a key").1, vals));
                        }
                    }
                    found.sort_unstable_by_key(|(id, _)| *id);
                    out.extend(found.into_iter().map(|(_, vals)| vals));
                }
            }
            Some(Cand::Rows(rows)) => {
                for (key, row) in rows {
                    out.extend(keep(&key, row)?);
                }
            }
            Some(Cand::Read(rows, sure)) => {
                for (_, vals) in rows {
                    self.read.set(self.read.get() + 1);
                    if sure || self.passes(sc, &vals, up)? {
                        out.push(vals);
                    }
                }
            }
            // A row in no other table has its id for a key: nothing to look up.
            Some(Cand::Ids(ids)) if self.st.in_no_other(sc.tag) => {
                let (mut find, mut spare) = (self.st.rows.finder(), Vec::new());
                for id in ids {
                    let key = Key::from([(sc.tag, id)]);
                    let mut kept = Ok(None);
                    find(&key, &mut |row| kept = keep_in_place(&key, row, &mut spare));
                    out.extend(kept?);
                }
            }
            Some(Cand::Ids(ids)) => {
                let (mut find, mut spare) = (self.st.rows.finder(), Vec::new());
                for id in ids {
                    if let Some(key) = all.get(&id) {
                        let mut kept = Ok(None);
                        let there = find(&key, &mut |row| kept = keep_in_place(&key, row, &mut spare));
                        assert!(there, "every id has its row");
                        out.extend(kept?);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Note a read of rows. With others' changes taken away there is none
    /// to compare: whatever they do, this read gives what is committed.
    fn note(&self, f: impl FnOnce(&mut crate::db::Set)) {
        if self.past.is_none() {
            self.st.note(f);
        }
    }

    /// Note a read of a table through an index, or whole. With conditions
    /// that can be asked again of any row, the note is those: the read
    /// then waits only for another transaction's row that passes them.
    /// Otherwise it is the whole table.
    fn note_scan(&self, sc: &Scan) {
        self.note(|s| {
            if sc.filters.is_empty() || !sc.filters.iter().all(replayable) {
                s.tables.insert(sc.tag);
            } else if !s.scans.iter().any(|n| n.tag == sc.tag && n.filters == sc.filters) {
                s.scans.push(crate::db::ScanNote { tag: sc.tag, srcs: sc.srcs.clone(), filters: sc.filters.clone() });
            }
        });
    }

    fn scan(&self, sc: &Scan, up: Option<&Env>) -> R<Rows> {
        if let Some(rows) = &self.given {
            let (mut rows, mut failed) = (rows.take(), None);
            rows.retain(|vals| {
                failed.is_none() && self.st.tick().and_then(|_| self.passes(sc, vals, up)).unwrap_or_else(|e| {
                    failed = Some(e);
                    false
                })
            });
            return failed.map_or(Ok(rows), Err);
        }
        let driven = self.drive.borrow().as_ref().filter(|(at, _)| *at == sc as *const Scan as usize).map(|(_, ids)| ids.clone());
        if let Some(ids) = driven {
            self.note_scan(sc);
            if let Some(p) = self.past_of(sc.tag) {
                let lot: BTreeSet<u64> = ids.iter().copied().collect();
                return self.scan_past(sc, Some(Cand::Ids(ids)), Some(&lot), p, up);
            }
            return self.scan_rows(sc, Some(Cand::Ids(ids)), up);
        }
        let empty: [Value; 0] = [];
        let env = Env { row: &empty, up };
        let ids = self.candidates(sc, &sc.access, &env)?;
        self.scan_rows(sc, ids, up)
    }

    fn source(&self, s: &Source, up: Option<&Env>) -> R<Rows> {
        match s {
            Source::Scan(sc) => self.scan(sc, up),
            Source::Derived { plan, .. } => {
                let empty: [Value; 0] = [];
                let env = Env { row: &empty, up };
                self.run_plan(plan, Some(&env))
            }
            Source::Join { kind, left, right, on, start, mid, end, method } => {
                // A right side read once is read first: when it has no rows and
                // the join isn't a LEFT JOIN, there are none, and the left side isn't read.
                let once = match method {
                    // A hash join with one table on its right reads the left side
                    // first: with a few left rows, the table is then read with
                    // each one's value as a condition (below).
                    Method::Hash { right: rk, .. } if matches!(right.as_ref(), Source::Scan(_)) && rk.iter().all(|b| matches!(b, B::Col(0, _))) => None,
                    Method::Nested | Method::Hash { .. } => {
                        let rrows = self.source(right, up)?;
                        if rrows.is_empty() && *kind != JoinKind::Left {
                            return Ok(Vec::new());
                        }
                        Some(rrows)
                    }
                    Method::Lateral | Method::Lookup { .. } => None,
                };
                let lrows = self.source(left, up)?;
                if lrows.is_empty() {
                    return Ok(Vec::new());
                }
                let (lw, rw) = (mid - start, end - mid);
                let mut out = Vec::new();
                let on_ok = |row: &[Value]| -> R<bool> {
                    match on {
                        None => Ok(true),
                        Some(c) => {
                            // ON reads the joined row at the places the level gives it.
                            let mut full = vec![Value::Null; *start];
                            full.extend_from_slice(row);
                            let env = Env { row: &full, up };
                            Ok(truth(self.eval(c, &env)?, "ON")? == Some(true))
                        }
                    }
                };
                let emit = |out: &mut Rows, l: &[Value], rights: &mut dyn Iterator<Item = &Vec<Value>>| -> R<()> {
                    let mut hit = false;
                    for rr in rights {
                        self.st.tick()?;
                        let mut row = Vec::with_capacity(lw + rw);
                        row.extend_from_slice(l);
                        row.extend_from_slice(rr);
                        if on_ok(&row)? {
                            hit = true;
                            out.push(row);
                        }
                    }
                    if !hit && *kind == JoinKind::Left {
                        let mut row = l.to_vec();
                        row.extend(std::iter::repeat_n(Value::Null, rw));
                        out.push(row);
                    }
                    Ok(())
                };
                match method {
                    Method::Nested => {
                        let rrows = once.expect("read above");
                        for l in &lrows {
                            emit(&mut out, l, &mut rrows.iter())?;
                        }
                    }
                    Method::Lateral => {
                        let Source::Derived { plan, .. } = right.as_ref() else { unreachable!() };
                        let mut full = vec![Value::Null; *start];
                        for l in &lrows {
                            // It reads the left row at the places the level gives it.
                            full.truncate(*start);
                            full.extend_from_slice(l);
                            let rrows = self.run_plan(plan, Some(&Env { row: &full, up }))?;
                            emit(&mut out, l, &mut rrows.iter())?;
                        }
                    }
                    // A few left rows: each is compared with the right rows as they
                    // are, which costs less than a table of every right row.
                    // The right table read once for each left row, the left row's
                    // values as conditions on it: a row that doesn't pass is never built.
                    Method::Hash { left: lk, right: rk } if lrows.len() <= 4 && once.is_none() => {
                        let Source::Scan(sc) = right.as_ref() else { unreachable!() };
                        for l in &lrows {
                            let env = Env { row: l, up };
                            let lv: Vec<Value> = lk.iter().map(|b| self.eval(b, &env)).collect::<R<_>>()?;
                            // NULL equals nothing.
                            let rrows = if lv.iter().any(Value::is_null) {
                                Vec::new()
                            } else {
                                let mut with = (**sc).clone();
                                with.filters.extend(lv.into_iter().zip(rk).map(|(v, b)| B::Cmp("=", Box::new(b.clone()), Box::new(B::Lit(v)))));
                                self.scan(&with, up)?
                            };
                            emit(&mut out, l, &mut rrows.iter())?;
                        }
                    }
                    Method::Hash { left: lk, right: rk } if lrows.len() <= 4 => {
                        let rrows = match once {
                            Some(r) => r,
                            None => self.source(right, up)?,
                        };
                        for l in &lrows {
                            let env = Env { row: l, up };
                            let lv: Vec<Value> = lk.iter().map(|b| self.eval(b, &env)).collect::<R<_>>()?;
                            let mut found = Vec::new();
                            for rr in &rrows {
                                let mut all = true;
                                for (v, b) in lv.iter().zip(rk) {
                                    let same = match b {
                                        B::Col(0, p) => compare(v, &rr[*p]),
                                        other => compare(v, &self.eval(other, &Env { row: rr, up })?),
                                    };
                                    // What can't be compared is left for ON to refuse.
                                    if !matches!(same, Ok(Some(Ordering::Equal)) | Err(_)) {
                                        all = false;
                                        break;
                                    }
                                }
                                if all {
                                    found.push(rr);
                                }
                            }
                            emit(&mut out, l, &mut found.into_iter())?;
                        }
                    }
                    Method::Hash { left: lk, right: rk } => {
                        let rrows = match once {
                            Some(r) => r,
                            None => self.source(right, up)?,
                        };
                        let mut table: HashMap<Vec<HashKey>, Vec<usize>> = HashMap::new();
                        for (n, rr) in rrows.iter().enumerate() {
                            let env = Env { row: rr, up };
                            let k: Option<Vec<HashKey>> = rk.iter().map(|b| self.eval(b, &env).map(|v| hash_key(&v))).collect::<R<Vec<_>>>()?.into_iter().collect();
                            if let Some(k) = k {
                                table.entry(k).or_default().push(n);
                            }
                        }
                        for l in &lrows {
                            let env = Env { row: l, up };
                            let k: Option<Vec<HashKey>> = lk.iter().map(|b| self.eval(b, &env).map(|v| hash_key(&v))).collect::<R<Vec<_>>>()?.into_iter().collect();
                            let found: Vec<&Vec<Value>> = match k.and_then(|k| table.get(&k)) {
                                Some(list) => list.iter().map(|n| &rrows[*n]).collect(),
                                None => Vec::new(),
                            };
                            emit(&mut out, l, &mut found.into_iter())?;
                        }
                    }
                    Method::Lookup { left: lk, via } => {
                        let Source::Scan(sc) = right.as_ref() else { unreachable!() };
                        for l in &lrows {
                            let env = Env { row: l, up };
                            let v = self.eval(lk, &env)?;
                            let key = B::Lit(v);
                            let access = match via {
                                Via::Id => Access::Id(key),
                                Via::Owner(d) => Access::Owner(*d, key),
                                Via::Index(name) => Access::Index { name: name.clone(), eq: vec![key], lo: None, hi: None },
                            };
                            let empty: [Value; 0] = [];
                            let ids = self.candidates(sc, &access, &Env { row: &empty, up })?;
                            let rrows = self.scan_rows(sc, ids, up)?;
                            emit(&mut out, l, &mut rrows.iter())?;
                        }
                    }
                }
                Ok(out)
            }
        }
    }

    // ---- One SELECT ----

    /// The rows of a SELECT, each with its values for sorting.
    fn select(&self, sp: &SelPlan, up: Option<&Env>) -> R<Vec<(Vec<Value>, Vec<Value>)>> {
        let post: Rows = match self.kept_rows(sp, up)?.map_or_else(|| self.counted(sp, up), |r| Ok(Some(r)))? {
            Some(groups) => groups,
            None => {
                let rows = match &sp.source {
                    Some(s) => self.source(s, up)?,
                    None => vec![Vec::new()],
                };
                let filter = sp.filter.as_ref().filter(|f| !sp.source.as_ref().is_some_and(|s| asked(s, f)));
                let kept = match filter {
                    None => rows,
                    Some(f) => {
                        let mut kept = Vec::with_capacity(rows.len());
                        for row in rows {
                            if truth(self.eval(f, &Env { row: &row, up })?, "WHERE")? == Some(true) {
                                kept.push(row);
                            }
                        }
                        kept
                    }
                };
                match &sp.group {
                    None => kept,
                    Some(g) => self.group(g, kept, up)?,
                }
            }
        };
        let mut post = match &sp.having {
            None => post,
            Some(h) => {
                let mut kept = Vec::with_capacity(post.len());
                for row in post {
                    if truth(self.eval_post(h, &Env { row: &row, up }, sp)?, "HAVING")? == Some(true) {
                        kept.push(row);
                    }
                }
                kept
            }
        };
        if !sp.windows.is_empty() {
            let vals: Vec<(Vec<Value>, Vec<usize>)> = sp.windows.iter().map(|w| self.window(w, &post, up, sp)).collect::<R<_>>()?;
            for (i, row) in post.iter_mut().enumerate() {
                for (v, _) in vals.iter().rev() {
                    row.push(v[i].clone());
                }
            }
            // With no ORDER BY, rows come in the order the last window sorted
            // them, as in MySQL. SQL promises no order here, but Drizzle
            // leans on this for a relation's orderBy and limit.
            let order = &vals.last().unwrap().1;
            post = order.iter().map(|i| std::mem::take(&mut post[*i])).collect();
        }
        // With nothing but columns to give, each row's values are moved out of
        // it, not copied: `lifts` says of each whether it is the last use.
        let lifts = lifts(&sp.items, &sp.extras);
        let lift = |row: &mut Vec<Value>, uses: &[(usize, bool)]| -> Vec<Value> { uses.iter().map(|(i, last)| if *last { std::mem::replace(&mut row[*i], Value::Null) } else { row[*i].clone() }).collect() };
        let ni = sp.items.len();
        // Each given once, in the order they lie in: what is left of the row
        // when the others are gone, without another made for it.
        let in_order = lifts.as_ref().is_some_and(|l| l.len() == ni && l.iter().all(|(_, last)| *last) && l.windows(2).all(|w| w[0].0 < w[1].0));
        // Such a row keeps the room of the whole: not for a great many.
        if in_order && !sp.distinct && post.len() <= SIDE_MOST {
            let l = lifts.as_ref().expect("looked at just now");
            return Ok(post.into_iter().map(|mut row| {
                l.iter().enumerate().for_each(|(n, (i, _))| row.swap(n, *i));
                row.truncate(ni);
                (row, Vec::new())
            }).collect());
        }
        let mut out = Vec::with_capacity(if sp.distinct { 0 } else { post.len() });
        // DISTINCT: each different row once, with the place it was first met.
        let mut seen: BTreeMap<Vec<OrdVal>, (usize, Vec<Value>)> = BTreeMap::new();
        for mut row in post {
            let vals: Vec<Value> = match &lifts {
                Some(l) => lift(&mut row, &l[..ni]),
                None => sp.items.iter().map(|b| self.eval_post(b, &Env { row: &row, up }, sp)).collect::<R<_>>()?,
            };
            let mut extra = || -> R<Vec<Value>> {
                match &lifts {
                    Some(l) => Ok(lift(&mut row, &l[ni..])),
                    None => sp.extras.iter().map(|b| self.eval_post(b, &Env { row: &row, up }, sp)).collect(),
                }
            };
            if sp.distinct {
                let at = seen.len();
                if let std::collections::btree_map::Entry::Vacant(e) = seen.entry(vals.into_iter().map(OrdVal).collect()) {
                    e.insert((at, extra()?));
                }
            } else {
                out.push((vals, extra()?));
            }
        }
        if sp.distinct {
            out.resize_with(seen.len(), Default::default);
            for (vals, (at, extra)) in seen {
                out[at] = (vals.into_iter().map(|v| v.0).collect(), extra);
            }
        }
        Ok(out)
    }

    /// One window function's value for each row, and the rows' places in the
    /// order it sorts them.
    fn window(&self, w: &WinSpec, rows: &Rows, up: Option<&Env>, sp: &SelPlan) -> R<(Vec<Value>, Vec<usize>)> {
        let mut keyed = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            let env = Env { row, up };
            let p: Vec<Value> = w.partition.iter().map(|b| self.eval_post(b, &env, sp)).collect::<R<_>>()?;
            let o: Vec<Value> = w.order.iter().map(|(b, _)| self.eval_post(b, &env, sp)).collect::<R<_>>()?;
            keyed.push((p, o, i));
        }
        let cmp_order = |a: &[Value], b: &[Value]| -> Ordering {
            for (n, (_, desc)) in w.order.iter().enumerate() {
                let o = sort_order(&a[n], &b[n]);
                let o = if *desc { o.reverse() } else { o };
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        };
        let cmp_part = |a: &[Value], b: &[Value]| a.iter().zip(b).map(|(x, y)| sort_order(x, y)).find(|o| *o != Ordering::Equal).unwrap_or(Ordering::Equal);
        keyed.sort_by(|a, b| cmp_part(&a.0, &b.0).then_with(|| cmp_order(&a.1, &b.1)));
        let mut out = vec![Value::Null; rows.len()];
        let (mut number, mut rank, mut dense) = (0i64, 0i64, 0i64);
        for n in 0..keyed.len() {
            let new_part = n == 0 || cmp_part(&keyed[n].0, &keyed[n - 1].0) != Ordering::Equal;
            if new_part {
                (number, rank, dense) = (0, 0, 0);
            }
            number += 1;
            // Rows with equal ORDER BY values are peers: the same rank.
            if new_part || cmp_order(&keyed[n].1, &keyed[n - 1].1) != Ordering::Equal {
                rank = number;
                dense += 1;
            }
            out[keyed[n].2] = Value::Int(match w.f.as_str() {
                "row_number" => number,
                "rank" => rank,
                _ => dense,
            });
        }
        Ok((out, keyed.into_iter().map(|(_, _, i)| i).collect()))
    }

    /// Evaluate over a group's row, where ANY_VALUE reads the group's first row.
    fn eval_post(&self, b: &B, env: &Env, sp: &SelPlan) -> R<Value> {
        let Some(g) = &sp.group else { return self.eval(b, env) };
        let mut has_rep = false;
        walk(b, &mut |x| has_rep |= matches!(x, B::Rep(_)));
        if !has_rep {
            return self.eval(b, env);
        }
        // Replace each Rep with its value, then evaluate.
        let nk = g.keys.len();
        let rep = &env.row[nk..nk + g.width];
        let fixed = self.fill_rep(b, rep, env.up)?;
        self.eval(&fixed, env)
    }

    fn fill_rep(&self, b: &B, rep: &[Value], up: Option<&Env>) -> R<B> {
        Ok(match b {
            B::Rep(x) => B::Lit(self.eval(x, &Env { row: rep, up })?),
            B::Neg(a) => B::Neg(Box::new(self.fill_rep(a, rep, up)?)),
            B::Not(a) => B::Not(Box::new(self.fill_rep(a, rep, up)?)),
            B::Arith(o, a, c) => B::Arith(*o, Box::new(self.fill_rep(a, rep, up)?), Box::new(self.fill_rep(c, rep, up)?)),
            B::Cmp(o, a, c) => B::Cmp(o, Box::new(self.fill_rep(a, rep, up)?), Box::new(self.fill_rep(c, rep, up)?)),
            B::And(a, c) => B::And(Box::new(self.fill_rep(a, rep, up)?), Box::new(self.fill_rep(c, rep, up)?)),
            B::Or(a, c) => B::Or(Box::new(self.fill_rep(a, rep, up)?), Box::new(self.fill_rep(c, rep, up)?)),
            B::IsNull(a, n) => B::IsNull(Box::new(self.fill_rep(a, rep, up)?), *n),
            B::Cast(a, t) => B::Cast(Box::new(self.fill_rep(a, rep, up)?), t.clone()),
            B::Func(f, l) => B::Func(f, l.iter().map(|x| self.fill_rep(x, rep, up)).collect::<R<_>>()?),
            B::Case(o, w, e) => B::Case(
                match o {
                    Some(o) => Some(Box::new(self.fill_rep(o, rep, up)?)),
                    None => None,
                },
                w.iter().map(|(c, v)| Ok((self.fill_rep(c, rep, up)?, self.fill_rep(v, rep, up)?))).collect::<R<_>>()?,
                match e {
                    Some(e) => Some(Box::new(self.fill_rep(e, rep, up)?)),
                    None => None,
                },
            ),
            B::InList(a, l, n) => B::InList(Box::new(self.fill_rep(a, rep, up)?), l.iter().map(|x| self.fill_rep(x, rep, up)).collect::<R<_>>()?, *n),
            B::Between(a, l, h, n) => B::Between(Box::new(self.fill_rep(a, rep, up)?), Box::new(self.fill_rep(l, rep, up)?), Box::new(self.fill_rep(h, rep, up)?), *n),
            B::Like(a, p, n) => B::Like(Box::new(self.fill_rep(a, rep, up)?), Box::new(self.fill_rep(p, rep, up)?), *n),
            B::InSub(a, q, n) => B::InSub(Box::new(self.fill_rep(a, rep, up)?), q.clone(), *n),
            other => other.clone(),
        })
    }

    /// Rows into groups: each comes out as its key values, its first row, and
    /// its aggregates.
    fn group(&self, g: &GroupPlan, rows: Rows, up: Option<&Env>) -> R<Rows> {
        let mut order: Vec<Vec<OrdVal>> = Vec::new();
        let mut groups: BTreeMap<Vec<OrdVal>, (Vec<Value>, Vec<Acc>)> = BTreeMap::new();
        for row in rows {
            let env = Env { row: &row, up };
            let key: Vec<OrdVal> = g.keys.iter().map(|k| self.eval(k, &env).map(OrdVal)).collect::<R<_>>()?;
            let entry = match groups.get_mut(&key) {
                Some(e) => e,
                None => {
                    order.push(key.clone());
                    groups.entry(key).or_insert_with(|| (row.clone(), g.aggs.iter().map(Acc::new).collect()))
                }
            };
            for (a, acc) in g.aggs.iter().zip(entry.1.iter_mut()) {
                let v = match &a.arg {
                    Some(x) => self.eval(x, &env)?,
                    None => Value::Bool(true),
                };
                let keys: Vec<Value> = a.order.iter().map(|(k, _)| self.eval(k, &env)).collect::<R<_>>()?;
                acc.add(a, v, keys)?;
            }
        }
        // With no GROUP BY, there is one group even when there are no rows.
        if g.keys.is_empty() && groups.is_empty() {
            order.push(Vec::new());
            groups.insert(Vec::new(), (vec![Value::Null; g.width], g.aggs.iter().map(Acc::new).collect()));
        }
        let mut out = Vec::with_capacity(order.len());
        for key in order {
            let (rep, accs) = groups.remove(&key).unwrap();
            let mut row: Vec<Value> = key.into_iter().map(|k| k.0).collect();
            row.extend(rep);
            for (a, acc) in g.aggs.iter().zip(accs) {
                row.push(acc.finish(a)?);
            }
            out.push(row);
        }
        Ok(out)
    }

    // ---- A whole query ----

    fn body(&self, b: &Body, up: Option<&Env>) -> R<Vec<(Vec<Value>, Vec<Value>)>> {
        match b {
            Body::Select(sp) => self.select(sp, up),
            Body::Union(l, rt, all, scales) => {
                let mut rows = self.body(l, up)?;
                rows.extend(self.body(rt, up)?);
                if scales.iter().any(|s| s.is_some()) {
                    for (vals, _) in rows.iter_mut() {
                        for (v, sc) in vals.iter_mut().zip(scales) {
                            if let Some(sc) = sc {
                                *v = widen(std::mem::replace(v, Value::Null), *sc);
                            }
                        }
                    }
                }
                if !*all {
                    let mut seen = BTreeSet::new();
                    rows.retain(|(v, _)| seen.insert(v.iter().cloned().map(OrdVal).collect::<Vec<_>>()));
                }
                Ok(rows)
            }
        }
    }

    pub fn run_plan(&self, p: &Plan, up: Option<&Env>) -> R<Rows> {
        if self.given.is_none() {
            if let Some(rows) = self.kept_top_rows(p, up)? {
                return Ok(rows);
            }
            if let Some(t) = top_by_id(self.st, p) {
                if let Some(rows) = self.top_rows(p, &t, up)? {
                    return Ok(rows);
                }
            }
        }
        let mut rows = self.body(&p.body, up)?;
        sort_rows(&mut rows, &p.order);
        Ok(rows.into_iter().skip(p.offset as usize).take(p.limit.map_or(usize::MAX, |l| l as usize)).map(|(v, _)| v).collect())
    }

    /// The first rows of a query sorted on its first table's id: that table's
    /// rows a few at a time in id order, each lot joined, grouped and sorted,
    /// until there are enough. None: it gave up, and the query runs whole.
    fn top_rows(&self, p: &Plan, t: &TopById, up: Option<&Env>) -> R<Option<Rows>> {
        use std::ops::Bound::{Excluded, Included};
        let Body::Select(sp) = &p.body else { unreachable!() };
        let need = p.offset.saturating_add(p.limit.unwrap_or(0)).min(usize::MAX as u64) as usize;
        let ids = &self.st.ids[&t.scan.tag];
        let budget = if t.wide { u64::MAX } else { (need as u64).saturating_mul(64).max(2048) };
        let at = t.scan as *const Scan as usize;
        // Only the ids the conditions allow, where those can be worked out.
        let (first, last) = match t.span {
            None => (0, u64::MAX),
            Some(s) => match self.id_span(s, &Env { row: &[], up })? {
                Ok(Some(x)) => x,
                Ok(None) => return Ok(Some(Vec::new())),
                Err(()) => (0, u64::MAX),
            },
        };
        // Even if there are no ids to walk: another may have deleted them all.
        self.note_scan(t.scan);
        // Rows another has deleted and not committed: not among the ids now.
        let gone: Vec<u64> = self.past_of(t.scan.tag).into_iter().flatten().filter(|(id, was)| was.is_some() && (first..=last).contains(*id) && !ids.contains_key(id)).map(|(id, _)| *id).collect();
        let (mut out, mut walked, mut lot, mut cur, mut done) = (Vec::new(), 0u64, need.clamp(16, 1 << 20), None::<u64>, false);
        loop {
            let mut batch = Vec::with_capacity(lot.min(4096));
            let before = cur;
            if t.desc {
                while batch.len() < lot {
                    let hi = cur.map_or(Included(last), Excluded);
                    // A range that starts at its end is no range.
                    match if cur == Some(first) { None } else { ids.last_in((Included(first), hi)) } {
                        Some((k, _)) => {
                            cur = Some(*k);
                            batch.push(*k);
                        }
                        None => {
                            done = true;
                            break;
                        }
                    }
                }
            } else {
                if cur != Some(last) {
                    batch.extend(ids.range((cur.map_or(Included(first), Excluded), Included(last))).take(lot).map(|(k, _)| *k));
                }
                done = batch.len() < lot;
                cur = batch.last().copied().or(cur);
            }
            // Those that belong between the ids walked this time.
            batch.extend(gone.iter().filter(|id| {
                let since = before.is_none_or(|b| if t.desc { **id < b } else { **id > b });
                since && (done || cur.is_some_and(|c| if t.desc { **id > c } else { **id < c }))
            }));
            walked += batch.len() as u64;
            if !batch.is_empty() {
                let before = self.drive.replace(Some((at, batch)));
                let rows = self.select(sp, up);
                *self.drive.borrow_mut() = before;
                let mut rows = rows?;
                sort_rows(&mut rows, &p.order);
                out.extend(rows);
            }
            if out.len() >= need || done {
                break;
            }
            if walked >= budget {
                return Ok(None);
            }
            lot = lot.saturating_mul(2).min(1 << 20).min((budget - walked).min(usize::MAX as u64) as usize);
        }
        Ok(Some(out.into_iter().skip(p.offset as usize).take(p.limit.map_or(usize::MAX, |l| l as usize)).map(|(v, _)| v).collect()))
    }
}

/// When all a SELECT gives, and all it sorts by, are columns of its row: the
/// place of each, items first, and whether it is the last use of that place.
fn lifts(items: &[B], extras: &[B]) -> Option<Vec<(usize, bool)>> {
    let places: Vec<usize> = items.iter().chain(extras).map(|b| if let B::Col(0, i) = b { Some(*i) } else { None }).collect::<Option<_>>()?;
    Some(places.iter().enumerate().map(|(n, i)| (*i, !places[n + 1..].contains(i))).collect())
}

/// Sort a query's rows by its ORDER BY. Rows that tie stay in the order they came.
fn sort_rows(rows: &mut [(Vec<Value>, Vec<Value>)], order: &[(OrderKey, bool)]) {
    if order.is_empty() {
        return;
    }
    // Looked at where they lie: a long text isn't copied to be compared.
    fn key<'a>(row: &'a (Vec<Value>, Vec<Value>), k: &OrderKey) -> &'a Value {
        match k {
            OrderKey::Out(i) => &row.0[*i],
            OrderKey::Extra(i) => &row.1[*i],
        }
    }
    rows.sort_by(|a, b| {
        for (k, desc) in order {
            let o = sort_order(key(a, k), key(b, k));
            let o = if *desc { o.reverse() } else { o };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    });
}

/// A value as a hash key, for the kinds `hash_class` allows together.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HashKey {
    Num(i128, u8),
    Text(String),
    Time(i64),
    Bool(bool),
    Bits(u64),
}

fn hash_key(v: &Value) -> Option<HashKey> {
    Some(match v {
        Value::Null => return None,
        Value::Int(n) => HashKey::Num(*n as i128, 0),
        Value::Dec { v, s } => {
            // The same number with fewer digits after the point.
            let (mut v, mut s) = (*v, *s);
            while s > 0 && v % 10 == 0 {
                v /= 10;
                s -= 1;
            }
            HashKey::Num(v, s)
        }
        Value::Text(t) | Value::Json(t) => HashKey::Text(t.clone()),
        Value::Date(d) => HashKey::Time(*d as i64 * DAY_US),
        Value::Ts(t) => HashKey::Time(*t),
        Value::Bool(b) => HashKey::Bool(*b),
        Value::Double(x) => HashKey::Bits(if *x == 0.0 { 0 } else { x.to_bits() }),
    })
}

/// A running aggregate.
enum Acc {
    Count(i64, Option<BTreeSet<OrdVal>>),
    Sum(Value, Option<BTreeSet<OrdVal>>, i64),
    Min(Value),
    Max(Value),
    /// GROUP_CONCAT: each value with its sort keys.
    Concat(Vec<(Vec<Value>, Value)>, Option<BTreeSet<OrdVal>>),
}

/// Well inside what an exact number holds: two of these can't overflow.
const WHOLE: i128 = 1 << 96;

impl Acc {
    fn new(a: &AggSpec) -> Acc {
        let set = a.distinct.then(BTreeSet::new);
        match a.f {
            AggF::Count => Acc::Count(0, set),
            AggF::Sum | AggF::Avg => Acc::Sum(Value::Null, set, 0),
            AggF::Min => Acc::Min(Value::Null),
            AggF::Max => Acc::Max(Value::Null),
            AggF::GroupConcat | AggF::JsonArrayagg | AggF::JsonObjectagg => Acc::Concat(Vec::new(), set),
        }
    }

    fn add(&mut self, a: &AggSpec, v: Value, keys: Vec<Value>) -> R<()> {
        if v.is_null() {
            return Ok(());
        }
        match self {
            Acc::Concat(list, set) => {
                if set.as_mut().is_none_or(|s| s.insert(OrdVal(v.clone()))) {
                    list.push((keys, v));
                }
            }
            Acc::Count(n, set) => {
                if set.as_mut().is_none_or(|s| s.insert(OrdVal(v))) {
                    *n += 1;
                }
            }
            Acc::Sum(total, set, n) => {
                if let Some(s) = set.as_mut() {
                    if !s.insert(OrdVal(v.clone())) {
                        return Ok(());
                    }
                }
                // Whole numbers add up as exact decimals, so a sum never wraps.
                let v = match v {
                    Value::Int(i) => Value::Dec { v: i as i128, s: 0 },
                    Value::Dec { .. } | Value::Double(_) => v,
                    // A comparison counts as 1 or 0, as in MySQL: SUM(a = b) counts the rows where it holds.
                    Value::Bool(b) => Value::Dec { v: b as i128, s: 0 },
                    Value::Text(_) | Value::Json(_) => r(arith(Arith::Add, &v, &Value::Dec { v: 0, s: 0 }))?,
                    other => return refuse(format!("{}() adds numbers, not {}", a.f.name(), other.kind())),
                };
                *n += 1;
                // The usual case, two whole numbers: added as they are.
                if let (Value::Dec { v: t, s: 0 }, Value::Dec { v: x, s: 0 }) = (&mut *total, &v) {
                    if (-WHOLE..WHOLE).contains(t) && (-WHOLE..WHOLE).contains(x) {
                        *t += x;
                        return Ok(());
                    }
                }
                *total = if total.is_null() { v } else { r(arith(Arith::Add, total, &v))? };
            }
            Acc::Min(m) => {
                if m.is_null() || r(compare(&v, m))? == Some(Ordering::Less) {
                    *m = v;
                }
            }
            Acc::Max(m) => {
                if m.is_null() || r(compare(&v, m))? == Some(Ordering::Greater) {
                    *m = v;
                }
            }
        }
        Ok(())
    }

    fn finish(self, a: &AggSpec) -> R<Value> {
        Ok(match self {
            Acc::Count(n, _) => Value::Int(n),
            Acc::Sum(total, _, n) => {
                if a.f == AggF::Sum || total.is_null() {
                    total
                } else {
                    r(arith(Arith::Div, &total, &Value::Int(n)))?
                }
            }
            Acc::Min(m) | Acc::Max(m) => m,
            Acc::Concat(mut list, _) => {
                if list.is_empty() {
                    return Ok(Value::Null);
                }
                list.sort_by(|x, y| {
                    for (n, (_, desc)) in a.order.iter().enumerate() {
                        let o = sort_order(&x.0[n], &y.0[n]);
                        let o = if *desc { o.reverse() } else { o };
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                    Ordering::Equal
                });
                // No length limit: MySQL cuts at group_concat_max_len (1,024 by
                // default) with a warning; the engine never shortens a value.
                let parts: Vec<String> = list.iter().map(|(_, v)| cast(v, &Type::Text { max: None }).map(|t| t.to_string())).collect::<R<_>>()?;
                if a.f == AggF::JsonArrayagg {
                    return r(json::made(format!("[{}]", parts.join(", "))));
                }
                if a.f == AggF::JsonObjectagg {
                    let mut all = Vec::new();
                    for p in &parts {
                        if let Json::Obj(o) = r(Json::stored(p))? {
                            all.extend(o);
                        }
                    }
                    return r(json::made(Json::object(all).to_string()));
                }
                Value::Text(parts.join(&a.sep))
            }
        })
    }
}

/// CAST: an explicit change of type. Unlike storing a value, it may round a
/// number to the digits asked for (half away from zero) or drop a time.
pub(crate) fn cast(v: &Value, t: &Type) -> R<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let fail = || Error::Refused(format!("{} can't be made {}", describe(v), t.sql_name()));
    if let (Value::Json(s), false) = (v, matches!(t, Type::Text { .. } | Type::Json)) {
        return cast(&r(Json::stored(s))?.scalar().ok_or_else(fail)?, t);
    }
    Ok(match t {
        Type::Text { max } => {
            let s = match v {
                Value::Bool(b) => if *b { "1" } else { "0" }.to_string(),
                other => other.to_string(),
            };
            Value::Text(match max {
                Some(m) if s.chars().count() > *m as usize => s.chars().take(*m as usize).collect(),
                _ => s,
            })
        }
        Type::Int { .. } => {
            let n = match v {
                Value::Double(_) | Value::Dec { .. } => round(v, 0).map_err(|_| fail())?,
                Value::Text(t) => match parse_decimal(t.trim()) {
                    Some((x, s)) => round(&Value::Dec { v: x, s }, 0).map_err(|_| fail())?,
                    None => return Err(fail()),
                },
                Value::Bool(b) => Value::Int(*b as i64),
                other => other.clone(),
            };
            fit(&n, t).map_err(Error::Refused)?
        }
        Type::Decimal { s, .. } => {
            let n = match v {
                Value::Text(x) => match parse_decimal(x.trim()) {
                    Some((x, sc)) => Value::Dec { v: x, s: sc },
                    None => return Err(fail()),
                },
                Value::Double(x) => {
                    let p = parse_decimal(&format!("{x}")).ok_or_else(fail)?;
                    Value::Dec { v: p.0, s: p.1 }
                }
                Value::Bool(b) => Value::Int(*b as i64),
                other => other.clone(),
            };
            let n = round(&n, *s as i64).map_err(|_| fail())?;
            fit(&n, t).map_err(Error::Refused)?
        }
        Type::Date => match v {
            Value::Ts(x) => Value::Date(x.div_euclid(DAY_US) as i32),
            Value::Text(x) => match parse_date(x.trim()) {
                Some(d) => Value::Date(d),
                None => match parse_timestamp(x.trim()) {
                    Some(ts) => Value::Date(ts.div_euclid(DAY_US) as i32),
                    None => return Err(fail()),
                },
            },
            other => fit(other, t).map_err(|_| fail())?,
        },
        Type::Bool => match v {
            Value::Int(n) => Value::Bool(*n != 0),
            other => fit(other, t).map_err(|_| fail())?,
        },
        _ => fit(v, t).map_err(Error::Refused)?,
    })
}

// ---- What the database calls -----------------------------------------------------

fn binder(st: &State) -> Binder<'_> {
    Binder { st, levels: Vec::new(), next_inst: 0, next_plan: 0, out_fds: Vec::new(), ptypes: Vec::new() }
}

pub(crate) fn plan(st: &State, q: &Query) -> R<Plan> {
    binder(st).plan_query(q)
}

/// Run a query: its columns and rows.
pub(crate) fn run(st: &State, q: &Query) -> R<(Vec<OutCol>, Rows)> {
    run_counting(st, q).map(|(c, r, _)| (c, r))
}

/// Run a query: its columns, rows, and how many of its selects were
/// answered from kept totals.
pub(crate) fn run_counting(st: &State, q: &Query) -> R<(Vec<OutCol>, Rows, u64)> {
    run_planned(st, plan(st, q)?)
}

/// Run a plan made for a query: its columns, rows, and how many of its
/// selects were answered from kept totals.
pub(crate) fn run_planned(st: &State, p: Plan) -> R<(Vec<OutCol>, Rows, u64)> {
    let ex = Exec::new(st);
    let rows = ex.run_plan(&p, None)?;
    Ok((p.columns, rows, ex.kept_used.get()))
}

/// `run_planned` with others' changes taken away.
pub(crate) fn run_past(st: &State, p: Plan, past: &Past) -> R<(Vec<OutCol>, Rows)> {
    let mut ex = Exec::new(st);
    ex.past = Some(past);
    let rows = ex.run_plan(&p, None)?;
    Ok((p.columns, rows))
}

/// The most rows gathered for a query to finish on its own. One that finds
/// more is run with the database, as before.
const GATHER_MOST: usize = 10_000;

/// A query with the values it needs, copied out of the database: the rest of
/// its work needs nothing stored, so writes go on meanwhile.
pub(crate) struct Gathered {
    plan: Plan,
    rows: Rows,
    now: i64,
}

impl Gathered {
    pub(crate) fn columns(&mut self) -> &mut [OutCol] {
        &mut self.plan.columns
    }
}

/// An expression that looks at nothing but its row, and gives the same
/// however often it is asked, so it can be worked out away from the database.
fn apart(b: &B) -> bool {
    match b {
        B::Lit(_) | B::Col(0, _) => true,
        B::Rep(x) | B::Neg(x) | B::Not(x) | B::IsNull(x, _) | B::Cast(x, _) => apart(x),
        B::Arith(_, a, c) | B::Cmp(_, a, c) | B::And(a, c) | B::Or(a, c) | B::Like(a, c, _) => apart(a) && apart(c),
        B::Between(a, l, h, _) => apart(a) && apart(l) && apart(h),
        B::InList(x, l, _) => apart(x) && l.iter().all(apart),
        B::Case(o, w, e) => o.iter().chain(e).all(|x| apart(x)) && w.iter().all(|(c, v)| apart(c) && apart(v)),
        B::Func(f, l) => !matches!(*f, "database" | "rand" | "uuid" | "_setvar" | "_getvar" | "_win") && l.iter().all(apart),
        _ => false,
    }
}

/// Gather what a query needs, if it is of a kind that can finish on its own:
/// one table, a bounded number of its rows, and no answer kept already.
/// `past`: what others changed and haven't committed, as it was. None if
/// it isn't, or finds too much.
pub(crate) fn gather(st: &State, p: Plan, past: &Past) -> Option<Gathered> {
    let rows = gather_rows(st, &p, past)?;
    Some(Gathered { plan: p, rows: rows.0, now: rows.1 })
}

/// The scan and index of a query that asks for nothing but how many rows pass
/// one condition, if spans of the index's first column say all of it.
fn counts<'a>(st: &'a State, sp: &'a SelPlan) -> Option<(&'a Scan, &'a crate::db::Index)> {
    let (Some(Source::Scan(sc)), Some(g)) = (&sp.source, &sp.group) else { return None };
    let (Access::Spans { index: Some(name), .. } | Access::Index { name, .. }) = &sc.access else { return None };
    let filter = sp.filter.as_ref()?;
    if !g.keys.is_empty() || sc.offset != 0 || !asked(sp.source.as_ref()?, filter) || !matches!(sc.filters.as_slice(), [f] if spans_say_all(f)) {
        return None;
    }
    let ix = st.indexes[&sc.tag].iter().find(|i| &i.name == name)?;
    // An entry found has a value in the index's first column: it isn't NULL.
    let all = |a: &AggSpec| a.f == AggF::Count && !a.distinct && a.arg.as_ref().is_none_or(|x| matches!(x, B::Col(0, i) if sc.srcs.get(*i) == Some(&ix.srcs[0])));
    // Nothing else of a row is asked for.
    let mut only = true;
    sp.items.iter().chain(&sp.extras).chain(&sp.having).for_each(|x| walk(x, &mut |b| only &= !matches!(b, B::Sub(_) | B::InSub(..) | B::Exists(..)) && !matches!(b, B::Col(0, i) if *i < g.width)));
    (only && g.aggs.iter().all(all)).then_some((sc, ix))
}

fn gather_rows(st: &State, p: &Plan, past: &Past) -> Option<(Rows, i64)> {
    let Body::Select(sp) = &p.body else { return None };
    let Some(Source::Scan(sc)) = &sp.source else { return None };
    if matches!(sc.access, Access::All | Access::Id(_)) || sc.nullable || sc.offset != 0 || !p.outer.is_empty() || !sp.windows.is_empty() {
        return None;
    }
    let of_group = sp.group.iter().flat_map(|g| g.keys.iter().chain(g.aggs.iter().flat_map(|a| a.arg.iter().chain(a.order.iter().map(|(x, _)| x)))));
    if !sc.filters.iter().chain(&sp.filter).chain(&sp.having).chain(&sp.items).chain(&sp.extras).chain(of_group).all(apart) {
        return None;
    }
    if (sp.group.is_some() && (kept_query(st, sp).is_some() || kept_top(st, p).is_some())) || top_by_id(st, p).is_some() {
        return None;
    }
    // Counted in an index, with nothing to gather (`Exec::counted`).
    if past.0.is_empty() && counts(st, sp).is_some() {
        return None;
    }
    let mut ex = Exec::new(st);
    ex.past = Some(past);
    let empty = BTreeMap::new();
    let was = past.0.get(&sc.tag).unwrap_or(&empty);
    let env = Env { row: &[], up: None };
    let found = ex.candidates(sc, &sc.access, &env).ok()??;
    let read = |key: &Key, row: &Row| -> Vec<Value> { sc.srcs.iter().enumerate().map(|(k, s)| if sc.need.as_ref().is_none_or(|n| n[k]) { read_src(*s, key, row) } else { Value::Null }).collect() };
    let id_of = |key: &Key| key.last().expect("a key").1;
    let mut rows: Vec<(u64, Vec<Value>)> = Vec::new();
    let alone = st.in_no_other(sc.tag);
    // The ids another's change to a row can matter for.
    let mut span = 0..=u64::MAX;
    match found {
        Cand::Run(lo, hi, _) => {
            span = lo..=hi;
            let ends = (std::ops::Bound::Included(Key::from([(sc.tag, lo)])), std::ops::Bound::Included(Key::from([(sc.tag, hi)])));
            let whole = st.rows.for_each_in(ends, &mut |key, row| {
                if key.len() == 1 && !was.contains_key(&id_of(key)) {
                    rows.push((id_of(key), read(key, row)));
                }
                rows.len() <= GATHER_MOST
            });
            if !whole {
                return None;
            }
        }
        Cand::Ids(ids) if ids.len() <= GATHER_MOST => {
            let mut keys: Vec<Key> = Vec::with_capacity(ids.len());
            for id in ids {
                if was.contains_key(&id) {
                    continue;
                }
                if alone {
                    keys.push(Key::from([(sc.tag, id)]));
                } else if let Some(key) = st.ids[&sc.tag].get(&id) {
                    keys.push(key.into_owned());
                }
            }
            rows.reserve(keys.len());
            // In any order: they are sorted below.
            st.rows.each_of(&keys, &mut |i, row| rows.push((id_of(&keys[i]), read(&keys[i], row))));
            assert!(alone || rows.len() == keys.len(), "every id has its row");
        }
        Cand::Read(l, _) if l.len() <= GATHER_MOST => rows.extend(l.into_iter().filter(|(id, _)| !was.contains_key(id))),
        Cand::Rows(l) if l.len() <= GATHER_MOST => {
            for (key, row) in l {
                if !was.contains_key(&id_of(&key)) {
                    rows.push((id_of(&key), read(&key, &row)));
                }
            }
        }
        _ => return None,
    }
    for (id, old) in was.range(span) {
        let Some((key, row)) = old else { continue };
        let vals = read(key, row);
        // Asked here as well, to copy no more than is wanted.
        if ex.passes(sc, &vals, None).ok()? {
            rows.push((*id, vals));
        }
    }
    rows.sort_by_key(|(id, _)| *id);
    Some((rows.into_iter().map(|(_, v)| v).collect(), ex.now))
}

/// What is the same each time a query's shape runs beside small writes.
pub(crate) struct Side {
    pub(crate) columns: Vec<OutCol>,
    pub(crate) tag: u32,
}

/// The most rows a query copies beside small writes: they wait for it at the
/// list of open transactions.
pub(crate) const SIDE_MOST: usize = 1_000;
/// The most ids of a span that room is made for before they are read.
const SIDE_ROOM: u64 = 128;
/// So many are copied at a time, with those who write kept out.
const SIDE_FEW: usize = 16;

/// Rows by id as they were, in order, with what a read takes of them.
pub(crate) type SideWas = Vec<(u64, Option<Vec<Value>>)>;

impl Plan {
    fn side_scan(&self) -> Option<&Scan> {
        let Body::Select(sp) = &self.body else { return None };
        let Some(Source::Scan(sc)) = &sp.source else { return None };
        Some(sc)
    }

    /// Whether the plan kept for a shape can run beside small writes: a query
    /// of one table by one id, or by one span of ids where they lie together,
    /// that asks for nothing else stored. It looks at definitions only.
    pub(crate) fn side(&self, st: &State) -> Option<Side> {
        let Body::Select(sp) = &self.body else { return None };
        let SelPlan { source: _, filter, group, having, items, extras, distinct: _, windows } = sp.as_ref();
        let sc = self.side_scan()?;
        let found = match &sc.access {
            Access::Id(k) => plain(k) && st.in_no_other(sc.tag),
            Access::Spans { index: None, spans } => matches!(spans.as_slice(), [(Some(a), Some(b))] if plain(a) && plain(b)) && self.limit.is_none() && st.lies_alone(sc.tag),
            _ => false,
        };
        let all = |mut l: &mut dyn Iterator<Item = &B>| Iterator::all(&mut l, |b| plain(b) && !matches!(b, B::Col(1.., _)));
        let of_group = group.iter().flat_map(|g| g.keys.iter().chain(g.aggs.iter().flat_map(|a| a.arg.iter().chain(a.order.iter().map(|(x, _)| x)))));
        (found && !sc.nullable && sc.offset == 0 && self.outer.is_empty() && (self.limit_params == (None, None) || matches!(sc.access, Access::Id(_))) && windows.is_empty()
            && all(&mut sc.filters.iter().chain(filter).chain(having).chain(items).chain(extras).chain(of_group)))
        .then(|| Side { columns: self.columns.clone(), tag: sc.tag })
    }

    /// LIMIT and OFFSET, where they are among the values.
    fn side_limit(&self, values: &[Value]) -> (Option<usize>, Option<usize>) {
        let of = |i: Option<usize>| match values.get(i?) {
            Some(Value::Int(n @ 0..)) => Some(*n as usize),
            _ => None,
        };
        (of(self.limit_params.0), of(self.limit_params.1))
    }

    /// The first and the last id it may read, both in, with these values.
    /// None if that can't be told; first above last: no row.
    pub(crate) fn side_span(&self, st: &State, values: &[Value]) -> Option<(u64, u64)> {
        let limit = self.side_limit(values);
        if limit.0.is_some() != self.limit_params.0.is_some() || limit.1.is_some() != self.limit_params.1.is_some() {
            return None;
        }
        let mut ex = Exec::new(st);
        ex.vals = values;
        let env = Env { row: &[], up: None };
        match &self.side_scan()?.access {
            Access::Id(k) => match ex.eval(k, &env).ok()? {
                Value::Int(id @ 0..) => Some((id as u64, id as u64)),
                _ => None,
            },
            Access::Spans { spans, .. } => Some(ex.id_span(spans.first()?, &env).ok()?.ok()?.unwrap_or((1, 0))),
            _ => None,
        }
    }

    /// What it reads of a row.
    fn side_read(sc: &Scan, key: &Key, row: &Row) -> Vec<Value> {
        sc.srcs.iter().enumerate().map(|(k, s)| if sc.need.as_ref().is_none_or(|n| n[k]) { read_src(*s, key, row) } else { Value::Null }).collect()
    }

    /// Of those ids, what others changed and haven't committed, copied as it
    /// was: None for one that wasn't there. None at all: too many.
    pub(crate) fn side_was(&self, (lo, hi): (u64, u64), past: &Past) -> Option<SideWas> {
        let sc = self.side_scan()?;
        let Some(was) = past.0.get(&sc.tag).filter(|_| lo <= hi) else { return Some(Vec::new()) };
        let out: SideWas = was.range(lo..=hi).take(SIDE_MOST + 1).map(|(id, old)| (*id, old.map(|(key, row)| Self::side_read(sc, key, row)))).collect();
        (out.len() <= SIDE_MOST).then_some(out)
    }

    /// Copy out what it reads of those rows, for `side_run`: `was` in place of
    /// what is stored. In `parts`, the rows are let go after every few, for
    /// those who write: they may change in between, which is the caller's to
    /// notice. None: too many.
    pub(crate) fn side_rows(&self, st: &State, (lo, hi): (u64, u64), was: &SideWas, parts: bool) -> Option<Rows> {
        use std::ops::Bound::{Excluded, Included};
        let sc = self.side_scan()?;
        if lo > hi {
            return Some(Vec::new());
        }
        // What others changed counts too.
        let most = SIDE_MOST - was.len();
        let few = if parts { SIDE_FEW } else { usize::MAX };
        let room = (hi - lo).min(SIDE_ROOM) as usize + 1;
        let mut rows: Vec<(u64, Vec<Value>)> = Vec::with_capacity(room);
        let (first, end) = (Key::from([(sc.tag, lo)]), Key::from([(sc.tag, hi)]));
        let theirs = |id: u64| was.binary_search_by_key(&id, |w| w.0).is_ok();
        // Those changed since the last checkpoint, in memory: put in, changed or taken out.
        let mut above: Vec<u64> = Vec::with_capacity(room);
        let mut from = Included(first.clone());
        loop {
            let (mut n, mut last) = (0, None);
            st.rows.small_above((from, Included(end.clone())), &mut |key, row| {
                let id = key.last().expect("a key").1;
                // One under the row of a single id lies between, and is another table's.
                if key.len() == 1 {
                    above.push(id);
                    if let Some(row) = row.filter(|_| !theirs(id)) {
                        rows.push((id, Self::side_read(sc, key, row)));
                    }
                }
                n += 1;
                if n == few {
                    last = Some(key.clone());
                }
                n < few && rows.len() <= most
            });
            if rows.len() > most {
                return None;
            }
            let Some(k) = last else { break };
            from = Excluded(k);
        }
        // Then the others, from the page file, which no one waits for.
        st.rows.small_below((Included(&first), Included(&end)), &mut |key, row| {
            let id = key.last().expect("a key").1;
            if key.len() == 1 && above.binary_search(&id).is_err() && !theirs(id) {
                rows.push((id, Self::side_read(sc, key, row)));
            }
            rows.len() <= most
        });
        if rows.len() > most {
            return None;
        }
        rows.extend(was.iter().filter_map(|(id, old)| Some((*id, old.clone()?))));
        rows.sort_by_key(|(id, _)| *id);
        Some(rows.into_iter().map(|(_, v)| v).collect())
    }

    /// The rest of it, with no database at all.
    pub(crate) fn side_run(&self, values: &[Value], rows: Rows) -> R<Rows> {
        let mut ex = Exec::new(&NOTHING);
        ex.vals = values;
        ex.given = Some(RefCell::new(rows));
        let (limit, offset) = self.side_limit(values);
        let mut rows = ex.body(&self.body, None)?;
        sort_rows(&mut rows, &self.order);
        let most = limit.or(self.limit.map(|l| l as usize)).unwrap_or(usize::MAX);
        Ok(rows.into_iter().skip(offset.unwrap_or(self.offset as usize)).take(most).map(|(v, _)| v).collect())
    }
}

/// What a query finished on its own has for a database.
static NOTHING: std::sync::LazyLock<State> = std::sync::LazyLock::new(State::default);

/// The rest of a gathered query, with no database at all.
pub(crate) fn run_gathered(g: Gathered) -> R<(Vec<OutCol>, Rows)> {
    let mut ex = Exec::new(&NOTHING);
    ex.now = g.now;
    ex.given = Some(RefCell::new(g.rows));
    let rows = ex.run_plan(&g.plan, None)?;
    Ok((g.plan.columns, rows))
}

/// Values for INSERT ... VALUES: expressions with no table, all worked out
/// before anything changes.
pub(crate) fn values(st: &State, rows: &[Vec<Expr>]) -> R<Rows> {
    let mut b = binder(st);
    b.push_level();
    let bound: Vec<Vec<B>> = rows.iter().map(|r| r.iter().map(|e| b.bind(e)).collect::<R<_>>()).collect::<R<_>>()?;
    let ex = Exec::new(st);
    let empty: [Value; 0] = [];
    let env = Env { row: &empty, up: None };
    bound.iter().map(|r| r.iter().map(|x| ex.eval(x, &env)).collect()).collect()
}

/// For UPDATE and DELETE: the ids of the rows of one table that `filter`
/// selects, each with the values of `exprs` for that row, in id order.
/// The rows of one table in `from` (the one named `qual` there) that pass
/// `filter`, by id, each with `exprs` worked out on its joined row. With a
/// join, a row that matches more than once comes once, with its first match.
pub(crate) fn rows_of(st: &State, from: &From, qual: &str, filter: Option<&Expr>, exprs: &[&Expr]) -> R<Vec<(u64, Vec<Value>)>> {
    run_rows(st, &plan_rows(st, from, qual, filter, exprs, &[])?, &[])
}

/// How an UPDATE or DELETE finds its rows and the values SET gives them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RowsPlan {
    src: Source,
    id_at: B,
    filter: Option<B>,
    xs: Vec<B>,
}

/// Plan what `rows_of` runs. With `values`, for a statement's shape: each
/// placeholder stands for a value of that kind, put in later by `fill_rows`.
pub(crate) fn plan_rows(st: &State, from: &From, qual: &str, filter: Option<&Expr>, exprs: &[&Expr], values: &[Value]) -> R<RowsPlan> {
    let mut b = binder(st);
    b.ptypes = values.iter().map(lit_type).collect();
    b.push_level();
    let mut src = b.plan_from(from, false)?;
    let id_at = B::Col(0, b.levels[0].cols.iter().position(|c| c.qual == qual && c.is_id).ok_or_else(|| Error::Refused(format!("there's no table {qual} here")))?);
    let f = match filter {
        Some(e) => Some(b.bind(e)?),
        None => None,
    };
    let xs: Vec<B> = exprs.iter().map(|e| b.bind(e)).collect::<R<_>>()?;
    let cols = b.levels[0].cols.clone();
    optimize(st, &mut src, f.as_ref(), &cols);
    Ok(RowsPlan { src, id_at, filter: f, xs })
}

/// An expression that does no more than evaluate its parts, whose
/// placeholders can be read from the statement's values when they are met.
fn plain(b: &B) -> bool {
    match b {
        B::Lit(_) | B::Param(_) | B::Col(..) => true,
        B::Neg(x) | B::Not(x) | B::IsNull(x, _) => plain(x),
        B::Arith(_, a, c) | B::Cmp(_, a, c) | B::And(a, c) | B::Or(a, c) => plain(a) && plain(c),
        B::Between(a, l, h, _) => plain(a) && plain(l) && plain(h),
        // Digits the planner chose: never a placeholder.
        B::Func("_scale", l) => matches!(l.as_slice(), [x, B::Lit(_)] if plain(x)),
        _ => false,
    }
}

impl Plan {
    /// Whether the plan kept for a shape can run with its placeholders in
    /// it, as `RowsPlan::runs_kept`: a query of one table that finds its rows
    /// by one whole number, their id or their owner's. Any other way of
    /// finding rows leaves a note of the conditions, for other transactions
    /// to ask again, and they need the values in.
    pub(crate) fn runs_kept(&self, values: &[Value]) -> bool {
        let Body::Select(sp) = &self.body else { return false };
        let SelPlan { source: Some(Source::Scan(sc)), filter, group, having, items, extras, distinct: _, windows } = sp.as_ref() else { return false };
        matches!(&sc.access, Access::Id(B::Param(i)) | Access::Owner(_, B::Param(i)) if matches!(values.get(*i), Some(Value::Int(0..))))
            && self.limit_params == (None, None)
            && windows.is_empty()
            && sc.filters.iter().chain(filter).chain(having).chain(items).chain(extras).all(plain)
            && group.as_ref().is_none_or(|g| g.keys.iter().chain(g.aggs.iter().flat_map(|a| a.arg.iter().chain(a.order.iter().map(|(x, _)| x)))).all(plain))
    }

    /// How kept totals answer it, if they do (`kept_query`).
    pub(crate) fn kept_way(&self, st: &State) -> Option<KeptQ> {
        match &self.body {
            Body::Select(sp) => kept_query(st, sp),
            _ => None,
        }
    }
}

/// `run_planned` for a plan that `runs_kept`, given back whole. `way`: what
/// `kept_way` said of it.
pub(crate) fn run_as_kept(st: &State, p: &Plan, values: &[Value], way: Option<&KeptQ>) -> R<Rows> {
    let mut ex = Exec::new(st);
    ex.vals = values;
    ex.way = Some(way);
    ex.run_plan(p, None)
}

impl RowsPlan {
    /// The table of a plan over one table.
    pub(crate) fn only_tag(&self) -> Option<u32> {
        match &self.src {
            Source::Scan(sc) => Some(sc.tag),
            _ => None,
        }
    }

    /// Whether the plan kept for a shape can run with its placeholders in it,
    /// each read from `values` when it is met: one row by a whole number for
    /// its id, and expressions that only evaluate their parts.
    pub(crate) fn runs_kept(&self, values: &[Value]) -> bool {
        let Source::Scan(sc) = &self.src else { return false };
        matches!(sc.access, Access::Id(B::Param(i)) if matches!(values.get(i), Some(Value::Int(0..))))
            && sc.filters.iter().chain(&self.filter).chain(&self.xs).all(plain)
    }
}

/// `values`: those of a plan run as it is kept; empty for one with them in.
pub(crate) fn run_rows(st: &State, p: &RowsPlan, values: &[Value]) -> R<Vec<(u64, Vec<Value>)>> {
    let mut ex = Exec::new(st);
    ex.vals = values;
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let filter = p.filter.as_ref().filter(|f| !asked(&p.src, f));
    for row in ex.source(&p.src, None)? {
        let env = Env { row: &row, up: None };
        if let Some(f) = filter {
            if truth(ex.eval(f, &env)?, "WHERE")? != Some(true) {
                continue;
            }
        }
        // NULL: the table is on the missing side of a LEFT JOIN here.
        let Value::Int(id) = ex.eval(&p.id_at, &env)? else { continue };
        if !seen.insert(id) {
            continue;
        }
        let vals = p.xs.iter().map(|x| ex.eval(x, &env)).collect::<R<Vec<_>>>()?;
        out.push((id as u64, vals));
    }
    out.sort_by_key(|(id, _)| *id);
    Ok(out)
}

/// What `run_rows` finds for a plan that `runs_kept`: the one row with its
/// id, by its key and as it is stored, and the values SET gives it. The same
/// conditions in the same order, and the row is looked up once.
pub(crate) fn run_point<'a>(st: &'a State, tag: u32, p: &RowsPlan, values: &[Value]) -> R<Option<(Cow<'a, Key>, Cow<'a, Row>, Vec<Value>)>> {
    let Source::Scan(sc) = &p.src else { unreachable!("runs_kept") };
    let Access::Id(B::Param(i)) = &sc.access else { unreachable!("runs_kept") };
    let Some(Value::Int(id)) = values.get(*i) else { unreachable!("runs_kept") };
    debug_assert_eq!(sc.tag, tag);
    let id = *id as u64;
    st.note(|s| {
        s.rows.insert((tag, id));
    });
    let Some(key) = st.ids[&tag].get(&id) else { return Ok(None) };
    st.tick()?;
    let row = st.rows.get(&key).expect("every id has its row");
    Ok(point_values(st, p, values, &key, &row)?.map(|new| (key, row, new)))
}

/// `run_point` once the row is found: what SET comes to, or None if the row
/// doesn't pass. It looks at nothing in the database but this row.
pub(crate) fn point_values(st: &State, p: &RowsPlan, values: &[Value], key: &Key, row: &Row) -> R<Option<Vec<Value>>> {
    let Source::Scan(sc) = &p.src else { unreachable!("runs_kept") };
    let mut ex = Exec::new(st);
    ex.vals = values;
    let vals: Vec<Value> = sc.srcs.iter().enumerate().map(|(k, s)| if sc.need.as_ref().is_none_or(|n| n[k]) { read_src(*s, key, row) } else { Value::Null }).collect();
    let env = Env { row: &vals, up: None };
    for f in &sc.filters {
        if truth(ex.eval(f, &env)?, "a condition")? != Some(true) {
            return Ok(None);
        }
    }
    if let Some(f) = &p.filter {
        if truth(ex.eval(f, &env)?, "WHERE")? != Some(true) {
            return Ok(None);
        }
    }
    let new = p.xs.iter().map(|x| ex.eval(x, &env)).collect::<R<Vec<_>>>()?;
    Ok(Some(new))
}

impl RowsPlan {
    /// For a plan that `runs_kept`: the one table's id it asks for, the
    /// conditions besides, and what each value of SET is worked out from.
    pub(crate) fn one_row(&self) -> Option<(usize, &[Src], Vec<&B>, &[B])> {
        let Source::Scan(sc) = &self.src else { return None };
        let Access::Id(B::Param(i)) = &sc.access else { return None };
        (sc.offset == 0).then(|| (*i, sc.srcs.as_slice(), sc.filters.iter().chain(&self.filter).collect(), self.xs.as_slice()))
    }

    /// Whether `one_row` asks for nothing but the id it is found by.
    pub(crate) fn only_id(&self) -> bool {
        let Some((id, srcs, conds, _)) = self.one_row() else { return false };
        let is_id = |x: &B| matches!(x, B::Col(0, i) if srcs.get(*i) == Some(&Src::Id));
        let is_it = |x: &B| matches!(x, B::Param(i) if *i == id);
        conds.iter().all(|b| matches!(b, B::Cmp("=", a, c) if is_id(a) && is_it(c) || is_it(a) && is_id(c)))
    }

    /// Whether a row, as it is given, passes the conditions of `one_row`.
    pub(crate) fn row_passes(&self, st: &State, key: &Key, row: &Row, values: &[Value]) -> R<bool> {
        let Some((_, srcs, conds, _)) = self.one_row() else { return Ok(false) };
        let mut ex = Exec::new(st);
        ex.vals = values;
        let vals: Vec<Value> = srcs.iter().map(|s| read_src(*s, key, row)).collect();
        let env = Env { row: &vals, up: None };
        for f in conds {
            if truth(ex.eval(f, &env)?, "WHERE")? != Some(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Whether a condition that holds for two values of a number holds for every
/// value between: so it can be asked of the least and the most a row may come
/// to. `number`: whether the column at a place may be added to.
pub(crate) fn holds_between(b: &B, number: &dyn Fn(usize) -> bool) -> bool {
    fn free(b: &B, number: &dyn Fn(usize) -> bool) -> bool {
        match b {
            B::Lit(_) | B::Param(_) => true,
            B::Col(up, i) => *up == 0 && !number(*i),
            B::Neg(x) | B::Not(x) | B::IsNull(x, _) => free(x, number),
            B::Arith(_, a, c) | B::Cmp(_, a, c) | B::And(a, c) | B::Or(a, c) => free(a, number) && free(c, number),
            B::Between(a, l, h, _) => free(a, number) && free(l, number) && free(h, number),
            _ => false,
        }
    }
    let col = |x: &B| matches!(x, B::Col(0, _));
    let fixed = |x: &B| matches!(x, B::Lit(_) | B::Param(_));
    free(b, number)
        || match b {
            B::And(a, c) => holds_between(a, number) && holds_between(c, number),
            B::Cmp("=" | "<" | "<=" | ">" | ">=", a, c) => col(a) && fixed(c) || fixed(a) && col(c),
            B::Between(a, l, h, false) => col(a) && fixed(l) && fixed(h),
            // Adding never makes a value NULL, or a NULL a value.
            B::IsNull(a, _) => col(a),
            _ => false,
        }
}

// ---- Plans kept for a statement's shape -------------------------------------------
//
// A plan made with placeholders where the statement's values stand, and the
// values put in before it runs. Nothing that runs a plan ever meets a
// placeholder: `fill` leaves none, and one left by mistake stops the
// statement ("placeholder n has no value") and never gives a wrong answer.
// Whoever keeps such a plan first checks that, filled, it is the very plan
// made from the statement as written.

/// Plan a query whose values are placeholders: `values` gives the kind of each.
pub(crate) fn plan_shape(st: &State, q: &Query, values: &[Value]) -> R<Plan> {
    let mut b = binder(st);
    b.ptypes = values.iter().map(lit_type).collect();
    b.plan_query(q)
}

/// The columns a query will give, for a client that asks before it has the values.
pub(crate) fn columns(st: &State, q: &Query, params: usize) -> R<Vec<OutCol>> {
    let mut b = binder(st);
    b.ptypes = vec![None; params];
    Ok(b.plan_query(q)?.columns)
}

/// A kept plan with a statement's values in.
pub(crate) fn fill(p: &Plan, values: &[Value]) -> R<Plan> {
    let mut p = p.clone();
    fill_plan(&mut p, values)?;
    Ok(p)
}

pub(crate) fn fill_rows(p: &RowsPlan, values: &[Value]) -> R<RowsPlan> {
    let mut p = p.clone();
    let RowsPlan { src, id_at, filter, xs } = &mut p;
    fill_source(src, values)?;
    fill_b(id_at, values)?;
    for x in filter.iter_mut().chain(xs.iter_mut()) {
        fill_b(x, values)?;
    }
    Ok(p)
}

fn fill_value(values: &[Value], i: usize) -> R<Value> {
    values.get(i).cloned().ok_or_else(|| Error::Refused(format!("placeholder {} has no value", i + 1)))
}

fn fill_b(b: &mut B, v: &[Value]) -> R<()> {
    match b {
        B::Param(i) => *b = B::Lit(fill_value(v, *i)?),
        B::Lit(_) | B::Col(..) => {}
        B::Neg(x) => {
            let was_value = matches!(x.as_ref(), B::Param(_));
            fill_b(x, v)?;
            // As the binder reads -1: a number, not an expression.
            match x.as_ref() {
                B::Lit(Value::Int(n)) if was_value && *n != i64::MIN => *b = B::Lit(Value::Int(-n)),
                B::Lit(Value::Dec { v: d, s }) if was_value => *b = B::Lit(Value::Dec { v: -d, s: *s }),
                _ => {}
            }
        }
        B::Rep(x) | B::Not(x) | B::IsNull(x, _) | B::Cast(x, _) => fill_b(x, v)?,
        B::Arith(_, a, c) | B::Cmp(_, a, c) | B::And(a, c) | B::Or(a, c) | B::Like(a, c, _) => {
            fill_b(a, v)?;
            fill_b(c, v)?;
        }
        B::InList(a, l, _) => {
            fill_b(a, v)?;
            for x in l {
                fill_b(x, v)?;
            }
        }
        B::Between(a, l, h, _) => {
            fill_b(a, v)?;
            fill_b(l, v)?;
            fill_b(h, v)?;
        }
        B::Func(_, args) => {
            for x in args {
                fill_b(x, v)?;
            }
        }
        B::Case(o, w, e) => {
            for x in o.iter_mut().chain(e.iter_mut()) {
                fill_b(x, v)?;
            }
            for (c, x) in w {
                fill_b(c, v)?;
                fill_b(x, v)?;
            }
        }
        B::Sub(p) | B::Exists(p, _) => fill_plan(p, v)?,
        B::InSub(a, p, _) => {
            fill_b(a, v)?;
            fill_plan(p, v)?;
        }
    }
    Ok(())
}

fn fill_plan(p: &mut Plan, v: &[Value]) -> R<()> {
    let Plan { id: _, body, order: _, limit, offset, limit_params, columns: _, outer: _ } = p;
    let count = |i: usize| -> R<u64> {
        let x = fill_value(v, i)?;
        match crate::types::fit(&x, &Type::Int { bits: 64, unsigned: true }) {
            Ok(Value::Int(n)) => Ok(n as u64),
            _ => refuse(format!("LIMIT and OFFSET take a whole number, not {}", describe(&x))),
        }
    };
    if let Some(i) = limit_params.0.take() {
        *limit = Some(count(i)?);
    }
    if let Some(i) = limit_params.1.take() {
        *offset = count(i)?;
    }
    fill_body(body, v)
}

fn fill_body(b: &mut Body, v: &[Value]) -> R<()> {
    match b {
        Body::Select(sp) => {
            let SelPlan { source, filter, group, having, items, extras, distinct: _, windows } = sp.as_mut();
            if let Some(s) = source {
                fill_source(s, v)?;
            }
            for x in filter.iter_mut().chain(having.iter_mut()).chain(items.iter_mut()).chain(extras.iter_mut()) {
                fill_b(x, v)?;
            }
            if let Some(GroupPlan { keys, width: _, aggs }) = group {
                for x in keys {
                    fill_b(x, v)?;
                }
                for AggSpec { f: _, arg, distinct: _, order, sep: _ } in aggs {
                    for x in arg.iter_mut().chain(order.iter_mut().map(|(x, _)| x)) {
                        fill_b(x, v)?;
                    }
                }
            }
            for WinSpec { f: _, partition, order } in windows {
                for x in partition.iter_mut().chain(order.iter_mut().map(|(x, _)| x)) {
                    fill_b(x, v)?;
                }
            }
            Ok(())
        }
        Body::Union(l, r, _, _) => {
            fill_body(l, v)?;
            fill_body(r, v)
        }
    }
}

fn fill_source(s: &mut Source, v: &[Value]) -> R<()> {
    match s {
        Source::Scan(sc) => {
            let Scan { table: _, alias: _, tag: _, srcs: _, types: _, offset: _, nullable: _, filters, access, need: _, slots: _ } = sc.as_mut();
            for x in filters {
                fill_b(x, v)?;
            }
            match access {
                Access::All => {}
                Access::Id(x) | Access::Owner(_, x) => fill_b(x, v)?,
                Access::Ids(l) => {
                    for x in l {
                        fill_b(x, v)?;
                    }
                }
                Access::Spans { index: _, spans } => {
                    for x in spans.iter_mut().flat_map(|(l, h)| [l, h]).flatten() {
                        fill_b(x, v)?;
                    }
                }
                Access::Index { name: _, eq, lo, hi } => {
                    for x in eq.iter_mut().chain(lo.iter_mut()).chain(hi.iter_mut()) {
                        fill_b(x, v)?;
                    }
                }
            }
            Ok(())
        }
        Source::Derived { plan, alias: _ } => fill_plan(plan, v),
        Source::Join { kind: _, left, right, on, start: _, mid: _, end: _, method } => {
            fill_source(left, v)?;
            fill_source(right, v)?;
            if let Some(x) = on {
                fill_b(x, v)?;
            }
            match method {
                Method::Nested | Method::Lateral => {}
                Method::Hash { left, right } => {
                    for x in left.iter_mut().chain(right.iter_mut()) {
                        fill_b(x, v)?;
                    }
                }
                Method::Lookup { left, via: _ } => fill_b(left, v)?,
            }
            Ok(())
        }
    }
}

/// Whether a condition on one table's row gives the same answer whenever it
/// is asked: it reads that row and constants only.
fn replayable(b: &B) -> bool {
    let mut ok = !unsteady(b);
    walk(b, &mut |x| ok &= !matches!(x, B::Col(1.., _) | B::Rep(_)));
    ok
}

/// Whether a stored row passes the conditions of a read noted earlier. A
/// condition that can't be worked out counts as passed: the read then waits.
pub(crate) fn scan_passes(st: &State, note: &crate::db::ScanNote, key: &Key, row: &Row) -> bool {
    let ex = Exec::new(st);
    let vals: Vec<Value> = note.srcs.iter().map(|s| read_src(*s, key, row)).collect();
    let env = Env { row: &vals, up: None };
    note.filters.iter().all(|f| !matches!(ex.eval(f, &env).and_then(|v| truth(v, "a condition")), Ok(None | Some(false))))
}

// ---- EXPLAIN ------------------------------------------------------------------------

/// No columns at all, of any level: can be worked out before running.
fn closed(b: &B) -> bool {
    let mut ok = !b_has_sub(b);
    walk(b, &mut |x| ok &= !matches!(x, B::Col(..) | B::Rep(_)));
    ok
}

fn access_closed(a: &Access) -> bool {
    match a {
        Access::All => true,
        Access::Id(k) | Access::Owner(_, k) => closed(k),
        Access::Ids(l) => l.iter().all(closed),
        Access::Spans { spans, .. } => spans.iter().all(|(l, h)| l.iter().chain(h).all(closed)),
        Access::Index { eq, lo, hi, .. } => eq.iter().all(closed) && lo.iter().all(closed) && hi.iter().all(closed),
    }
}

struct Explainer<'a> {
    ex: Exec<'a>,
    lines: Vec<String>,
}

/// Upper bounds worked out before a query runs: stored rows read, and rows given.
#[derive(Clone, Copy)]
struct Cost {
    read: u64,
    out: u64,
}

impl Explainer<'_> {
    fn line(&mut self, depth: usize, s: String) {
        self.lines.push(format!("{}{s}", "  ".repeat(depth)));
    }

    /// Lines for the subqueries in an expression; what they read if each
    /// runs once, split into those that do (they read no outer value) and
    /// those that may run again for each outer row.
    fn subqueries(&mut self, b: &B, depth: usize) -> (u64, u64) {
        let mut found: Vec<Plan> = Vec::new();
        walk(b, &mut |x| {
            if let B::Sub(p) | B::InSub(_, p, _) | B::Exists(p, _) = x {
                found.push((**p).clone());
            }
        });
        let (mut once, mut each) = (0u64, 0u64);
        for p in found {
            let how = if p.outer.is_empty() { "runs once".to_string() } else { format!("runs for each outer row, kept by the {} outer value(s) it reads", p.outer.len()) };
            self.line(depth, format!("subquery, {how}:"));
            let c = self.plan(&p, depth + 1);
            if p.outer.is_empty() {
                once = once.saturating_add(c.read);
            } else {
                each = each.saturating_add(c.read);
            }
        }
        (once, each)
    }

    /// The most rows one value can find through a lookup join.
    fn per_key(&self, sc: &Scan, via: &Via) -> u64 {
        match via {
            Via::Id => 1,
            Via::Owner(d) => {
                let mut count: HashMap<u64, u64> = HashMap::new();
                for key in self.ex.st.ids[&sc.tag].values() {
                    if key.len() > *d + 1 {
                        *count.entry(key[*d].1).or_default() += 1;
                    }
                }
                count.into_values().max().unwrap_or(0)
            }
            Via::Index(name) => self.ex.st.indexes[&sc.tag].iter().find(|i| &i.name == name).map_or(0, |ix| match self.ex.st.fresh_index(sc.tag, ix) {
                Ok(()) => ix.most_same(),
                // Not known until it is brought up to date: at most every row.
                Err(_) => self.ex.st.ids[&sc.tag].len(),
            }),
        }
    }

    /// Lines for a source, and the most it reads and gives.
    fn source(&mut self, s: &Source, depth: usize) -> Cost {
        match s {
            Source::Scan(sc) => {
                let total = self.ex.st.ids[&sc.tag].len() as u64;
                let how = match &sc.access {
                    Access::All => "every row".to_string(),
                    Access::Id(_) => "one row by id".to_string(),
                    Access::Ids(l) => format!("{} ids", l.len()),
                    Access::Spans { index, spans } => {
                        let of = index.as_ref().map_or("ids".to_string(), |n| format!("index {n}"));
                        if spans.len() == 1 { format!("{of}, a range") } else { format!("{of}, {} values or ranges", spans.len()) }
                    }
                    Access::Owner(d, _) => {
                        let owner = self.ex.st.table_of_tag(sc.tag).map(|t| crate::db::chain(&self.ex.st.tables, t)).and_then(|up| up.get(*d).cloned()).unwrap_or_default();
                        format!("the rows of one {owner}, stored together")
                    }
                    Access::Index { name, eq, lo, hi } => {
                        let mut t = format!("index {name}");
                        if !eq.is_empty() {
                            t += &format!(", {} column(s) equal", eq.len());
                        }
                        if lo.is_some() || hi.is_some() {
                            t += ", a range";
                        }
                        t
                    }
                };
                let rows = if access_closed(&sc.access) {
                    let empty: [Value; 0] = [];
                    self.ex.counting.set(true);
                    let n = match self.ex.candidates(sc, &sc.access, &Env { row: &empty, up: None }) {
                        Ok(Some(c)) => c.len() as u64,
                        _ => total,
                    };
                    self.ex.counting.set(false);
                    n
                } else {
                    total
                };
                let name = if sc.alias == sc.table { sc.table.clone() } else { format!("{} as {}", sc.table, sc.alias) };
                let cond = if sc.filters.is_empty() { String::new() } else { format!(", then {} condition(s)", sc.filters.len()) };
                let exact = if access_closed(&sc.access) { "" } else { "at most " };
                self.line(depth, format!("read {name}: {how}{cond} ({exact}{rows} of {total} rows)"));
                Cost { read: rows, out: rows }
            }
            Source::Derived { plan, alias } => {
                self.line(depth, format!("query as {alias}:"));
                self.plan(plan, depth + 1)
            }
            Source::Join { kind, left, right, method, on, .. } => {
                let k = match kind {
                    JoinKind::Inner => "join",
                    JoinKind::Left => "left join",
                    JoinKind::Cross => "cross join",
                };
                let m = match method {
                    Method::Nested => "each left row with each right row".to_string(),
                    Method::Lateral => "for each left row, the right query run with its values".to_string(),
                    Method::Hash { left, .. } => format!("hash table on {} column(s) of the right side", left.len()),
                    Method::Lookup { via, .. } => match via {
                        Via::Id => "for each left row, the right row by id".to_string(),
                        Via::Owner(_) => "for each left row, the right rows it owns".to_string(),
                        Via::Index(n) => format!("for each left row, the right rows through index {n}"),
                    },
                };
                self.line(depth, format!("{k}: {m}"));
                let l = self.source(left, depth + 1);
                let (r_read, r_out) = match (method, right.as_ref()) {
                    (Method::Lookup { via, .. }, Source::Scan(sc)) => {
                        let per = self.per_key(sc, via);
                        let name = if sc.alias == sc.table { sc.table.clone() } else { format!("{} as {}", sc.table, sc.alias) };
                        self.line(depth + 1, format!("read {name}: at most {per} row(s) for each left row"));
                        (l.out.saturating_mul(per), per)
                    }
                    _ => {
                        let r = self.source(right, depth + 1);
                        // A LATERAL query runs once for each left row.
                        let times = if *method == Method::Lateral { l.out } else { 1 };
                        (r.read.saturating_mul(times), r.out)
                    }
                };
                let pairs = l.out.saturating_mul(r_out.max(1));
                let (once, each) = match on {
                    Some(on) => self.subqueries(on, depth + 1),
                    None => (0, 0),
                };
                Cost { read: l.read.saturating_add(r_read).saturating_add(once).saturating_add(each.saturating_mul(pairs)), out: pairs }
            }
        }
    }

    fn body(&mut self, b: &Body, depth: usize) -> Cost {
        match b {
            Body::Union(l, r, all, _) => {
                self.line(depth, if *all { "union all:".into() } else { "union, without repeats:".into() });
                let a = self.body(l, depth + 1);
                let c = self.body(r, depth + 1);
                Cost { read: a.read.saturating_add(c.read), out: a.out.saturating_add(c.out) }
            }
            Body::Select(sp) => {
                if let Some(q) = kept_query(self.ex.st, sp) {
                    if let Some(c) = self.kept(sp, &q, depth) {
                        return c;
                    }
                }
                if let Some(g) = &sp.group {
                    self.line(depth, format!("group on {} value(s), {} aggregate(s)", g.keys.len(), g.aggs.len()));
                }
                if sp.distinct {
                    self.line(depth, "without repeated rows".into());
                }
                let (mut once, mut each) = (0u64, 0u64);
                let mut add = |(o, e): (u64, u64)| {
                    once = once.saturating_add(o);
                    each = each.saturating_add(e);
                };
                if let Some(h) = &sp.having {
                    self.line(depth, "keep groups by HAVING".into());
                    add(self.subqueries(h, depth + 1));
                }
                if let Some(f) = &sp.filter {
                    self.line(depth, "keep rows by WHERE".into());
                    add(self.subqueries(f, depth + 1));
                }
                for i in sp.items.iter().chain(&sp.extras) {
                    add(self.subqueries(i, depth));
                }
                let src = match &sp.source {
                    Some(s) => self.source(s, depth),
                    None => {
                        self.line(depth, "no table".into());
                        Cost { read: 0, out: 1 }
                    }
                };
                // A subquery that reads outer values runs at most once for each row FROM gives.
                let read = src.read.saturating_add(once).saturating_add(each.saturating_mul(src.out));
                self.line(depth, format!("cost: at most {read} rows read"));
                let out = match &sp.group {
                    Some(g) if g.keys.is_empty() => 1,
                    _ => src.out,
                };
                Cost { read, out }
            }
        }
    }

    /// Lines for a select answered from kept totals, with what it reads:
    /// no rows. None when that isn't sure before it runs (a value that
    /// comes from an outer row may not be a whole number, and then rows are
    /// read): the usual lines say what that costs.
    fn kept(&mut self, sp: &SelPlan, q: &KeptQ, depth: usize) -> Option<Cost> {
        if !q.eqs.iter().all(|(_, b)| closed(b)) {
            return None;
        }
        let place = match self.ex.kept_place(q, None) {
            Ok(Ok(p)) => p,
            _ => return None,
        };
        let t = self.ex.st.table_of_tag(q.tag)?.name.clone();
        let ends = q.aggs.iter().filter_map(|a| if let KAgg::Ends(_, n) = a { Some(n.clone()) } else { None }).collect::<Vec<_>>();
        let via = if ends.is_empty() { String::new() } else { format!(", smallest and largest through index {}", ends.join(", ")) };
        let out = match (q.by, &place) {
            (None, _) => {
                self.line(depth, format!("kept totals of {t}{via}: no rows read"));
                1
            }
            (Some(d), p) => {
                let owner = self.ex.st.table_of_tag(q.chain[d])?.name.clone();
                let n = match p {
                    None => 0,
                    Some(k) if k.len() > d => self.ex.st.kept.contains_key(&(q.tag, k.clone())) as u64,
                    Some(k) => self.ex.st.kept.range((q.tag, k.clone())..(q.tag + 1, Key::new())).take_while(|(e, _)| e.1.starts_with(k)).filter(|(e, _)| e.1.len() == d + 1).count() as u64,
                };
                self.line(depth, format!("kept totals of {t}, one group for each {owner} that has rows ({n}){via}: no rows read"));
                n
            }
        };
        let (mut once, mut each) = (0u64, 0u64);
        for b in sp.items.iter().chain(&sp.extras).chain(&sp.having) {
            let (o, e) = self.subqueries(b, depth);
            once = once.saturating_add(o);
            each = each.saturating_add(e);
        }
        let read = once.saturating_add(each.saturating_mul(out));
        self.line(depth, format!("cost: at most {read} rows read"));
        Some(Cost { read, out })
    }

    fn plan(&mut self, p: &Plan, depth: usize) -> Cost {
        if let Some((tp, q)) = kept_top(self.ex.st, p) {
            let Body::Select(sp0) = &p.body else { unreachable!() };
            // A subquery in HAVING runs for every entry walked, which may be
            // more than n: then the usual bound, over every row, is the one given.
            if sp0.having.as_ref().is_none_or(|h| !b_has_sub(h)) && q.eqs.iter().all(|(_, b)| closed(b)) && matches!(self.ex.kept_place(&q, None), Ok(Ok(_))) {
                let n = p.offset.saturating_add(p.limit.unwrap());
                self.line(depth, format!("top list {}: the first {n} entries, largest first, then HAVING if any: no rows read", tp.name));
                let Body::Select(sp) = &p.body else { unreachable!() };
                let mut read = 0u64;
                for b in sp.items.iter().chain(&sp.having) {
                    let (o, e) = self.subqueries(b, depth);
                    read = read.saturating_add(o).saturating_add(e.saturating_mul(n));
                }
                self.line(depth, format!("cost: at most {read} rows read"));
                return Cost { read, out: p.limit.unwrap() };
            }
        }
        if let Some(l) = p.limit {
            self.line(depth, if p.offset > 0 { format!("rows {} to {}", p.offset + 1, p.offset + l) } else { format!("first {l} rows") });
        }
        if !p.order.is_empty() {
            self.line(depth, format!("sort on {} value(s)", p.order.len()));
        }
        if let Some(t) = top_by_id(self.ex.st, p) {
            let end = if t.desc { "highest" } else { "lowest" };
            let unless = if t.wide { "" } else { ", unless few rows pass" };
            self.line(depth, format!("stops when it has enough: {} is read by id, {end} first{unless}", t.scan.alias));
        }
        let c = self.body(&p.body, depth);
        Cost { read: c.read, out: p.limit.map_or(c.out, |l| c.out.min(l)) }
    }
}

/// The most stored rows a query will read, as EXPLAIN works it out.
pub(crate) fn bound(st: &State, q: &Query) -> R<u64> {
    let p = plan(st, q)?;
    let mut e = Explainer { ex: Exec::new(st), lines: Vec::new() };
    Ok(e.plan(&p, 0).read)
}

/// EXPLAIN: how a query will run, and the most stored rows it will read,
/// worked out before it runs. With `analyze`, it then runs, and the rows it
/// really read and gave are added.
pub(crate) fn explain(st: &State, q: &Query, analyze: bool) -> R<Vec<String>> {
    let p = plan(st, q)?;
    let mut e = Explainer { ex: Exec::new(st), lines: Vec::new() };
    let c = e.plan(&p, 0);
    let mut lines = e.lines;
    if analyze {
        let ex = Exec::new(st);
        let rows = ex.run_plan(&p, None)?;
        let kept = if ex.kept_used.get() > 0 { format!(", {} part(s) answered from kept totals", ex.kept_used.get()) } else { String::new() };
        lines.push(format!("ran: {} rows given, {} rows read (at most {} worked out before){kept}", rows.len(), ex.read.get(), c.read));
    }
    Ok(lines)
}

// ---- Expressions on one row: worked-out columns and CHECKs ----------------------------

/// What a table's worked-out columns and CHECKs become, ready to run on each row.
#[derive(Clone, Debug, Default)]
pub(crate) struct Compiled {
    /// Worked-out columns in the order written: visible place, stored place, expression.
    pub gens: Vec<(usize, usize, B)>,
    /// CHECKs on a row's own columns: name, expression.
    pub checks: Vec<(String, B)>,
    /// CHECKs on the total of a column under each direct owner.
    pub sums: Vec<SumCheck>,
}

/// `SUM(col) >= n` (or `<=`, `>`, `<`), held for the rows under each row of
/// the table's direct owner. An owner with no rows has a total of 0.
#[derive(Clone, Debug)]
pub(crate) struct SumCheck {
    pub name: String,
    /// The stored place summed, and its scale.
    pub pos: usize,
    pub scale: u8,
    pub op: &'static str,
    pub bound: Value,
}

impl SumCheck {
    /// Whether a total (None: past 128 bits) keeps the check.
    pub fn holds(&self, total: Option<i128>) -> Result<bool, String> {
        let Some(t) = total else { return Err(format!("check {} can't be held: a total is past what 128 bits hold", self.name)) };
        let o = compare(&Value::Dec { v: t, s: self.scale }, &self.bound)?.unwrap();
        Ok(cmp_op(self.op, o))
    }
}

/// Bind a table's worked-out columns and CHECKs, or say why one can't be.
/// Each may read the row's own columns (not its id or its owners' ids, which
/// a move changes), worked-out columns only if written before, and no
/// subquery, aggregate, window, or value that changes from one run to the next.
pub(crate) fn compile(st: &State, t: &crate::catalog::Table) -> R<Compiled> {
    let vis_kept = st.tables.meta(t);
    let vis = &vis_kept.vis;
    let mut b = binder(st);
    b.push_level();
    for v in vis.iter() {
        b.top().cols.push(Col { qual: t.name.clone(), name: v.name.clone(), ty: Some(v.ty.clone()), inst: 0, is_id: v.src == Src::Id, tag: Some(t.tag), not_null: !v.nullable, rank: 0, shown: (v.shown != v.name).then(|| v.shown.clone()) });
    }
    let n = t.also.len();
    let gen_place = |j: usize| vis.iter().position(|v| v.src == Src::Col(n + j)).unwrap();
    let mut out = Compiled::default();
    let check_b = |x: &B, what: &str, later: &dyn Fn(usize) -> bool| -> R<()> {
        let mut err = None;
        walk(x, &mut |y| match y {
            B::Col(0, i) => {
                if matches!(vis[*i].src, Src::Id | Src::Owner(_)) {
                    err = Some(format!("{what} can't read {}: it changes when a row moves, or is given out", vis[*i].name));
                } else if later(*i) {
                    err = Some(format!("{what} can't read {}: it is worked out after", vis[*i].name));
                }
            }
            B::Func(f @ ("rand" | "uuid" | "now" | "curdate"), _) => err = Some(format!("{what} can't use {}(): its value changes from one run to the next", f.to_uppercase())),
            _ => {}
        });
        if b_has_sub(x) {
            err = Some(format!("{what} can't hold a subquery"));
        }
        match err {
            Some(e) => refuse(e),
            None => Ok(()),
        }
    };
    let gen_places: Vec<usize> = t.columns.iter().enumerate().filter(|(_, c)| c.generated.is_some()).map(|(j, _)| gen_place(j)).collect();
    for (j, c) in t.columns.iter().enumerate() {
        let Some(sql) = &c.generated else { continue };
        let e = crate::sql::parse_expr(sql).map_err(Error::Refused)?;
        let x = b.bind(&e)?;
        let me = gen_place(j);
        check_b(&x, &format!("column {}", c.name), &|i| gen_places.contains(&i) && i >= me)?;
        out.gens.push((me, n + j, x));
    }
    for ch in &t.checks {
        let e = crate::sql::parse_expr(&ch.sql).map_err(Error::Refused)?;
        if let Some(sc) = sum_check(t, &vis, &ch.name, &e)? {
            out.sums.push(sc);
            continue;
        }
        let x = b.bind(&e)?;
        check_b(&x, &format!("check {}", ch.name), &|_| false)?;
        out.checks.push((ch.name.clone(), x));
    }
    Ok(out)
}

/// `SUM(col) op n` or `n op SUM(col)`, as a check on totals; None if the
/// check has no aggregate; refused if it has one any other way.
fn sum_check(t: &crate::catalog::Table, vis: &[crate::db::Vis], name: &str, e: &Expr) -> R<Option<SumCheck>> {
    if !has_agg(e) {
        return Ok(None);
    }
    let how = format!("check {name}: a check on totals is SUM(column) >= n, <= n, > n or < n, with n a number");
    let Expr::Cmp(op, a, c) = e else { return refuse(how) };
    let (agg, lit, op) = match (a.as_ref(), c.as_ref()) {
        (Expr::Agg { .. }, x) => (a.as_ref(), x, *op),
        (x, Expr::Agg { .. }) => (c.as_ref(), x, match *op { "<" => ">", "<=" => ">=", ">" => "<", ">=" => "<=", o => o }),
        _ => return refuse(how),
    };
    let Expr::Agg { f: AggF::Sum, arg: Some(arg), distinct: false } = agg else { return refuse(how) };
    let Expr::Col(_, col) = arg.as_ref() else { return refuse(how) };
    let bound = match lit {
        Expr::Lit(v @ (Value::Int(_) | Value::Dec { .. })) => v.clone(),
        Expr::Neg(x) => match x.as_ref() {
            Expr::Lit(v @ (Value::Int(_) | Value::Dec { .. })) => arith(Arith::Sub, &Value::Int(0), v).map_err(Error::Refused)?,
            _ => return refuse(how),
        },
        _ => return refuse(how),
    };
    if !matches!(op, ">=" | "<=" | ">" | "<") {
        return refuse(how);
    }
    if t.parent.is_none() {
        return refuse(format!("check {name}: a total is checked under each owner, and {} isn't IN another table", t.name));
    }
    let v = vis.iter().find(|v| &v.name == col).ok_or_else(|| Error::Refused(format!("{} has no column {col}", t.name)))?;
    let (Src::Col(pos), scale) = (v.src, match v.ty {
        Type::Int { .. } => 0,
        Type::Decimal { s, .. } => s,
        _ => return refuse(format!("check {name}: SUM({col}) adds whole numbers or decimals")),
    }) else {
        return refuse(format!("check {name}: SUM({col}) adds a column of the table"));
    };
    let sc = SumCheck { name: name.to_string(), pos, scale, op, bound };
    // An owner with no rows has a total of 0, so 0 must keep the check.
    if !sc.holds(Some(0)).map_err(Error::Refused)? {
        return refuse(format!("check {name}: an owner with no {} has a total of 0, which this check refuses", t.name));
    }
    Ok(Some(sc))
}

/// Evaluate a bound row expression on a row's visible values.
pub(crate) fn eval_row(st: &State, b: &B, vals: &[Value]) -> R<Value> {
    Exec::new(st).eval(b, &Env { row: vals, up: None })
}

/// Whether a CHECK's value lets a row in: true and NULL do, as in MySQL.
pub(crate) fn check_passes(v: Value, name: &str) -> R<bool> {
    Ok(truth(v, &format!("check {name}"))? != Some(false))
}

// ---- Kept totals ----------------------------------------------------------------------
//
// The database keeps, for every table and every place its rows sit under
// (the whole table, or one row of an owner at any level), how many rows
// there are and, for each whole-number and decimal column, how many aren't
// NULL and their sum (`Tally` in db.rs). A query over one table whose WHERE
// only names owners, grouped on nothing or on one owner, with COUNT, SUM
// and AVG, is answered from those numbers without reading a row. MIN and
// MAX come from an index on (owner, column) or on the column alone. With a
// top list, ORDER BY the total DESC LIMIT n reads n entries of the list.
// Anything else, or a value that isn't a whole number, reads rows as before.

/// What a kept aggregate is made from.
#[derive(Clone, Debug)]
enum KAgg {
    /// Rows.
    Rows,
    /// Values that aren't NULL in this stored place.
    NonNull(usize),
    /// The sum of this stored place, at this scale.
    Sum(usize, u8),
    /// The smallest (false) or largest (true) value, through this index.
    Ends(bool, String),
}

/// A query a `select` can answer from kept totals.
#[derive(Clone, Debug)]
pub(crate) struct KeptQ {
    tag: u32,
    /// Tags of the table's owners from the top, then its own.
    chain: Vec<u32>,
    /// owner = value: the owner's level and the value.
    eqs: Vec<(usize, B)>,
    /// GROUP BY one owner column: its level.
    by: Option<usize>,
    aggs: Vec<KAgg>,
    /// Places of the group's first row that are read: each an owner column, by level.
    reps: Vec<(usize, usize)>,
    width: usize,
}

/// Whether a select can be answered from kept totals, and how.
pub(crate) fn kept_query(st: &State, sp: &SelPlan) -> Option<KeptQ> {
    if st.kept_off || !sp.windows.is_empty() {
        return None;
    }
    let Some(Source::Scan(sc)) = &sp.source else { return None };
    let g = sp.group.as_ref()?;
    if sc.nullable || g.keys.len() > 1 || sc.offset != 0 {
        return None;
    }
    let t = st.table_of_tag(sc.tag)?;
    let mut chain: Vec<u32> = crate::db::chain(&st.tables, t).iter().map(|n| st.tables[n].tag).collect();
    chain.push(sc.tag);
    let owner = |b: &B| -> Option<usize> {
        match b {
            B::Col(0, p) => match sc.srcs.get(*p)? {
                Src::Owner(d) => Some(*d),
                _ => None,
            },
            _ => None,
        }
    };
    // A value that doesn't read this level's row, and is the same for every
    // row: RAND() and UUID() give each row their own.
    let outside = |b: &B| local_refs(b).is_empty() && !b_has_sub(b) && {
        let mut ok = true;
        walk(b, &mut |x| ok &= !matches!(x, B::Rep(_) | B::Func("rand" | "uuid", _)));
        ok
    };
    let mut eqs = Vec::new();
    if let Some(f) = &sp.filter {
        for c in conjuncts(f) {
            let B::Cmp("=", a, b) = c else { return None };
            match (owner(a), owner(b)) {
                (Some(d), None) if outside(b) => eqs.push((d, (**b).clone())),
                (None, Some(d)) if outside(a) => eqs.push((d, (**a).clone())),
                _ => return None,
            }
        }
    }
    if sc.filters.len() != eqs.len() {
        return None;
    }
    let by = match g.keys.first() {
        None => None,
        Some(k) => Some(owner(k)?),
    };
    // The deepest level the group's place is known to: its owner columns
    // all have one value in the group.
    let known = eqs.iter().map(|(d, _)| *d).chain(by).max();
    let mut aggs = Vec::new();
    for a in &g.aggs {
        if a.distinct || !a.order.is_empty() {
            return None;
        }
        let stored = |b: &B| -> Option<(usize, usize)> {
            match b {
                B::Col(0, p) => match sc.srcs.get(*p)? {
                    Src::Col(i) | Src::Link(i) => Some((*p, *i)),
                    _ => None,
                },
                _ => None,
            }
        };
        aggs.push(match (a.f, &a.arg) {
            (AggF::Count, None) => KAgg::Rows,
            (AggF::Count, Some(x)) if owner(x).is_some() || *x == B::Col(0, 0) => KAgg::Rows,
            (AggF::Count, Some(x)) => KAgg::NonNull(stored(x)?.1),
            (AggF::Sum | AggF::Avg, Some(x)) => {
                let (p, i) = stored(x)?;
                match sc.types[p] {
                    Type::Int { .. } => KAgg::Sum(i, 0),
                    Type::Decimal { s, .. } => KAgg::Sum(i, s),
                    _ => return None,
                }
            }
            (AggF::Min | AggF::Max, Some(x)) => {
                let (p, _) = stored(x)?;
                if matches!(sc.types[p], Type::Double) {
                    return None; // 0 and -0 are one index entry, but print differently
                }
                let want: Vec<Src> = match known {
                    None => vec![sc.srcs[p]],
                    Some(d) => vec![Src::Owner(d), sc.srcs[p]],
                };
                let ix = st.indexes.get(&sc.tag)?.iter().find(|ix| ix.srcs == want)?;
                KAgg::Ends(a.f == AggF::Max, ix.name.clone())
            }
            _ => return None,
        });
    }
    // Places of the first row that are read must be owner columns the
    // group's place gives.
    let nk = g.keys.len();
    let mut slots = BTreeSet::new();
    let mut bad = false;
    let mut look = |b: &B| {
        walk(b, &mut |x| match x {
            B::Rep(_) => bad = true,
            B::Col(0, i) if *i >= nk && *i < nk + g.width => {
                slots.insert(*i - nk);
            }
            B::Sub(p) | B::InSub(_, p, _) | B::Exists(p, _) => {
                for (d, i) in &p.outer {
                    if *d == 1 && *i >= nk && *i < nk + g.width {
                        slots.insert(*i - nk);
                    }
                }
            }
            _ => {}
        })
    };
    for b in sp.items.iter().chain(&sp.extras).chain(&sp.having) {
        look(b);
    }
    if bad {
        return None;
    }
    let mut reps = Vec::new();
    for s in slots {
        match sc.srcs.get(s) {
            Some(Src::Owner(d)) if known.is_some_and(|k| *d <= k) => reps.push((s, *d)),
            _ => return None,
        }
    }
    Some(KeptQ { tag: sc.tag, chain, eqs, by, aggs, reps, width: g.width })
}

/// A top list that answers ORDER BY (one kept total) DESC LIMIT n, if there is one.
pub(crate) fn kept_top<'s>(st: &'s State, p: &Plan) -> Option<(&'s crate::db::Top, KeptQ)> {
    let Body::Select(sp) = &p.body else { return None };
    if p.limit.is_none() || p.order.len() != 1 || !p.order[0].1 || sp.distinct {
        return None;
    }
    let q = kept_query(st, sp)?;
    let d = q.by?;
    let g = sp.group.as_ref()?;
    let b = match p.order[0].0 {
        OrderKey::Out(i) => &sp.items[i],
        OrderKey::Extra(i) => &sp.extras[i],
    };
    let B::Col(0, i) = b else { return None };
    let j = i.checked_sub(1 + g.width)?;
    let measure = match q.aggs.get(j)? {
        KAgg::Rows => None,
        KAgg::Sum(pos, _) if g.aggs[j].f == AggF::Sum => Some(*pos),
        _ => return None,
    };
    let within = match q.eqs.as_slice() {
        [] => None,
        [(e, _)] if *e < d => Some(*e),
        _ => return None,
    };
    let tp = st.tops.iter().find(|tp| !tp.broken && tp.child_tag == q.tag && tp.depth == d && tp.pos == measure && tp.within_depth == within)?;
    Some((tp, q))
}

impl Exec<'_> {
    /// The place the WHERE names: Ok(Some(key)), Ok(None) if no row is
    /// there, Err(()) if a value isn't a whole number (read rows instead).
    fn kept_place(&self, q: &KeptQ, up: Option<&Env>) -> R<Result<Option<crate::catalog::Key>, ()>> {
        let empty: [Value; 0] = [];
        let env = Env { row: &empty, up };
        let mut ids = Vec::new();
        for (d, b) in &q.eqs {
            match self.eval(b, &env)? {
                Value::Null => return Ok(Ok(None)),
                Value::Int(n) if n >= 0 => ids.push((*d, n as u64)),
                _ => return Ok(Err(())),
            }
        }
        let Some(&(deep, id)) = ids.iter().max_by_key(|(d, _)| *d) else { return Ok(Ok(Some(Key::new()))) };
        // The owner itself: put, deleted or moved and not committed, its
        // place isn't what is committed.
        self.st.note(|s| {
            s.there.insert((q.chain[deep], id));
        });
        let Some(key) = self.st.ids.get(&q.chain[deep]).and_then(|m| m.get(&id)) else { return Ok(Ok(None)) };
        if ids.iter().any(|(d, id)| key[*d] != (q.chain[*d], *id)) {
            return Ok(Ok(None));
        }
        Ok(Ok(Some(key.into_owned())))
    }

    /// The group row for the rows under one place: its key (if grouped),
    /// its first row (only the owner columns read), and its aggregates.
    /// None if a sum isn't known.
    fn kept_group(&self, q: &KeptQ, g: &GroupPlan, key: Option<&crate::catalog::Key>) -> R<Option<Vec<Value>>> {
        let ty = match key {
            None => None,
            Some(k) => self.seen(q.tag, k),
        };
        let ty = ty.as_ref();
        let mut row = Vec::with_capacity(g.keys.len() + q.width + q.aggs.len());
        if let Some(d) = q.by {
            row.push(Value::Int(key.unwrap()[d].1 as i64));
        }
        let mut rep = vec![Value::Null; q.width];
        if ty.is_some() {
            for (s, d) in &q.reps {
                rep[*s] = Value::Int(key.unwrap()[*d].1 as i64);
            }
        }
        row.extend(rep);
        for (k, a) in q.aggs.iter().zip(&g.aggs) {
            let acc = match (k, ty) {
                (_, None) => Acc::new(a),
                (KAgg::Rows, Some(t)) => Acc::Count(t.rows as i64, None),
                (KAgg::NonNull(i), Some(t)) => Acc::Count(t.cols[*i].0 as i64, None),
                (KAgg::Sum(i, s), Some(t)) => {
                    let (n, sum) = t.cols[*i];
                    if n == 0 {
                        Acc::Sum(Value::Null, None, 0)
                    } else {
                        let Some(sum) = sum else { return Ok(None) };
                        Acc::Sum(Value::Dec { v: sum, s: *s }, None, n as i64)
                    }
                }
                (KAgg::Ends(max, name), Some(_)) => {
                    self.st.note(|s| {
                        s.tables.insert(q.tag);
                    });
                    let ix = self.st.indexes[&q.tag].iter().find(|i| &i.name == name).unwrap();
                    self.st.fresh_index(q.tag, ix)?;
                    let prefix: Vec<OrdVal> = match ix.srcs.len() {
                        1 => Vec::new(),
                        _ => vec![OrdVal(Value::Int(key.unwrap().last().unwrap().1 as i64))],
                    };
                    use std::ops::Bound::*;
                    let mut lo = prefix.clone();
                    lo.push(OrdVal(Value::Null));
                    let lo = Entry::from(lo);
                    let hit = if *max {
                        let hi = match prefix.first() {
                            None => Unbounded,
                            Some(OrdVal(Value::Int(id))) => match id.checked_add(1) {
                                Some(n) => Excluded((Entry::One(OrdVal(Value::Int(n))), 0)),
                                None => Unbounded,
                            },
                            Some(_) => unreachable!(),
                        };
                        ix.map.last_in((Excluded((lo, u64::MAX)), hi))
                    } else {
                        ix.map.range((Excluded((lo, u64::MAX)), Unbounded)).next()
                    };
                    let v = match hit {
                        Some((k, _)) if k.0[..prefix.len()] == prefix[..] => k.0[prefix.len()].0.clone(),
                        _ => Value::Null,
                    };
                    if *max {
                        Acc::Max(v)
                    } else {
                        Acc::Min(v)
                    }
                }
            };
            row.push(acc.finish(a)?);
        }
        Ok(Some(row))
    }

    /// The kept totals of a place as this connection sees them: what is
    /// committed and its own changes. Where other transactions' changes
    /// can't be taken away, the place is noted, so the read waits for them.
    fn seen(&self, tag: u32, place: &crate::catalog::Key) -> Option<crate::db::Tally> {
        match self.st.seen_tally(tag, place) {
            Ok(t) => t,
            Err(()) => {
                self.note_place(tag, place);
                self.st.kept.get(&(tag, place.clone())).map(|t| t.into_owned())
            }
        }
    }

    fn note_place(&self, tag: u32, place: &crate::catalog::Key) {
        self.st.note(|s| match place.last() {
            None => {
                s.tables.insert(tag);
            }
            Some(o) => {
                s.kept.insert((tag, *o));
            }
        });
    }

    /// A select's group rows from kept totals, or None to read rows.
    fn kept_rows(&self, sp: &SelPlan, up: Option<&Env>) -> R<Option<Rows>> {
        if self.given.is_some() {
            return Ok(None);
        }
        let q = match self.way {
            Some(way) if !self.st.kept_off => way.map(Cow::Borrowed),
            _ => kept_query(self.st, sp).map(Cow::Owned),
        };
        let Some(q) = q.as_deref() else { return Ok(None) };
        let g = sp.group.as_ref().unwrap();
        let place = match self.kept_place(q, up)? {
            Ok(p) => p,
            Err(()) => return Ok(None),
        };
        let mut out = Vec::new();
        match (q.by, &place) {
            (None, _) => match self.kept_group(q, g, place.as_ref())? {
                Some(r) => out.push(r),
                None => return Ok(None),
            },
            (Some(_), None) => {}
            (Some(d), Some(k)) if k.len() > d => {
                if self.seen(q.tag, k).is_some() {
                    match self.kept_group(q, g, Some(k))? {
                        Some(r) => out.push(r),
                        None => return Ok(None),
                    }
                }
            }
            (Some(d), Some(k)) => {
                // Many places under one: they wait for changes not yet
                // committed under it, rather than take each away.
                self.note_place(q.tag, k);
                for (e, _) in self.st.kept.range((q.tag, k.clone())..(q.tag + 1, Key::new())) {
                    let s = &e.1;
                    if !s.starts_with(k) {
                        break;
                    }
                    if s.len() != d + 1 {
                        continue;
                    }
                    match self.kept_group(q, g, Some(s))? {
                        Some(r) => out.push(r),
                        None => return Ok(None),
                    }
                }
            }
        }
        self.kept_used.set(self.kept_used.get() + 1);
        Ok(Some(out))
    }

    /// The first rows of a plan from a top list, or None to run it as usual.
    fn kept_top_rows(&self, p: &Plan, up: Option<&Env>) -> R<Option<Rows>> {
        let Some((tp, q)) = kept_top(self.st, p) else { return Ok(None) };
        // A top list ranks places across the table: it waits for any change to it.
        self.st.note(|s| {
            s.tables.insert(q.tag);
        });
        let Body::Select(sp) = &p.body else { unreachable!() };
        let g = sp.group.as_ref().unwrap();
        let group = match self.kept_place(&q, up)? {
            Err(()) => return Ok(None),
            Ok(None) => return Ok(Some(Vec::new())),
            Ok(Some(k)) => tp.within_depth.map_or(0, |w| k[w].1),
        };
        let want = (p.offset as usize).saturating_add(p.limit.unwrap() as usize);
        let mut out = Vec::new();
        // Largest total first (Reverse(Some(i128::MAX)) sorts before every
        // entry of the group), NULL totals last; HAVING may skip entries.
        let start = (group, std::cmp::Reverse(Some(i128::MAX)), Key::new());
        for (gid, _, key) in tp.set.range(start..) {
            if *gid != group || out.len() >= want {
                break;
            }
            let Some(row) = self.kept_group(&q, g, Some(key))? else { return Ok(None) };
            let env = Env { row: &row, up };
            if let Some(h) = &sp.having {
                if truth(self.eval_post(h, &env, sp)?, "HAVING")? != Some(true) {
                    continue;
                }
            }
            let vals: Vec<Value> = sp.items.iter().map(|b| self.eval_post(b, &env, sp)).collect::<R<_>>()?;
            out.push(vals);
        }
        self.kept_used.set(self.kept_used.get() + 1);
        Ok(Some(out.into_iter().skip(p.offset as usize).collect()))
    }
}
