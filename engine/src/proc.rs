//! Stored procedures: running one that CREATE PROCEDURE kept.
//!
//! A procedure's statements run one after the other, each as if the caller
//! had sent it: it commits by itself unless a transaction is open, waits for
//! what others hold, and is checked against the caller's rights. Variables
//! (parameters, DECLAREd ones and the connection's @variables) stand in a
//! statement as values, put there before it runs. A name that is both a
//! variable and a column means the variable, as in MySQL.

use crate::db::Output;
use crate::sql::{map_expr, map_stmt, Expr, Fill, OwnShapes, PStmt, Proc, Query, SelItem, Select, SetExpr, Stmt};
use crate::types::{fit, Type, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// How deep procedures may call one another.
const MAX_DEPTH: usize = 32;
/// How many times one WHILE may go round.
const MAX_ROUNDS: u64 = 10_000_000;

/// What runs a procedure's statements: the engine itself, or a connection
/// of the server.
pub trait Host {
    type Err;
    /// `kept`: the statement's shape and values, if its plan may be kept.
    fn run(&mut self, stmt: Stmt, locking: bool, kept: Option<Fill>) -> Result<Output, Self::Err>;
    fn proc(&mut self, name: &str) -> Result<Option<Arc<Proc>>, Self::Err>;
    /// The connection's variable `@name` (given with its @), NULL if never set.
    fn var(&mut self, name: &str) -> Value;
    fn set_var(&mut self, name: &str, v: Value);
    /// The last id an INSERT of this connection was given.
    fn last_id(&mut self) -> u64;
    /// An error with MySQL's number for it.
    fn fail(&mut self, code: u16, msg: String) -> Self::Err;
}

/// A call's variables: parameters and DECLAREd ones, by name.
#[derive(Default)]
pub struct Frame {
    vars: HashMap<String, (Type, Value)>,
}

/// What a CALL gave: the rows of each SELECT that wasn't INTO variables, in
/// order, and the rows changed by its last statement that changes rows.
#[derive(Default)]
pub struct Results {
    pub sets: Vec<Output>,
    pub affected: u64,
}

/// A value as a variable of type `ty` holds it. Text that reads as a number
/// goes into a number, and anything goes into text, as MySQL converts them.
fn coerce(v: Value, ty: &Type) -> Result<Value, String> {
    match fit(&v, ty) {
        Ok(x) => Ok(x),
        Err(e) => match (&v, ty) {
            (Value::Text(s), Type::Int { .. } | Type::Decimal { .. } | Type::Double | Type::Bool) => {
                let t = s.trim();
                let n = if let Ok(i) = t.parse::<i64>() {
                    Value::Int(i)
                } else if let Ok(f) = t.parse::<f64>() {
                    Value::Double(f)
                } else {
                    return Err(e);
                };
                let n = match (ty, &n) {
                    (Type::Int { .. }, Value::Double(f)) => Value::Int(f.round() as i64),
                    _ => n,
                };
                fit(&n, ty)
            }
            (Value::Double(f), Type::Int { .. }) => fit(&Value::Int(f.round() as i64), ty),
            (Value::Dec { .. }, Type::Int { .. }) => match v.to_string().parse::<f64>() {
                Ok(f) => fit(&Value::Int(f.round() as i64), ty),
                Err(_) => Err(e),
            },
            (Value::Bool(b), Type::Int { .. } | Type::Decimal { .. } | Type::Double) => fit(&Value::Int(*b as i64), ty),
            (Value::Int(_) | Value::Dec { .. } | Value::Double(_) | Value::Bool(_) | Value::Date(_) | Value::Ts(_), Type::Text { .. }) => fit(&Value::Text(v.to_string()), ty),
            _ => Err(e),
        },
    }
}

/// Whether a condition holds: NULL doesn't.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Int(n) => *n != 0,
        Value::Dec { v, .. } => *v != 0,
        Value::Double(f) => *f != 0.0,
        Value::Text(s) | Value::Json(s) => s.trim().parse::<f64>().is_ok_and(|f| f != 0.0),
        Value::Date(_) | Value::Ts(_) => true,
    }
}

/// The expression with its variables put in as values. `names`: the
/// variables LIMIT and OFFSET named, which stand as placeholders.
fn fill<'a, H: Host>(h: &'a mut H, frame: Option<&'a Frame>, names: &'a [String]) -> impl FnMut(&Expr) -> Result<Option<Expr>, String> + 'a {
    move |e: &Expr| match e {
        Expr::Col(None, n) if n.starts_with('@') => Ok(Some(Expr::Lit(h.var(n)))),
        Expr::Col(None, n) => Ok(frame.and_then(|f| f.vars.get(n)).map(|(_, v)| Expr::Lit(v.clone()))),
        Expr::Func(f, a) if f == "last_insert_id" && a.is_empty() => Ok(Some(Expr::Lit(Value::Int(h.last_id() as i64)))),
        Expr::Param(i) => {
            let n = names.get(*i).ok_or("? can't stand in a procedure")?;
            let v = if n.starts_with('@') { Some(h.var(n)) } else { frame.and_then(|f| f.vars.get(n)).map(|(_, v)| v.clone()) };
            Ok(Some(Expr::Lit(v.ok_or_else(|| format!("LIMIT names {n}, which isn't a variable here"))?)))
        }
        _ => Ok(None),
    }
}

/// A statement with the connection's @variables put in as values.
pub fn with_vars<H: Host>(h: &mut H, stmt: &Stmt) -> Result<Stmt, String> {
    map_stmt(stmt, &mut fill(h, None, &[]))
}

/// Run a statement that assigns @variables as it runs (`@v := value`).
/// Those it names are read and written where the statement runs, each row
/// seeing what the row before left; they are handed over before it and
/// taken back after. Other variables go in as values, as always.
pub fn run_live<H: Host>(h: &mut H, frame: Option<&Frame>, stmt: &Stmt, names: &[String], locking: bool) -> Result<Output, H::Err> {
    let mut seen: Vec<String> = Vec::new();
    let filled = {
        let mut plain = fill(h, frame, names);
        map_stmt(stmt, &mut |e: &Expr| match e {
            Expr::Col(None, n) if n.starts_with('@') => {
                seen.push(n.clone());
                Ok(Some(Expr::Func("_getvar".into(), vec![Expr::Lit(Value::Text(n.clone()))])))
            }
            Expr::Func(f, a) if f == "_setvar" => {
                if let Some(Expr::Lit(Value::Text(n))) = a.first() {
                    seen.push(n.clone());
                }
                Ok(None)
            }
            other => plain(other),
        })
    };
    let filled = filled.map_err(|m| h.fail(1105, m))?;
    let start: Vec<(String, Value)> = seen.iter().map(|n| (n.clone(), h.var(n))).collect();
    crate::query::LIVE_VARS.with(|m| {
        let mut m = m.borrow_mut();
        m.clear();
        m.extend(start);
    });
    let out = h.run(filled, locking, None);
    let end = crate::query::LIVE_VARS.with(|m| std::mem::take(&mut *m.borrow_mut()));
    if out.is_ok() {
        for (n, v) in end {
            h.set_var(&n, v);
        }
    }
    out
}

/// Run a procedure's statement with its variables put in as values. The
/// plan is kept beside the statement for the next time it runs, when the
/// variables hold other values of the same kinds.
fn run_own<H: Host>(h: &mut H, frame: &Frame, stmt: &Stmt, names: &[String], locking: bool, own: &OwnShapes) -> Result<Output, H::Err> {
    let (mut from, mut values) = (Vec::new(), Vec::new());
    let filled = {
        let mut put = fill(h, Some(frame), names);
        map_stmt(stmt, &mut |e: &Expr| {
            let v = put(e)?;
            if let Some(Expr::Lit(v)) = &v {
                from.push(match e {
                    Expr::Col(_, n) => n.clone(),
                    Expr::Param(i) => names[*i].clone(),
                    _ => String::new(),
                });
                values.push(v.clone());
            }
            Ok(v)
        })
    };
    let filled = filled.map_err(|m| h.fail(1105, m))?;
    let kept = own.fill(&from, values, &filled, None, || {
        // The same walk, a placeholder wherever a value went.
        let mut n = 0;
        let mut put = fill(h, Some(frame), names);
        map_stmt(stmt, &mut |e: &Expr| {
            Ok(put(e)?.map(|_| {
                n += 1;
                Expr::Param(n - 1)
            }))
        })
        .ok()
    });
    h.run(filled, locking, kept)
}

/// What an expression comes to. One that isn't a plain value once its
/// variables are in is run as `SELECT expression`.
pub fn eval<H: Host>(h: &mut H, frame: Option<&Frame>, e: &Expr) -> Result<Value, H::Err> {
    let filled = map_expr(e, &mut fill(h, frame, &[]));
    let filled = filled.map_err(|m| h.fail(1105, m))?;
    if let Expr::Lit(v) = filled {
        return Ok(v);
    }
    let q = Query {
        body: SetExpr::Select(Box::new(Select { distinct: false, items: vec![SelItem::Expr(filled, None, "v".into())], from: None, filter: None, group: Vec::new(), having: None })),
        order: Vec::new(),
        limit: None,
        offset: 0,
        limit_params: (None, None),
    };
    match h.run(Stmt::Select(Box::new(q)), false, None)? {
        Output::Rows { mut rows, .. } if rows.len() == 1 && rows[0].len() == 1 => Ok(rows.remove(0).remove(0)),
        _ => Err(h.fail(1105, "an expression in a procedure gave no single value".into())),
    }
}

/// Give a variable a value: a local one of `frame`, or an @variable.
fn assign<H: Host>(h: &mut H, frame: Option<&mut Frame>, name: &str, v: Value) -> Result<(), H::Err> {
    if name.starts_with('@') {
        h.set_var(name, v);
        return Ok(());
    }
    match frame.and_then(|f| f.vars.get_mut(name)) {
        Some((ty, slot)) => {
            *slot = coerce(v, ty).map_err(|m| h.fail(1366, format!("variable {name}: {m}")))?;
            Ok(())
        }
        None => Err(h.fail(1327, format!("Undeclared variable: {name}"))),
    }
}

/// SET @a = value, sent by itself.
pub fn set_vars<H: Host>(h: &mut H, sets: &[(String, Expr)]) -> Result<(), H::Err> {
    for (n, e) in sets {
        let v = eval(h, None, e)?;
        assign(h, None, n, v)?;
    }
    Ok(())
}

/// CALL name(args). `scope`: the caller's variables, when a procedure calls
/// another; None for a CALL the client sent.
pub fn call<H: Host>(h: &mut H, mut scope: Option<&mut Frame>, name: &str, args: &[Expr], out: &mut Results, depth: usize) -> Result<(), H::Err> {
    let Some(p) = h.proc(name)? else {
        return Err(h.fail(1305, format!("PROCEDURE {name} does not exist")));
    };
    if depth >= MAX_DEPTH {
        return Err(h.fail(1456, format!("procedures call one another more than {MAX_DEPTH} deep at {}", p.shown)));
    }
    if args.len() != p.params.len() {
        return Err(h.fail(1318, format!("Incorrect number of arguments for PROCEDURE {}; expected {}, got {}", p.shown, p.params.len(), args.len())));
    }
    let mut frame = Frame::default();
    for (param, arg) in p.params.iter().zip(args) {
        if param.output && !matches!(arg, Expr::Col(None, _)) {
            return Err(h.fail(1414, format!("OUT or INOUT argument {} for routine {} is not a variable", param.name, p.shown)));
        }
        let v = if param.input { eval(h, scope.as_deref(), arg)? } else { Value::Null };
        let v = coerce(v, &param.ty).map_err(|m| h.fail(1366, format!("parameter {} of {}: {m}", param.name, p.shown)))?;
        frame.vars.insert(param.name.clone(), (param.ty.clone(), v));
    }
    exec(h, &mut frame, &p.body, out, depth)?;
    for (param, arg) in p.params.iter().zip(args) {
        if let (true, Expr::Col(None, target)) = (param.output, arg) {
            let v = frame.vars[&param.name].1.clone();
            assign(h, scope.as_deref_mut(), target, v)?;
        }
    }
    Ok(())
}

fn exec<H: Host>(h: &mut H, frame: &mut Frame, body: &[PStmt], out: &mut Results, depth: usize) -> Result<(), H::Err> {
    for s in body {
        match s {
            PStmt::Block(b) => exec(h, frame, b, out, depth)?,
            PStmt::Declare(names, ty, default) => {
                let v = match default {
                    Some(e) => eval(h, Some(frame), e)?,
                    None => Value::Null,
                };
                let v = coerce(v, ty).map_err(|m| h.fail(1366, format!("variable {}: {m}", names[0])))?;
                for n in names {
                    frame.vars.insert(n.clone(), (ty.clone(), v.clone()));
                }
            }
            PStmt::Set(sets) => {
                for (n, e) in sets {
                    let v = eval(h, Some(frame), e)?;
                    assign(h, Some(frame), n, v)?;
                }
            }
            PStmt::If(arms, els) => {
                let mut taken = false;
                for (cond, then) in arms {
                    if truthy(&eval(h, Some(frame), cond)?) {
                        exec(h, frame, then, out, depth)?;
                        taken = true;
                        break;
                    }
                }
                if !taken {
                    exec(h, frame, els, out, depth)?;
                }
            }
            PStmt::While(cond, then) => {
                let mut rounds = 0u64;
                while truthy(&eval(h, Some(frame), cond)?) {
                    rounds += 1;
                    if rounds > MAX_ROUNDS {
                        return Err(h.fail(1105, format!("a WHILE went round more than {MAX_ROUNDS} times and was stopped")));
                    }
                    exec(h, frame, then, out, depth)?;
                }
            }
            PStmt::Sql(stmt, names, locking, assigns, own) => {
                let ran = if *assigns {
                    run_live(h, Some(frame), stmt, names, *locking)?
                } else {
                    run_own(h, frame, stmt, names, *locking, own)?
                };
                match ran {
                    rows @ Output::Rows { .. } => out.sets.push(rows),
                    Output::Done { affected, .. } => {
                        if matches!(stmt, Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::UpdateMany { .. } | Stmt::Delete { .. }) {
                            out.affected = affected;
                        }
                    }
                }
            }
            PStmt::Into(stmt, names, targets, own) => {
                let Output::Rows { mut rows, .. } = run_own(h, frame, stmt, names, false, own)? else { continue };
                match rows.len() {
                    // No row: the variables stay as they were (MySQL warns, 1329).
                    0 => {}
                    1 => {
                        let row = rows.remove(0);
                        if row.len() != targets.len() {
                            return Err(h.fail(1222, "The used SELECT statements have a different number of columns".into()));
                        }
                        for (t, v) in targets.iter().zip(row) {
                            assign(h, Some(frame), t, v)?;
                        }
                    }
                    _ => return Err(h.fail(1172, "Result consisted of more than one row".into())),
                }
            }
            PStmt::Call(name, args) => call(h, Some(frame), name, args, out, depth + 1)?,
        }
    }
    Ok(())
}
