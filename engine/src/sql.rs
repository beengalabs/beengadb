//! Reading SQL into statements.
//!
//! Names of tables and columns are case-insensitive and kept in lower case.

use crate::types::{parse_decimal, Type, Value, MAX_PRECISION};

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Word(String),
    /// A name in backticks or double quotes: never a keyword.
    Quoted(String),
    Num(String),
    Str(String),
    Sym(&'static str),
}

pub fn lex(src: &str) -> Result<Vec<Tok>, String> {
    lex_spans(src).map(|(t, _)| t)
}

/// The tokens, and where each starts and ends in the text.
pub fn lex_spans(src: &str) -> Result<(Vec<Tok>, Vec<(usize, usize)>), String> {
    let b = src.as_bytes();
    let mut out = Vec::with_capacity(src.len() / 4 + 4);
    let mut spans = Vec::with_capacity(src.len() / 4 + 4);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let (start, before) = (i, out.len());
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'#' || (c == b'-' && b.get(i + 1) == Some(&b'-')) {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let end = src[i + 2..].find("*/").ok_or("a comment is never closed")?;
            i += end + 4;
        } else if c == b'@' {
            // @name and @@name: variables tools ask about. Kept with their @s.
            let start = i;
            i += if b.get(i + 1) == Some(&b'@') { 2 } else { 1 };
            let name_start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'.') {
                i += 1;
            }
            if i == name_start && !matches!(b.get(i), Some(b'"' | b'\'' | b'`')) {
                return Err("expected a name after @".into());
            }
            // "user"@"host": the @ by itself, the quoted host after it.
            out.push(Tok::Word(src[start..i].to_lowercase()));
        } else if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80) {
                i += 1;
            }
            out.push(Tok::Word(src[start..i].to_lowercase()));
        } else if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let start = i;
            i = num_end(b, i);
            if i < b.len() && (b[i].is_ascii_alphabetic() || b[i] == b'_') {
                return Err(format!("'{}' isn't a number or a name", &src[start..=i]));
            }
            out.push(Tok::Num(src[start..i].to_string()));
        } else if c == b'\'' || c == b'"' {
            // Text in single or double quotes, as in MySQL's default mode
            // (without ANSI_QUOTES). The quote doubled stands for itself.
            let (s, end) = str_lit(b, i)?;
            i = end;
            out.push(Tok::Str(String::from_utf8(s).map_err(|_| "quoted text isn't valid UTF-8")?));
        } else if c == b'`' {
            let end = src[i + 1..].find(c as char).ok_or("a quoted name is never closed")?;
            let name = &src[i + 1..i + 1 + end];
            if name.is_empty() {
                return Err("a name can't be empty".into());
            }
            out.push(Tok::Quoted(name.to_lowercase()));
            i += end + 2;
        } else {
            if src[i..].starts_with("->") {
                // col->'$.a' and col->>'$.a': reading into JSON.
                let long = src[i..].starts_with("->>");
                out.push(Tok::Sym(if long { "->>" } else { "->" }));
                i += if long { 3 } else { 2 };
                spans.push((start, i));
                continue;
            }
            let two = src.get(i..i + 2).unwrap_or("");
            let sym: &'static str = match two {
                "<>" => "<>",
                "!=" => "<>",
                "<=" => "<=",
                ">=" => ">=",
                ":=" => ":=",
                _ => match c {
                    b'(' => "(",
                    b')' => ")",
                    b',' => ",",
                    b';' => ";",
                    b'*' => "*",
                    b'=' => "=",
                    b'<' => "<",
                    b'>' => ">",
                    b'+' => "+",
                    b'-' => "-",
                    b'/' => "/",
                    b'%' => "%",
                    b'.' => ".",
                    b'?' => "?",
                    _ => return Err(format!("unexpected character '{}'", src[i..].chars().next().unwrap())),
                },
            };
            i += if matches!(two, "<>" | "!=" | "<=" | ">=" | ":=") { 2 } else { 1 };
            out.push(Tok::Sym(sym));
        }
        if out.len() > before {
            spans.push((start, i));
        }
    }
    Ok((out, spans))
}

impl P {
    /// The query of an EXISTS. No one sees what it selects, so a value
    /// standing alone in its list (`SELECT 1 FROM ...`) heads no column: its
    /// text isn't kept, and statements that differ in it share a shape.
    fn exists_query(&mut self) -> Result<Query, String> {
        let mut q = self.paren_query()?;
        if let SetExpr::Select(sel) = &mut q.body {
            for i in &mut sel.items {
                if let SelItem::Expr(Expr::Lit(_) | Expr::Param(_), None, written) = i {
                    written.clear();
                }
            }
        }
        Ok(q)
    }
}

/// Where the number that starts at `i` ends.
fn num_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
        i += 1;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let save = i;
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        if i < b.len() && b[i].is_ascii_digit() {
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
        } else {
            i = save;
        }
    }
    i
}

/// The quoted text that starts at `i`, and where it ends. The quote doubled
/// stands for itself.
fn str_lit(b: &[u8], mut i: usize) -> Result<(Vec<u8>, usize), String> {
    let q = b[i];
    let mut s = Vec::new();
    i += 1;
    loop {
        // All up to the next byte that means something, as one.
        let plain = b[i..].iter().position(|x| *x == q || *x == b'\\').ok_or("a quoted text is never closed")?;
        s.extend_from_slice(&b[i..i + plain]);
        i += plain;
        match b.get(i) {
            Some(x) if *x == q && b.get(i + 1) == Some(&q) => {
                s.push(q);
                i += 2;
            }
            Some(x) if *x == q => {
                i += 1;
                break;
            }
            _ => {
                let e = *b.get(i + 1).ok_or("a quoted text is never closed")?;
                match e {
                    b'n' => s.push(b'\n'),
                    b't' => s.push(b'\t'),
                    b'r' => s.push(b'\r'),
                    b'0' => s.push(0),
                    b'%' | b'_' => s.extend([b'\\', e]),
                    other => s.push(other),
                }
                i += 2;
            }
        }
    }
    Ok((s, i))
}

// ---- Statements ---------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct ColDef {
    pub name: String,
    pub ty: Type,
    pub nullable: bool,
    pub default: Option<Value>,
    pub comment: Option<String>,
    /// `AS (expr)`: the expression's SQL.
    pub generated: Option<String>,
    /// CHECKs written on the column: (name, SQL).
    pub checks: Vec<(Option<String>, String)>,
    /// `DEFAULT CURRENT_TIMESTAMP[(n)]`: the time of the insert, to n digits.
    pub now: Option<u8>,
    /// `ON UPDATE CURRENT_TIMESTAMP[(n)]`: set to the time whenever the row changes.
    pub on_update: Option<u8>,
}

/// Where ALTER TABLE puts a column: where it was (or last, for a new one),
/// first, or after another.
#[derive(Clone, Debug, PartialEq)]
pub enum ColPlace {
    Keep,
    First,
    After(String),
}

/// One change in ALTER TABLE.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterAction {
    AddColumn { col: ColDef, at: ColPlace },
    DropColumn(String),
    /// MODIFY and CHANGE: the column `from` becomes `col` (a new name, type, NULL, default).
    Modify { from: String, col: ColDef, at: ColPlace },
    RenameColumn { from: String, to: String },
    /// ALTER COLUMN c SET DEFAULT v, or DROP DEFAULT (None).
    Default { col: String, value: Option<Value> },
    AddIndex(IndexDef),
    DropIndex(String),
    RenameTo(String),
    NextId(u64),
    Comment(String),
    /// ADD FOREIGN KEY: a link if the table and what is below it are empty
    /// and it can be one; otherwise a plain column, indexed.
    AddForeign(ForeignDef),
    /// DROP FOREIGN KEY; or DROP CONSTRAINT or CHECK (not `foreign`), which
    /// takes a foreign key, a CHECK or a unique index by its name.
    DropConstraint { name: String, foreign: bool },
    /// ADD PRIMARY KEY (cols): nothing for (id); a unique index otherwise.
    AddPrimary(Vec<String>),
}

/// MySQL keys said on a column.
#[derive(Default)]
struct ColKeys {
    auto_increment: bool,
    primary: bool,
    unique: bool,
    references: Option<ForeignDef>,
}

/// `[CONSTRAINT name] FOREIGN KEY (cols) REFERENCES table (to) ON DELETE on_delete`.
/// The engine makes it a link where it can, and a plain column where not.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignDef {
    pub name: Option<String>,
    pub cols: Vec<String>,
    pub table: String,
    pub to: Vec<String>,
    /// "cascade", "restrict" (also NO ACTION and none said), "set null" or "set default".
    pub on_delete: String,
    /// "cascade", or anything else, which restricts.
    pub on_update: String,
    /// `PLAIN` at the end, this engine's word: never a link, always a key on
    /// an ordinary column. Exports say it where the choice could differ.
    pub plain: bool,
}

/// The keys of a CREATE TABLE written the MySQL way.
#[derive(Default)]
struct MyKeys {
    primary: Option<Vec<String>>,
    auto_increment: Vec<String>,
    foreign: Vec<ForeignDef>,
}

impl MyKeys {
    /// Worked into this engine's terms:
    /// - the primary key `id`, a whole number, is the id every table has;
    /// - an `id` of any other kind is a column of the app's own;
    /// - another primary key is a unique index, its columns NOT NULL.
    ///
    /// The foreign keys are given back for the engine, which knows the
    /// tables there are, to make links of.
    fn apply(mut self, table: &str, cols: &mut Vec<ColDef>, indexes: &mut Vec<IndexDef>) -> Result<(Vec<ForeignDef>, Option<String>), String> {
        // A counting key under another name (`gid BIGINT AUTO_INCREMENT
        // PRIMARY KEY`) is the number every row has, shown by that name. Any
        // `id` beside it is then a column like the others.
        let mut id_name = None;
        self.auto_increment.dedup();
        if let [a] = self.auto_increment.as_slice() {
            if a != "id" {
                let whole = cols.iter().any(|c| c.name == *a && matches!(c.ty, crate::types::Type::Int { .. }) && c.generated.is_none());
                if cols.iter().filter(|c| c.name == *a).count() > 1 {
                    return Err(format!("{table} has two columns named {a}"));
                }
                if !whole || self.primary.as_deref() != Some(std::slice::from_ref(a)) {
                    return Err(format!("column {a}: AUTO_INCREMENT is for a whole-number column that is the table's primary key by itself"));
                }
                cols.retain(|c| c.name != *a);
                indexes.retain(|ix| ix.cols != [a.clone()]);
                id_name = Some(a.clone());
            }
        } else if self.auto_increment.len() > 1 {
            return Err(format!("{table}: only one column can be AUTO_INCREMENT"));
        }
        if id_name.is_some() {
            return Ok((self.foreign, id_name));
        }
        let has = |cols: &[ColDef], n: &str| cols.iter().any(|c| c.name == n);
        // An id that isn't a whole number (a UUID), is worked out, or isn't the
        // primary key is the app's own column, not the number every row has.
        let own = cols.iter().any(|c| {
            c.name == "id"
                && (!matches!(c.ty, crate::types::Type::Int { .. }) || c.generated.is_some() || self.primary.as_deref().is_some_and(|pk| !pk.iter().any(|k| k == "id")))
        });
        if own && !self.auto_increment.is_empty() {
            return Err(format!("{table}: AUTO_INCREMENT is for a whole-number primary key named id"));
        }
        match self.primary.as_deref() {
            None => {}
            Some(pk) if !own && pk.iter().any(|k| k == "id") => {
                // id is unique already: the other columns add nothing.
                if pk.len() > 1 && !has(cols, "id") {
                    return Err(format!("primary key ({}) names id, which {table} doesn't have", pk.join(", ")));
                }
            }
            Some(pk) => {
                if let Some(k) = pk.iter().find(|k| !has(cols, k)) {
                    return Err(format!("primary key column {k} isn't a column of {table}"));
                }
                for c in cols.iter_mut().filter(|c| pk.contains(&c.name)) {
                    c.nullable = false;
                }
                // First, as in MySQL: a row is looked for by its primary key before any other.
                indexes.insert(0, IndexDef { name: "primary_key".into(), cols: pk.to_vec(), unique: true });
            }
        }
        if !own && has(cols, "id") {
            cols.retain(|c| c.name != "id");
            indexes.retain(|ix| ix.cols != ["id"]);
        }
        Ok((self.foreign, None))
    }
}

/// An index named inside CREATE TABLE, or by CREATE INDEX.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexDef {
    pub name: String,
    pub cols: Vec<String>,
    pub unique: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggF {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    /// GROUP_CONCAT: its value, separator and order come as `_gc(value,
    /// separator, key, desc, key, desc, ...)` in the argument.
    GroupConcat,
    /// JSON_ARRAYAGG: every value of the group, NULLs too, as one JSON array.
    JsonArrayagg,
    /// JSON_OBJECTAGG: a name and a value from each row, as one JSON object.
    JsonObjectagg,
}

impl AggF {
    pub fn name(&self) -> &'static str {
        match self {
            AggF::Count => "COUNT",
            AggF::Sum => "SUM",
            AggF::Avg => "AVG",
            AggF::Min => "MIN",
            AggF::Max => "MAX",
            AggF::GroupConcat => "GROUP_CONCAT",
            AggF::JsonArrayagg => "JSON_ARRAYAGG",
            AggF::JsonObjectagg => "JSON_OBJECTAGG",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Lit(Value),
    /// DEFAULT as a value in INSERT ... VALUES: the column's default.
    Default,
    /// A column, with the table (or alias) it was qualified with if any.
    Col(Option<String>, String),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Arith(crate::types::Arith, Box<Expr>, Box<Expr>),
    Cmp(&'static str, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    IsNull(Box<Expr>, bool),
    InList(Box<Expr>, Vec<Expr>, bool),
    Between(Box<Expr>, Box<Expr>, Box<Expr>, bool),
    Like(Box<Expr>, Box<Expr>, bool),
    /// A function by its lower-case name. `DATE_ADD(d, INTERVAL n unit)` and
    /// `d + INTERVAL n unit` are read as `date_add(d, n, 'unit')`.
    Func(String, Vec<Expr>),
    /// An aggregate. `arg` is None for COUNT(*).
    Agg { f: AggF, arg: Option<Box<Expr>>, distinct: bool },
    Case { operand: Option<Box<Expr>>, whens: Vec<(Expr, Expr)>, els: Option<Box<Expr>> },
    Cast(Box<Expr>, Type),
    /// A query that gives one value.
    Sub(Box<Query>),
    InSub(Box<Expr>, Box<Query>, bool),
    Exists(Box<Query>, bool),
    /// The n-th `?` of a prepared statement, counted from 0.
    Param(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub enum SelItem {
    /// `*`, or `t.*` for one table.
    Star(Option<String>),
    /// An expression, its alias, and its text as written (MySQL names a
    /// column without an alias by its text).
    Expr(Expr, Option<String>, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Cross,
}

#[derive(Clone, Debug, PartialEq)]
pub enum From {
    Table { name: String, alias: Option<String> },
    /// A query in FROM. With LATERAL it can read the tables to its left, and
    /// runs for each of their rows.
    Sub { query: Box<Query>, alias: String, lateral: bool },
    Join { kind: JoinKind, left: Box<From>, right: Box<From>, on: Option<Expr> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub items: Vec<SelItem>,
    pub from: Option<From>,
    pub filter: Option<Expr>,
    pub group: Vec<Expr>,
    pub having: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SetExpr {
    Select(Box<Select>),
    Union { left: Box<SetExpr>, right: Box<SetExpr>, all: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub body: SetExpr,
    pub order: Vec<(Expr, bool)>,
    pub limit: Option<u64>,
    /// `LIMIT ?` and `OFFSET ?`: the placeholders, until values come.
    pub limit_params: (Option<usize>, Option<usize>),
    pub offset: u64,
}

impl Query {
    /// The headers the client is shown, as written, for the items of the
    /// first SELECT: (the name the engine gives the column, the header,
    /// whether an alias gave it).
    /// `None` for `*`.
    pub fn headers(&self) -> Vec<Option<(String, String, bool)>> {
        let mut b = &self.body;
        while let SetExpr::Union { left, .. } = b {
            b = left;
        }
        let SetExpr::Select(s) = b else { return Vec::new() };
        s.items
            .iter()
            .map(|i| match i {
                SelItem::Star(_) => None,
                SelItem::Expr(e, alias, written) => {
                    let inner = match (alias, e) {
                        (Some(a), _) => a.clone(),
                        (None, Expr::Col(_, n)) => n.clone(),
                        (None, _) => written.clone(),
                    };
                    Some((inner, written.clone(), alias.is_some()))
                }
            })
            .collect()
    }

    /// The one SELECT of a query without UNION.
    pub fn select(&self) -> Option<&Select> {
        match &self.body {
            SetExpr::Select(s) => Some(s),
            SetExpr::Union { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Stmt {
    CreateTable {
        /// The counting primary key's name, if it isn't `id`.
        id_name: Option<String>,
        name: String,
        if_not_exists: bool,
        parent: Option<String>,
        also: Vec<String>,
        cols: Vec<ColDef>,
        indexes: Vec<IndexDef>,
        comment: Option<String>,
        /// CHECKs written on the table: (name, SQL).
        checks: Vec<(Option<String>, String)>,
        /// AUTO_INCREMENT = n after the columns: the first id given.
        next_id: Option<u64>,
        /// `IN t AS col`: the owner link's column, if named.
        owner_name: Option<String>,
        /// `ALSO t AS col, ...`: each link's column, if any is named.
        also_names: Vec<Option<String>>,
        /// MySQL foreign keys, for the engine to make links of where it can.
        foreign: Vec<ForeignDef>,
        /// Names declared in the statement, as written.
        written: Vec<String>,
        /// Every column declared, id too, in order; or what COLUMN ORDER said.
        order: Vec<String>,
        /// `CONSTRAINT name` after a link: (name, the link's column).
        fks: Vec<(String, String)>,
    },
    DropTable { name: String, if_exists: bool },
    CreateIndex { table: String, index: IndexDef, if_not_exists: bool },
    DropIndex { table: String, name: String },
    /// ALTER TABLE t AUTO_INCREMENT = n: the next id given is at least n.
    SetNextId { table: String, next: u64 },
    /// ALTER TABLE with anything else: its changes, in order.
    /// `written`: names declared in the statement, as written.
    Alter { table: String, actions: Vec<AlterAction>, written: Vec<String> },
    /// RENAME TABLE a TO b, c TO d.
    RenameTable(Vec<(String, String)>),
    /// SET FOREIGN_KEY_CHECKS = 0 (false) or 1: whether values of foreign keys
    /// on ordinary columns are looked for, for loading tables in any order.
    SetKeyChecks(bool),
    /// TRUNCATE [TABLE] t: every row goes. The next id stays where it is.
    Truncate(String),
    /// `on_dup`: ON DUPLICATE KEY UPDATE's assignments, if given.
    /// `ignore`: INSERT IGNORE, where a row that breaks a unique index or a
    /// foreign key is left out.
    Insert { table: String, cols: Option<Vec<String>>, source: InsertSource, on_dup: Option<Vec<(String, Expr)>>, ignore: bool },
    /// UPDATE a JOIN b SET a.x = ..., b.y = ...: each table's assignments.
    UpdateMany { from: From, groups: Vec<(String, Vec<(String, Expr)>)>, filter: Option<Expr> },
    Select(Box<Query>),
    /// EXPLAIN [COST] and EXPLAIN ANALYZE (true: run it too).
    Explain(Box<Query>, bool),
    /// Changes rows of one table in `from`: the one `target` names (its alias
    /// or name), or, with no target, the one table that has the SET columns.
    Update { target: Option<String>, from: From, sets: Vec<(String, Expr)>, filter: Option<Expr> },
    /// Deletes rows of one table in `from`, chosen as for Update.
    Delete { target: Option<String>, from: From, filter: Option<Expr> },
    Begin,
    Commit,
    Rollback,
    ShowTables,
    ShowIndex(String),
    Describe(String),
    /// CREATE TOP LIST name ON t [IN w] BY SUM(child.col) | COUNT(child.*)
    CreateTop { name: String, on: String, child: String, col: Option<String>, within: Option<String> },
    DropTop { name: String },
    ShowTops,
    /// Save the state to pages now.
    Checkpoint,
    /// ASK 'a question in plain words': the server's model writes the SQL.
    Ask(String),
    /// ASK CONFIRM n: run the change question n suggested.
    AskConfirm(u64),
    /// SHOW QUESTIONS: the questions asked, their SQL and what came of each.
    ShowQuestions,
    /// SHOW ASK PROMPT: what the model is told for this account, before the question.
    ShowAskPrompt,
    /// CREATE PROCEDURE: its name and the statement as written, which is
    /// what is kept. `Proc` is what it reads as.
    CreateProcedure { name: String, text: String, if_not_exists: bool },
    DropProcedure { name: String, if_exists: bool },
    /// CALL name(values). A value for an OUT parameter is a variable's name.
    Call { name: String, args: Vec<Expr> },
    ShowCreateProcedure(String),
    /// SHOW PROCEDURE STATUS.
    ShowProcedures,
    /// SET @a = value, @b = value: variables of the connection.
    SetVars(Vec<(String, Expr)>),
}

/// A stored procedure, read from its CREATE PROCEDURE.
#[derive(Clone, Debug, PartialEq)]
pub struct Proc {
    pub name: String,
    /// The name as written.
    pub shown: String,
    pub params: Vec<ProcParam>,
    pub body: Vec<PStmt>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProcParam {
    pub name: String,
    pub ty: Type,
    pub input: bool,
    pub output: bool,
}

/// One statement of a procedure's body.
#[derive(Clone, Debug, PartialEq)]
pub enum PStmt {
    Block(Vec<PStmt>),
    Declare(Vec<String>, Type, Option<Expr>),
    /// SET a = value, @b = value.
    Set(Vec<(String, Expr)>),
    /// IF and its ELSEIFs, each with its statements, then ELSE's.
    If(Vec<(Expr, Vec<PStmt>)>, Vec<PStmt>),
    /// WHILE condition DO statements END WHILE.
    While(Expr, Vec<PStmt>),
    /// A statement of SQL; the variables its LIMIT and OFFSET name, which
    /// stand in it as placeholders; whether it is a locking read; whether
    /// it assigns an @variable as it runs (`@v := value`).
    Sql(Stmt, Vec<String>, bool, bool, OwnShapes),
    /// SELECT ... INTO variables: the query, its LIMIT variables, the targets.
    Into(Box<Stmt>, Vec<String>, Vec<String>, OwnShapes),
    Call(String, Vec<Expr>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Query(Box<Query>),
}

struct P {
    toks: Vec<Tok>,
    spans: Vec<(usize, usize)>,
    src: String,
    at: usize,
    params: usize,
    /// Names declared so far in a CREATE or ALTER TABLE, as written.
    written: Vec<String>,
    /// In a procedure's statement: the variables LIMIT and OFFSET named,
    /// each standing as the placeholder of its position.
    limit_vars: Option<Vec<String>>,
    /// The statement being read holds `@v := value`.
    assigns: bool,
}

impl P {
    fn new(src: &str) -> Result<P, String> {
        Ok(P::of(src, lex_spans(src)?))
    }
    fn of(src: &str, (toks, spans): (Vec<Tok>, Vec<(usize, usize)>)) -> P {
        P { toks, spans, src: src.to_string(), at: 0, params: 0, written: Vec::new(), limit_vars: None, assigns: false }
    }
    /// A number or a text standing alone, as most values of an INSERT do: taken as it is.
    fn alone(&mut self) -> Result<Option<Expr>, String> {
        if !matches!(self.toks.get(self.at + 1), Some(Tok::Sym("," | ")"))) {
            return Ok(None);
        }
        let v = match self.toks.get_mut(self.at) {
            Some(Tok::Str(s)) => Value::Text(std::mem::take(s)),
            Some(Tok::Num(n)) => number_literal(n)?,
            _ => return Ok(None),
        };
        self.at += 1;
        Ok(Some(Expr::Lit(v)))
    }
    /// A name token as written, case kept, without its backticks or quotes.
    fn raw_name(&self, i: usize) -> String {
        let raw = &self.src[self.spans[i].0..self.spans[i].1];
        for q in ['`', '"'] {
            if raw.len() >= 2 && raw.starts_with(q) && raw.ends_with(q) {
                return raw[1..raw.len() - 1].replace(&format!("{q}{q}"), &q.to_string());
            }
        }
        raw.to_string()
    }

    /// The text of tokens from..to as written.
    fn text(&self, from: usize, to: usize) -> String {
        if to <= from {
            return String::new();
        }
        self.src[self.spans[from].0..self.spans[to - 1].1].to_string()
    }
}

// ---- Stored procedures --------------------------------------------------------

/// What a procedure's body can't hold yet, by its first word.
const NOT_IN_BODY: &[&str] = &["loop", "repeat", "leave", "iterate", "return", "open", "fetch", "close", "signal", "resignal", "prepare", "execute", "deallocate"];

impl P {
    /// A procedure's name, with or without its database before it, and as written.
    fn routine_name(&mut self) -> Result<(String, String), String> {
        let one = |p: &mut P| -> Result<(String, String), String> {
            match p.peek().cloned() {
                // Under ANSI_QUOTES, as mysqldump may write it: "name".
                Some(Tok::Str(s)) => {
                    p.at += 1;
                    Ok((s.to_lowercase(), s))
                }
                Some(Tok::Word(w) | Tok::Quoted(w)) => {
                    p.at += 1;
                    Ok((w, p.raw_name(p.at - 1)))
                }
                _ => Err(format!("expected a procedure's name but found {}", p.found())),
            }
        };
        let first = one(self)?;
        if self.sym(".") { one(self) } else { Ok(first) }
    }

    /// After CALL: the name and the values.
    fn call_rest(&mut self) -> Result<(String, Vec<Expr>), String> {
        let name = self.routine_name()?.0;
        let args = if self.sym("(") { self.args()? } else { Vec::new() };
        Ok((name, args))
    }

    /// `a = value, @b := value` after SET.
    fn var_sets(&mut self) -> Result<Vec<(String, Expr)>, String> {
        let mut out = Vec::new();
        loop {
            let name = match self.peek().cloned() {
                Some(Tok::Word(w) | Tok::Quoted(w)) => w,
                _ => return Err(format!("expected a variable after SET but found {}", self.found())),
            };
            self.at += 1;
            if !self.sym("=") && !self.sym(":=") {
                return Err(format!("expected '=' after {name} but found {}", self.found()));
            }
            out.push((name, self.expr()?));
            if !self.sym(",") {
                return Ok(out);
            }
        }
    }

    /// A type for a parameter or a variable; what it is stored in doesn't matter.
    fn var_type(&mut self) -> Result<Type, String> {
        let ty = self.col_type()?;
        loop {
            if self.words(&["character", "set"]) || self.word("charset") || self.word("collate") {
                self.at += 1;
            } else {
                return Ok(ty);
            }
        }
    }

    fn create_procedure(&mut self) -> Result<Proc, String> {
        let start = self.at;
        self.expect_word("create")?;
        if self.word("definer") {
            self.expect_sym("=")?;
            self.at += 1;
            match self.peek() {
                Some(Tok::Word(w)) if w == "@" => self.at += 2,
                Some(Tok::Word(w)) if w.starts_with('@') => self.at += 1,
                _ => {}
            }
            if self.sym("(") {
                self.expect_sym(")")?;
            }
        }
        self.expect_word("procedure")?;
        self.words(&["if", "not", "exists"]);
        let (name, shown) = self.routine_name()?;
        self.expect_sym("(")?;
        let mut params: Vec<ProcParam> = Vec::new();
        while !self.sym(")") {
            let (mut input, mut output) = (true, false);
            // IN, OUT and INOUT, unless that word is the parameter's own name.
            if matches!(self.toks.get(self.at + 1), Some(Tok::Word(_) | Tok::Quoted(_))) && matches!(self.toks.get(self.at + 2), Some(Tok::Word(_))) {
                if self.word("out") {
                    (input, output) = (false, true);
                } else if self.word("inout") {
                    output = true;
                } else {
                    self.word("in");
                }
            } else if self.peek_word("in") {
                self.at += 1;
            }
            let pname = match self.peek().cloned() {
                Some(Tok::Word(w) | Tok::Quoted(w)) => w,
                _ => return Err(format!("expected a parameter's name but found {}", self.found())),
            };
            self.at += 1;
            if params.iter().any(|p| p.name == pname) {
                return Err(format!("procedure {shown} has two parameters named {pname}"));
            }
            params.push(ProcParam { name: pname, ty: self.var_type()?, input, output });
            if !self.sym(",") {
                self.expect_sym(")")?;
                break;
            }
        }
        loop {
            if self.word("comment") {
                self.string()?;
            } else if self.words(&["language", "sql"]) || self.word("deterministic") || self.words(&["not", "deterministic"]) || self.words(&["contains", "sql"]) || self.words(&["no", "sql"]) {
            } else if self.words(&["reads", "sql", "data"]) || self.words(&["modifies", "sql", "data"]) || self.words(&["sql", "security", "definer"]) || self.words(&["sql", "security", "invoker"]) {
            } else {
                break;
            }
        }
        if self.peek().is_none() {
            return Err(format!("procedure {shown} has no body"));
        }
        let body = vec![self.pstmt()?];
        if self.params > 0 {
            return Err("? can't stand in a procedure".into());
        }
        Ok(Proc { name, shown, params, body, text: self.text(start, self.at) })
    }

    /// Statements up to one of the words in `ends`, which is left to the caller.
    fn pstmts(&mut self, ends: &[&str]) -> Result<Vec<PStmt>, String> {
        let mut out = Vec::new();
        loop {
            while self.sym(";") {}
            match self.peek() {
                None => return Err(format!("the procedure's body isn't closed: expected {}", ends.last().unwrap().to_uppercase())),
                Some(Tok::Word(w)) if ends.contains(&w.as_str()) => return Ok(out),
                _ => out.push(self.pstmt()?),
            }
        }
    }

    /// One statement of a body. The `;` after it is left.
    fn pstmt(&mut self) -> Result<PStmt, String> {
        // A label before BEGIN or WHILE (`name: BEGIN`) isn't read: ':' isn't a symbol here.
        if self.word("begin") {
            let b = self.pstmts(&["end"])?;
            self.expect_word("end")?;
            return Ok(PStmt::Block(b));
        }
        if self.word("declare") {
            let mut names = vec![self.name()?];
            while self.sym(",") {
                names.push(self.name()?);
            }
            if ["cursor", "handler", "condition"].iter().any(|w| self.peek_word(w)) {
                return Err("DECLARE ... CURSOR, HANDLER and CONDITION aren't built in procedures yet".into());
            }
            let ty = self.var_type()?;
            let default = if self.word("default") { Some(self.expr()?) } else { None };
            return Ok(PStmt::Declare(names, ty, default));
        }
        if self.peek_word("set") && !matches!(self.toks.get(self.at + 1), Some(Tok::Word(w)) if w == "foreign_key_checks" || w.starts_with("@@")) {
            self.at += 1;
            return Ok(PStmt::Set(self.var_sets()?));
        }
        if self.word("if") {
            let mut arms = Vec::new();
            let mut els = Vec::new();
            loop {
                let cond = self.expr()?;
                self.expect_word("then")?;
                arms.push((cond, self.pstmts(&["elseif", "else", "end"])?));
                if self.word("elseif") {
                    continue;
                }
                if self.word("else") {
                    els = self.pstmts(&["end"])?;
                }
                self.expect_word("end")?;
                self.expect_word("if")?;
                return Ok(PStmt::If(arms, els));
            }
        }
        if self.word("case") {
            let operand = if self.peek_word("when") { None } else { Some(self.expr()?) };
            let mut arms = Vec::new();
            let mut els = Vec::new();
            while self.word("when") {
                let v = self.expr()?;
                self.expect_word("then")?;
                let cond = match &operand {
                    Some(o) => Expr::Cmp("=", Box::new(o.clone()), Box::new(v)),
                    None => v,
                };
                arms.push((cond, self.pstmts(&["when", "else", "end"])?));
            }
            if arms.is_empty() {
                return Err("CASE needs at least one WHEN".into());
            }
            if self.word("else") {
                els = self.pstmts(&["end"])?;
            }
            self.expect_word("end")?;
            self.expect_word("case")?;
            return Ok(PStmt::If(arms, els));
        }
        if self.word("while") {
            let cond = self.expr()?;
            self.expect_word("do")?;
            let body = self.pstmts(&["end"])?;
            self.expect_word("end")?;
            self.expect_word("while")?;
            return Ok(PStmt::While(cond, body));
        }
        if self.word("call") {
            let (name, args) = self.call_rest()?;
            return Ok(PStmt::Call(name, args));
        }
        if let Some(Tok::Word(w)) = self.peek() {
            if NOT_IN_BODY.contains(&w.as_str()) {
                return Err(format!("{} isn't built in procedures yet", w.to_uppercase()));
            }
        }
        // A statement of SQL, up to its `;`.
        let mut end = self.toks[self.at..].iter().position(|t| *t == Tok::Sym(";")).map_or(self.toks.len(), |n| self.at + n);
        let cut = |p: &mut P, from: usize, to: usize, end: &mut usize| {
            p.toks.drain(from..to);
            p.spans.drain(from..to);
            *end -= to - from;
        };
        let (mut targets, mut locking) = (Vec::new(), false);
        if self.peek_word("select") {
            let word_at = |p: &P, i: usize, w: &str| matches!(p.toks.get(i), Some(Tok::Word(x)) if x == w);
            for tail in [&["for", "update"][..], &["for", "share"], &["lock", "in", "share", "mode"]] {
                let n = tail.len();
                if end >= self.at + n && tail.iter().enumerate().all(|(i, w)| word_at(self, end - n + i, w)) {
                    cut(self, end - n, end, &mut end);
                    locking = true;
                }
            }
            let (mut depth, mut i) = (0i32, self.at);
            while i < end {
                match &self.toks[i] {
                    Tok::Sym("(") => depth += 1,
                    Tok::Sym(")") => depth -= 1,
                    Tok::Word(w) if w == "into" && depth == 0 => {
                        let mut j = i + 1;
                        loop {
                            match self.toks.get(j) {
                                Some(Tok::Word(v) | Tok::Quoted(v)) if j < end => targets.push(v.clone()),
                                _ => return Err("expected a variable after INTO".into()),
                            }
                            j += 1;
                            if j < end && self.toks[j] == Tok::Sym(",") {
                                j += 1;
                            } else {
                                break;
                            }
                        }
                        cut(self, i, j, &mut end);
                        break;
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        self.params = 0;
        self.limit_vars = Some(Vec::new());
        self.assigns = false;
        let stmt = self.stmt();
        let names = self.limit_vars.take().unwrap_or_default();
        let stmt = stmt?;
        if self.at != end {
            return Err(format!("unexpected {} in a procedure's statement", self.found()));
        }
        if self.params != names.len() {
            return Err("? can't stand in a procedure".into());
        }
        self.params = 0;
        match (stmt, targets.is_empty()) {
            (stmt @ Stmt::Select(_), false) => Ok(PStmt::Into(Box::new(stmt), names, targets, OwnShapes::default())),
            (stmt @ (Stmt::CreateProcedure { .. } | Stmt::DropProcedure { .. } | Stmt::SetVars(_)), _) => Err(format!("a procedure can't hold this statement: {stmt:?}").chars().take(90).collect()),
            (Stmt::Call { name, args }, _) => Ok(PStmt::Call(name, args)),
            (stmt, _) => Ok(PStmt::Sql(stmt, names, locking, self.assigns, OwnShapes::default())),
        }
    }
}

/// Read a CREATE PROCEDURE as it was written.
pub fn parse_procedure(text: &str) -> Result<Proc, String> {
    let mut p = P::new(text)?;
    let proc = p.create_procedure()?;
    while p.sym(";") {}
    if p.peek().is_some() {
        return Err(format!("unexpected {} after the procedure", p.found()));
    }
    Ok(proc)
}

/// Words that can't be used as a bare name, because the grammar would read them otherwise.
const RESERVED: &[&str] = &[
    "select", "from", "where", "and", "or", "not", "null", "is", "in", "between", "like", "order", "by", "limit", "offset",
    "insert", "into", "values", "update", "set", "delete", "create", "table", "drop", "as", "asc", "desc", "true", "false",
    "also", "default", "join", "inner", "left", "right", "outer", "cross", "on", "group", "having", "union",
    "distinct", "case", "when", "then", "else", "end", "exists", "all", "interval", "index", "key", "unique", "using",
];

/// How the refusal of a second table in SET starts.
const MANY: &str = "SET changes one table at a time here: ";

/// Units DATE_ADD and INTERVAL take.
const UNITS: &[&str] = &["microsecond", "second", "minute", "hour", "day", "week", "month", "quarter", "year"];

impl P {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.at)
    }
    fn peek_word(&self, w: &str) -> bool {
        matches!(self.peek(), Some(Tok::Word(x)) if x == w)
    }
    fn word(&mut self, w: &str) -> bool {
        if self.peek_word(w) {
            self.at += 1;
            true
        } else {
            false
        }
    }
    fn words(&mut self, ws: &[&str]) -> bool {
        let save = self.at;
        for w in ws {
            if !self.word(w) {
                self.at = save;
                return false;
            }
        }
        true
    }
    fn sym(&mut self, s: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Sym(x)) if *x == s) {
            self.at += 1;
            true
        } else {
            false
        }
    }
    fn found(&self) -> String {
        match self.peek() {
            None => "the end".into(),
            Some(Tok::Word(w) | Tok::Quoted(w)) => format!("'{w}'"),
            Some(Tok::Num(n)) => n.clone(),
            Some(Tok::Str(s)) => format!("'{s}'"),
            Some(Tok::Sym(s)) => format!("'{s}'"),
        }
    }
    fn expect_word(&mut self, w: &str) -> Result<(), String> {
        if self.word(w) { Ok(()) } else { Err(format!("expected {} but found {}", w.to_uppercase(), self.found())) }
    }
    fn expect_sym(&mut self, s: &str) -> Result<(), String> {
        if self.sym(s) { Ok(()) } else { Err(format!("expected '{s}' but found {}", self.found())) }
    }
    fn name(&mut self) -> Result<String, String> {
        match self.peek().cloned() {
            Some(Tok::Quoted(w)) => {
                self.at += 1;
                Ok(w)
            }
            Some(Tok::Word(w)) if !RESERVED.contains(&w.as_str()) => {
                self.at += 1;
                Ok(w)
            }
            _ => Err(format!("expected a name but found {}", self.found())),
        }
    }
    /// A name being declared: how it's written is kept.
    fn new_name(&mut self) -> Result<String, String> {
        let at = self.at;
        let n = self.name()?;
        let raw = self.raw_name(at);
        self.written.push(raw);
        Ok(n)
    }
    /// A name after `table.`: reserved words are names there, as in MySQL (`c.key`).
    fn name_after_dot(&mut self) -> Result<String, String> {
        match self.peek().cloned() {
            Some(Tok::Quoted(w) | Tok::Word(w)) => {
                self.at += 1;
                Ok(w)
            }
            _ => Err(format!("expected a name but found {}", self.found())),
        }
    }
    /// `[table.]column = value, ...` as in UPDATE's SET; the table part, if
    /// any, must be `table`.
    fn assignments(&mut self, table: Option<&str>) -> Result<(Option<String>, Vec<(String, Expr)>), String> {
        let mut qual: Option<String> = None;
        let mut sets = Vec::new();
        loop {
            let mut col = self.name()?;
            if self.sym(".") {
                if let Some(t) = table {
                    if col != t {
                        return Err(format!("'{col}' isn't the table being changed"));
                    }
                }
                match &qual {
                    Some(q) if *q != col => return Err(format!("{MANY}{q} and {col} are both named")),
                    _ => qual = Some(col),
                }
                col = self.name_after_dot()?;
            }
            self.expect_sym("=")?;
            sets.push((col, self.expr()?));
            if !self.sym(",") {
                break;
            }
        }
        Ok((qual, sets))
    }
    /// Assignments to more than one table: each says its table.
    fn assignments_many(&mut self) -> Result<Vec<(String, Vec<(String, Expr)>)>, String> {
        let mut groups: Vec<(String, Vec<(String, Expr)>)> = Vec::new();
        loop {
            let t = self.name()?;
            if !self.sym(".") {
                return Err(format!("SET changes more than one table: write which table {t} is of, as table.{t}"));
            }
            let col = self.name_after_dot()?;
            self.expect_sym("=")?;
            let e = self.expr()?;
            match groups.iter_mut().find(|(x, _)| *x == t) {
                Some((_, l)) => l.push((col, e)),
                None => groups.push((t, vec![(col, e)])),
            }
            if !self.sym(",") {
                return Ok(groups);
            }
        }
    }
    /// A number in LIMIT, or a placeholder for one.
    fn count(&mut self) -> Result<(u64, Option<usize>), String> {
        if let (true, Some(Tok::Word(w))) = (self.limit_vars.is_some(), self.peek().cloned()) {
            self.limit_vars.as_mut().unwrap().push(w);
            self.at += 1;
            self.params += 1;
            return Ok((0, Some(self.params - 1)));
        }
        if self.sym("?") {
            self.params += 1;
            return Ok((0, Some(self.params - 1)));
        }
        Ok((self.number()?, None))
    }
    fn number(&mut self) -> Result<u64, String> {
        match self.peek().cloned() {
            Some(Tok::Num(n)) => {
                self.at += 1;
                n.parse().map_err(|_| format!("{n} isn't a whole number"))
            }
            _ => Err(format!("expected a number but found {}", self.found())),
        }
    }
    fn string(&mut self) -> Result<String, String> {
        match self.peek().cloned() {
            Some(Tok::Str(s)) => {
                self.at += 1;
                Ok(s)
            }
            _ => Err(format!("expected quoted text but found {}", self.found())),
        }
    }
    fn names(&mut self) -> Result<Vec<String>, String> {
        let mut v = vec![self.name()?];
        while self.sym(",") {
            v.push(self.name()?);
        }
        Ok(v)
    }
    /// `(a, b DESC, c(20))`. An index is read either way round, so ASC and
    /// DESC change nothing; and it holds whole values, so a length doesn't
    /// either, unless it says that unique values are told apart by their start.
    fn index_cols(&mut self, unique: bool) -> Result<Vec<String>, String> {
        self.expect_sym("(")?;
        let mut v = Vec::new();
        loop {
            let c = self.name()?;
            if self.sym("(") {
                self.number()?;
                self.expect_sym(")")?;
                if unique {
                    return Err(format!("a unique index on the first letters of {c} isn't here: it holds whole values"));
                }
            }
            if !self.word("asc") {
                self.word("desc");
            }
            v.push(c);
            if !self.sym(",") {
                break;
            }
        }
        self.expect_sym(")")?;
        Ok(v)
    }
    fn paren_names(&mut self) -> Result<Vec<String>, String> {
        self.expect_sym("(")?;
        let v = self.names()?;
        self.expect_sym(")")?;
        Ok(v)
    }

    fn on_duplicate(&mut self, table: &str) -> Result<Option<Vec<(String, Expr)>>, String> {
        if !self.words(&["on", "duplicate", "key", "update"]) {
            return Ok(None);
        }
        Ok(Some(self.assignments(Some(table))?.1))
    }

    fn stmt(&mut self) -> Result<Stmt, String> {
        if self.peek_word("create") {
            // CREATE [DEFINER = user@host] PROCEDURE: the word comes before any bracket.
            let ahead = self.toks[self.at..].iter().take(9).take_while(|t| **t != Tok::Sym("(")).find(|t| matches!(t, Tok::Word(w) if w == "procedure" || w == "function" || w == "trigger" || w == "view"));
            match ahead {
                Some(Tok::Word(w)) if w == "procedure" => {
                    let from = self.at;
                    let proc = self.create_procedure()?;
                    let if_not_exists = self.toks[from..self.at].windows(4).take(8).any(|w| matches!(w, [Tok::Word(a), Tok::Word(b), Tok::Word(c), Tok::Word(d)] if a == "procedure" && b == "if" && c == "not" && d == "exists"));
                    return Ok(Stmt::CreateProcedure { name: proc.name, text: proc.text, if_not_exists });
                }
                Some(Tok::Word(w)) => return Err(format!("CREATE {} isn't built here: procedures are (CREATE PROCEDURE)", w.to_uppercase())),
                _ => {}
            }
        }
        if self.words(&["drop", "procedure"]) {
            let if_exists = self.words(&["if", "exists"]);
            return Ok(Stmt::DropProcedure { name: self.routine_name()?.0, if_exists });
        }
        if self.words(&["show", "create", "procedure"]) {
            return Ok(Stmt::ShowCreateProcedure(self.routine_name()?.0));
        }
        if self.words(&["show", "procedure", "status"]) {
            // LIKE and WHERE after it choose among them; all are listed.
            while self.peek().is_some() && !matches!(self.peek(), Some(Tok::Sym(";"))) {
                self.at += 1;
            }
            return Ok(Stmt::ShowProcedures);
        }
        if self.word("call") {
            let (name, args) = self.call_rest()?;
            return Ok(Stmt::Call { name, args });
        }
        if self.peek_word("set") && matches!(self.toks.get(self.at + 1), Some(Tok::Word(w)) if w.starts_with('@') && !w.starts_with("@@") && w.len() > 1) {
            self.at += 1;
            return Ok(Stmt::SetVars(self.var_sets()?));
        }
        if self.words(&["set", "foreign_key_checks"]) {
            self.expect_sym("=")?;
            return Ok(Stmt::SetKeyChecks(self.number()? != 0));
        }
        if self.words(&["create", "top", "list"]) {
            let name = self.name()?;
            self.expect_word("on")?;
            let on = self.name()?;
            let within = if self.word("in") { Some(self.name()?) } else { None };
            self.expect_word("by")?;
            let sum = if self.word("sum") {
                true
            } else if self.word("count") {
                false
            } else {
                return Err(format!("a top list is BY SUM(table.column) or BY COUNT(table.*), not {}", self.found()));
            };
            self.expect_sym("(")?;
            let child = self.name()?;
            self.expect_sym(".")?;
            let col = if sum {
                Some(self.name()?)
            } else {
                self.expect_sym("*")?;
                None
            };
            self.expect_sym(")")?;
            return Ok(Stmt::CreateTop { name, on, child, col, within });
        }
        if self.words(&["drop", "top", "list"]) {
            return Ok(Stmt::DropTop { name: self.name()? });
        }
        if self.words(&["show", "top", "lists"]) {
            return Ok(Stmt::ShowTops);
        }
        if self.word("checkpoint") {
            return Ok(Stmt::Checkpoint);
        }
        if self.words(&["show", "questions"]) {
            return Ok(Stmt::ShowQuestions);
        }
        if self.words(&["show", "ask", "prompt"]) {
            return Ok(Stmt::ShowAskPrompt);
        }
        if self.word("ask") {
            if self.word("confirm") {
                return Ok(Stmt::AskConfirm(self.number()?));
            }
            return match self.peek().cloned() {
                Some(Tok::Str(q) | Tok::Quoted(q)) if !q.trim().is_empty() => {
                    self.at += 1;
                    Ok(Stmt::Ask(q))
                }
                _ => Err(format!("ASK takes a question in quotes, as in ASK 'how many orders were placed today?', not {}", self.found())),
            };
        }
        if self.word("create") {
            let unique = self.word("unique");
            if self.word("index") || (unique && self.word("key")) {
                let if_not_exists = self.words(&["if", "not", "exists"]);
                let name = self.name()?;
                self.expect_word("on")?;
                let table = self.name()?;
                let cols = self.index_cols(unique)?;
                return Ok(Stmt::CreateIndex { table, index: IndexDef { name, cols, unique }, if_not_exists });
            }
            if unique {
                return Err(format!("expected INDEX after UNIQUE but found {}", self.found()));
            }
            self.expect_word("table")?;
            return self.create_table();
        }
        if self.words(&["alter", "table"]) {
            self.written.clear();
            let table = self.name()?;
            let actions = self.alter_actions()?;
            return Ok(match actions.as_slice() {
                [AlterAction::NextId(next)] => Stmt::SetNextId { table, next: *next },
                _ => Stmt::Alter { table, actions, written: std::mem::take(&mut self.written) },
            });
        }
        if self.word("rename") {
            self.expect_word("table")?;
            let mut pairs = Vec::new();
            loop {
                let from = self.name()?;
                self.expect_word("to")?;
                pairs.push((from, self.name()?));
                if !self.sym(",") {
                    break;
                }
            }
            return Ok(Stmt::RenameTable(pairs));
        }
        if self.word("truncate") {
            self.word("table");
            return Ok(Stmt::Truncate(self.name()?));
        }
        if self.word("drop") {
            if self.word("index") {
                let name = self.name()?;
                self.expect_word("on")?;
                return Ok(Stmt::DropIndex { table: self.name()?, name });
            }
            self.expect_word("table")?;
            let if_exists = self.words(&["if", "exists"]);
            return Ok(Stmt::DropTable { name: self.name()?, if_exists });
        }
        if self.word("insert") {
            let ignore = self.word("ignore");
            self.expect_word("into")?;
            let table = self.name()?;
            let cols = if matches!(self.peek(), Some(Tok::Sym("("))) && matches!(self.toks.get(self.at + 1), Some(Tok::Sym(")"))) {
                // `()`: no columns named, every one takes its default.
                self.at += 2;
                Some(Vec::new())
            } else if matches!(self.peek(), Some(Tok::Sym("("))) && !matches!(self.toks.get(self.at + 1), Some(Tok::Word(w)) if w == "select") {
                Some(self.paren_names()?)
            } else {
                None
            };
            if self.peek_word("select") || matches!(self.peek(), Some(Tok::Sym("("))) {
                let source = InsertSource::Query(Box::new(self.query()?));
                let on_dup = self.on_duplicate(&table)?;
                return Ok(Stmt::Insert { table, cols, source, on_dup, ignore });
            }
            if !self.word("values") && !self.word("value") {
                return Err(format!("expected VALUES or SELECT but found {}", self.found()));
            }
            let mut rows = Vec::new();
            loop {
                self.expect_sym("(")?;
                // DEFAULT for a value: the column's default, as if it weren't named.
                let mut row = Vec::new();
                if !self.sym(")") {
                    loop {
                        row.push(match self.alone()? {
                            Some(e) => e,
                            None if self.word("default") => Expr::Default,
                            None => self.expr()?,
                        });
                        if !self.sym(",") {
                            break;
                        }
                    }
                    self.expect_sym(")")?;
                }
                rows.push(row);
                if !self.sym(",") {
                    break;
                }
            }
            let on_dup = self.on_duplicate(&table)?;
            return Ok(Stmt::Insert { table, cols, source: InsertSource::Values(rows), on_dup, ignore });
        }
        if self.peek_word("select") || (matches!(self.peek(), Some(Tok::Sym("("))) && self.looks_like_query()) {
            return Ok(Stmt::Select(Box::new(self.query()?)));
        }
        if self.word("explain") {
            let analyze = self.word("analyze");
            if !analyze {
                self.word("cost");
            }
            return Ok(Stmt::Explain(Box::new(self.query()?), analyze));
        }
        if self.word("update") {
            // UPDATE t [alias] SET ..., or UPDATE t1 JOIN t2 ON ... SET ...
            let from = self.from_list()?;
            self.expect_word("set")?;
            let (start, params) = (self.at, self.params);
            let (target, sets) = match self.assignments(None) {
                Ok(x) => x,
                Err(e) if e.starts_with(MANY) => {
                    // Read again from SET: the placeholders too count from there.
                    (self.at, self.params) = (start, params);
                    let groups = self.assignments_many()?;
                    let filter = if self.word("where") { Some(self.expr()?) } else { None };
                    return Ok(Stmt::UpdateMany { from, groups, filter });
                }
                Err(e) => return Err(e),
            };
            let filter = if self.word("where") { Some(self.expr()?) } else { None };
            if let (Some(q), From::Table { name, alias }) = (&target, &from) {
                if q != alias.as_ref().unwrap_or(name) {
                    return Err(format!("'{q}' isn't the table being changed"));
                }
            }
            return Ok(Stmt::Update { target, from, sets, filter });
        }
        if self.word("delete") {
            // DELETE FROM t [alias] WHERE ..., or DELETE t1 FROM t1 JOIN t2 ...
            let target = if self.peek_word("from") {
                None
            } else {
                let t = self.name()?;
                if self.sym(".") {
                    self.expect_sym("*")?;
                }
                if self.sym(",") {
                    return Err("DELETE takes rows from one table at a time here".into());
                }
                Some(t)
            };
            self.expect_word("from")?;
            let from = if target.is_some() { self.from_list()? } else { self.table_ref()? };
            if matches!(from, From::Sub { .. }) {
                return Err("DELETE needs a table, not a query".into());
            }
            let filter = if self.word("where") { Some(self.expr()?) } else { None };
            return Ok(Stmt::Delete { target, from, filter });
        }
        if self.word("begin") || self.words(&["start", "transaction"]) {
            self.word("work");
            return Ok(Stmt::Begin);
        }
        if self.word("commit") {
            self.word("work");
            return Ok(Stmt::Commit);
        }
        if self.word("rollback") {
            self.word("work");
            return Ok(Stmt::Rollback);
        }
        if self.words(&["show", "tables"]) {
            return Ok(Stmt::ShowTables);
        }
        if self.word("show") && (self.word("index") || self.word("indexes") || self.word("keys")) {
            if !self.word("from") {
                self.expect_word("in")?;
            }
            return Ok(Stmt::ShowIndex(self.name()?));
        }
        if self.word("describe") || self.word("desc") {
            return Ok(Stmt::Describe(self.name()?));
        }
        Err(format!("{} isn't a statement this engine runs yet", self.found()))
    }

    /// After a '(', whether a SELECT follows (any number of brackets in).
    fn looks_like_query(&self) -> bool {
        let mut i = self.at;
        while matches!(self.toks.get(i), Some(Tok::Sym("("))) {
            i += 1;
        }
        matches!(self.toks.get(i), Some(Tok::Word(w)) if w == "select")
    }

    fn create_table(&mut self) -> Result<Stmt, String> {
        let if_not_exists = self.words(&["if", "not", "exists"]);
        let name = self.name()?;
        let parent = if self.word("in") { Some(self.name()?) } else { None };
        self.written.clear();
        let owner_name = if parent.is_some() && self.word("as") { Some(self.new_name()?) } else { None };
        let mut fks = Vec::new();
        if parent.is_some() && self.word("constraint") {
            let col = owner_name.clone().unwrap_or_else(|| format!("{}_id", parent.as_ref().unwrap()));
            fks.push((self.new_name()?, col));
        }
        let mut also = Vec::new();
        let mut also_names = Vec::new();
        if self.word("also") {
            loop {
                also.push(self.name()?);
                also_names.push(if self.word("as") { Some(self.new_name()?) } else { None });
                if self.word("constraint") {
                    let col = also_names.last().unwrap().clone().unwrap_or_else(|| format!("{}_id", also.last().unwrap()));
                    fks.push((self.new_name()?, col));
                }
                if !self.sym(",") {
                    break;
                }
            }
        }
        if also_names.iter().all(Option::is_none) {
            also_names.clear();
        }
        self.expect_sym("(")?;
        let mut cols = Vec::new();
        let mut indexes = Vec::new();
        let mut checks = Vec::new();
        // MySQL's way of saying keys, worked into this engine's at the end.
        let mut keys = MyKeys::default();
        // `()`: a table of only its id and links.
        let empty = matches!(self.peek(), Some(Tok::Sym(")")));
        while !empty {
            if let Some(c) = self.check_clause()? {
                checks.push(c);
                if !self.sym(",") {
                    break;
                }
                continue;
            }
            let mut cname = None;
            let said_constraint = self.word("constraint");
            if said_constraint && !(self.peek_word("primary") || self.peek_word("unique") || self.peek_word("foreign")) {
                cname = Some(self.new_name()?);
            }
            // Taken, and no index made: MATCH ... AGAINST, which would use it, is refused.
            if !said_constraint && (self.word("fulltext") || self.word("spatial")) {
                if !self.word("index") {
                    self.word("key");
                }
                self.alter_index(false)?;
                self.index_options();
                if !self.sym(",") {
                    break;
                }
                continue;
            }
            let unique = self.word("unique");
            if self.words(&["primary", "key"]) {
                self.index_options();
                let cols = self.paren_names()?;
                self.index_options();
                if keys.primary.replace(cols).is_some() {
                    return Err(format!("table {name} has more than one primary key"));
                }
            } else if self.words(&["foreign", "key"]) {
                keys.foreign.push(self.foreign_key(cname.clone())?);
            } else if unique || (!said_constraint && (self.word("index") || self.word("key"))) {
                if unique && !self.word("index") {
                    self.word("key");
                }
                self.index_options();
                let mut ix = self.alter_index(unique)?;
                self.index_options();
                if let Some(n) = cname.filter(|_| unique) {
                    ix.name = n;
                }
                indexes.push(ix);
            } else if said_constraint {
                return Err(format!("expected PRIMARY KEY, UNIQUE, FOREIGN KEY or CHECK after CONSTRAINT but found {}", self.found()));
            } else {
                let (c, k) = self.col_def_keys()?;
                if k.auto_increment {
                    keys.auto_increment.push(c.name.clone());
                }
                if k.primary {
                    if keys.primary.replace(vec![c.name.clone()]).is_some() {
                        return Err(format!("table {name} has more than one primary key"));
                    }
                }
                if k.unique {
                    indexes.push(IndexDef { name: c.name.clone(), cols: vec![c.name.clone()], unique: true });
                }
                if let Some(f) = k.references {
                    keys.foreign.push(f);
                }
                cols.push(c);
            }
            if !self.sym(",") {
                break;
            }
        }
        self.expect_sym(")")?;
        let mut order: Vec<String> = cols.iter().map(|c| c.name.clone()).collect();
        // This engine's own, for exports: `COLUMN ORDER (a, b, ...)`.
        if self.words(&["column", "order"]) {
            order = self.paren_names()?;
        }
        let (comment, next_id) = self.table_options()?;
        let (foreign, id_name) = keys.apply(&name, &mut cols, &mut indexes)?;
        Ok(Stmt::CreateTable { name, if_not_exists, parent, also, cols, indexes, comment, checks, next_id, owner_name, also_names, foreign, written: std::mem::take(&mut self.written), order, fks, id_name })
    }

    /// After FOREIGN KEY: `[index name] (cols) REFERENCES ...`.
    fn foreign_key(&mut self, name: Option<String>) -> Result<ForeignDef, String> {
        let index = if matches!(self.peek(), Some(Tok::Sym("("))) { None } else { Some(self.new_name()?) };
        let fcols = self.paren_names()?;
        self.expect_word("references")?;
        self.references(name.or(index), fcols)
    }

    /// `REFERENCES t [(cols)] [ON DELETE action] [ON UPDATE action]`, after REFERENCES.
    fn references(&mut self, name: Option<String>, cols: Vec<String>) -> Result<ForeignDef, String> {
        let table = self.name()?;
        let to = if matches!(self.peek(), Some(Tok::Sym("("))) { self.paren_names()? } else { vec!["id".to_string()] };
        let (mut on_delete, mut on_update) = ("restrict".to_string(), "restrict".to_string());
        loop {
            let delete = if self.words(&["on", "delete"]) {
                true
            } else if self.words(&["on", "update"]) {
                false
            } else {
                break;
            };
            let action = if self.word("cascade") {
                "cascade"
            } else if self.word("restrict") {
                "restrict"
            } else if self.words(&["no", "action"]) {
                "restrict"
            } else if self.words(&["set", "null"]) {
                "set null"
            } else if self.words(&["set", "default"]) {
                "set default"
            } else {
                return Err(format!("expected CASCADE, RESTRICT, NO ACTION, SET NULL or SET DEFAULT but found {}", self.found()));
            };
            if delete {
                on_delete = action.to_string();
            } else {
                on_update = action.to_string();
            }
        }
        let plain = self.word("plain");
        Ok(ForeignDef { name, cols, table, to, on_delete, on_update, plain })
    }

    /// `USING BTREE|HASH`, `COMMENT '...'`, `VISIBLE` and the like around an index: taken, change nothing.
    fn index_options(&mut self) {
        loop {
            if self.word("using") {
                self.at += 1;
            } else if self.word("visible") || self.word("invisible") {
            } else if self.peek_word("comment") && matches!(self.toks.get(self.at + 1), Some(Tok::Str(_))) {
                self.at += 2;
            } else if self.word("key_block_size") {
                self.sym("=");
                self.at += 1;
            } else {
                break;
            }
        }
    }

    /// After CREATE TABLE's columns: COMMENT and AUTO_INCREMENT are kept;
    /// ENGINE, CHARSET, COLLATE and ROW_FORMAT are taken and change nothing.
    fn table_options(&mut self) -> Result<(Option<String>, Option<u64>), String> {
        let (mut comment, mut next_id) = (None, None);
        loop {
            if self.word("comment") {
                self.sym("=");
                comment = Some(self.string()?);
            } else if self.word("auto_increment") {
                self.sym("=");
                let n = self.number()?;
                if n == 0 {
                    return Err("AUTO_INCREMENT starts at 1".into());
                }
                next_id = Some(n);
            } else if self.word("engine") || self.word("row_format") || self.word("stats_persistent") || self.word("key_block_size") {
                self.sym("=");
                self.at += 1;
            } else if self.words(&["default", "charset"]) || self.word("charset") || self.words(&["default", "character", "set"]) || self.words(&["character", "set"]) || self.word("collate") || self.words(&["default", "collate"]) {
                // Text is UTF-8 here, whatever is said.
                self.sym("=");
                self.at += 1;
            } else if !self.sym(",") {
                break;
            }
        }
        Ok((comment, next_id))
    }

    /// `[CONSTRAINT [name]] CHECK (expr)`, if one is next: its name and SQL.
    fn check_clause(&mut self) -> Result<Option<(Option<String>, String)>, String> {
        let save = self.at;
        let mut name = None;
        if self.word("constraint") {
            if !self.peek_word("check") {
                if self.peek_word("primary") || self.peek_word("unique") || self.peek_word("foreign") {
                    self.at = save;
                    return Ok(None);
                }
                name = Some(self.name()?);
            }
            if !self.peek_word("check") {
                // A key: the caller reads it.
                self.at = save;
                return Ok(None);
            }
        }
        if !self.word("check") {
            return Ok(None);
        }
        Ok(Some((name, self.paren_expr_text()?)))
    }

    /// `(expr)`: the expression's SQL as written, once it reads as an expression.
    fn paren_expr_text(&mut self) -> Result<String, String> {
        self.expect_sym("(")?;
        let from = self.at;
        self.expr()?;
        let text = self.text(from, self.at);
        self.expect_sym(")")?;
        Ok(text)
    }

    /// FIRST or AFTER c, after a column in ALTER TABLE.
    fn col_place(&mut self) -> Result<ColPlace, String> {
        Ok(if self.word("first") {
            ColPlace::First
        } else if self.word("after") {
            ColPlace::After(self.name()?)
        } else {
            ColPlace::Keep
        })
    }

    /// An index in ALTER TABLE ... ADD: [UNIQUE] INDEX|KEY [name] (cols).
    /// With no name, MySQL's: the first column's.
    fn alter_index(&mut self, unique: bool) -> Result<IndexDef, String> {
        let name = if matches!(self.peek(), Some(Tok::Sym("("))) { None } else { Some(self.name()?) };
        let cols = self.index_cols(unique)?;
        Ok(IndexDef { name: name.unwrap_or_else(|| cols[0].clone()), cols, unique })
    }

    fn alter_actions(&mut self) -> Result<Vec<AlterAction>, String> {
        let mut out = Vec::new();
        loop {
            let a = if self.word("add") {
                if self.word("unique") {
                    if !self.word("index") {
                        self.word("key");
                    }
                    AlterAction::AddIndex(self.alter_index(true)?)
                } else if self.word("index") || self.word("key") {
                    AlterAction::AddIndex(self.alter_index(false)?)
                } else if self.words(&["foreign", "key"]) {
                    AlterAction::AddForeign(self.foreign_key(None)?)
                } else if self.words(&["primary", "key"]) {
                    self.index_options();
                    let cols = self.paren_names()?;
                    self.index_options();
                    AlterAction::AddPrimary(cols)
                } else if self.word("constraint") {
                    let name = if self.peek_word("unique") || self.peek_word("foreign") || self.peek_word("primary") { None } else { Some(self.new_name()?) };
                    if self.words(&["foreign", "key"]) {
                        AlterAction::AddForeign(self.foreign_key(name)?)
                    } else if self.words(&["primary", "key"]) {
                        self.index_options();
                        let cols = self.paren_names()?;
                        self.index_options();
                        AlterAction::AddPrimary(cols)
                    } else {
                        self.expect_word("unique")?;
                        if !self.word("index") {
                            self.word("key");
                        }
                        let mut ix = self.alter_index(true)?;
                        if let Some(n) = name {
                            ix.name = n;
                        }
                        AlterAction::AddIndex(ix)
                    }
                } else {
                    self.word("column");
                    let (col, k) = self.col_def_keys()?;
                    if k.auto_increment {
                        return Err(format!("column {}: AUTO_INCREMENT is for the id a table is made with", col.name));
                    }
                    let name = col.name.clone();
                    out.push(AlterAction::AddColumn { col, at: self.col_place()? });
                    if k.primary {
                        out.push(AlterAction::AddPrimary(vec![name.clone()]));
                    }
                    if k.unique {
                        out.push(AlterAction::AddIndex(IndexDef { name: name.clone(), cols: vec![name], unique: true }));
                    }
                    if let Some(f) = k.references {
                        out.push(AlterAction::AddForeign(f));
                    }
                    if !self.sym(",") {
                        return Ok(out);
                    }
                    continue;
                }
            } else if self.word("drop") {
                if self.word("index") || self.word("key") {
                    AlterAction::DropIndex(self.name()?)
                } else if self.words(&["primary", "key"]) {
                    AlterAction::DropIndex("primary_key".into())
                } else if self.words(&["foreign", "key"]) {
                    AlterAction::DropConstraint { name: self.name()?, foreign: true }
                } else if self.word("constraint") || self.word("check") {
                    AlterAction::DropConstraint { name: self.name()?, foreign: false }
                } else {
                    self.word("column");
                    AlterAction::DropColumn(self.name()?)
                }
            } else if self.word("modify") {
                self.word("column");
                let col = self.col_def()?;
                AlterAction::Modify { from: col.name.clone(), col, at: self.col_place()? }
            } else if self.word("change") {
                self.word("column");
                let from = self.name()?;
                let col = self.col_def()?;
                AlterAction::Modify { from, col, at: self.col_place()? }
            } else if self.word("rename") {
                if self.word("column") {
                    let from = self.name()?;
                    self.expect_word("to")?;
                    AlterAction::RenameColumn { from, to: self.new_name()? }
                } else {
                    if !self.word("to") {
                        self.word("as");
                    }
                    AlterAction::RenameTo(self.name()?)
                }
            } else if self.word("alter") {
                self.word("column");
                let col = self.name()?;
                if self.words(&["set", "default"]) {
                    let e = self.unary()?;
                    let value = match e {
                        Expr::Lit(v) => v,
                        Expr::Neg(inner) => match *inner {
                            Expr::Lit(v) => crate::types::arith(crate::types::Arith::Sub, &Value::Int(0), &v)?,
                            _ => return Err(format!("the default for {col} must be a plain value")),
                        },
                        Expr::Func(f, a) if a.is_empty() && f == "json_array" => crate::json::Json::Arr(Vec::new()).value_of(),
                        Expr::Func(f, a) if a.is_empty() && f == "json_object" => crate::json::Json::Obj(Vec::new()).value_of(),
                        _ => return Err(format!("the default for {col} must be a plain value")),
                    };
                    AlterAction::Default { col, value: Some(value) }
                } else {
                    self.expect_word("drop")?;
                    self.expect_word("default")?;
                    AlterAction::Default { col, value: None }
                }
            } else if self.word("auto_increment") {
                self.sym("=");
                let next = self.number()?;
                if next == 0 {
                    return Err("AUTO_INCREMENT starts at 1".into());
                }
                AlterAction::NextId(next)
            } else if self.word("comment") {
                self.sym("=");
                AlterAction::Comment(self.string()?)
            } else if self.word("engine") || self.word("algorithm") || self.word("lock") || self.word("row_format") {
                // Taken and changes nothing: one engine, and changes are made whole.
                self.sym("=");
                self.at += 1;
                if !self.sym(",") {
                    break;
                }
                continue;
            } else if self.words(&["default", "charset"]) || self.word("charset") || self.words(&["default", "character", "set"]) || self.words(&["character", "set"]) || self.words(&["convert", "to", "character", "set"]) || self.word("collate") || self.words(&["default", "collate"]) {
                // Text is UTF-8 here, whatever is said.
                self.sym("=");
                self.at += 1;
                if self.word("collate") {
                    self.sym("=");
                    self.at += 1;
                }
                if !self.sym(",") {
                    break;
                }
                continue;
            } else {
                return Err(format!("ALTER TABLE can ADD, DROP, MODIFY, CHANGE, RENAME or ALTER a column, ADD or DROP an index, RENAME the table or set AUTO_INCREMENT, not {}", self.found()));
            };
            out.push(a);
            if !self.sym(",") {
                break;
            }
        }
        // Only options this engine takes and ignores: nothing to do.
        Ok(out)
    }

    /// A column in ALTER TABLE: keys on it are refused.
    fn col_def(&mut self) -> Result<ColDef, String> {
        let (c, k) = self.col_def_keys()?;
        if k.auto_increment || k.primary || k.unique || k.references.is_some() {
            return Err(format!(
                "column {}: in ALTER TABLE keys aren't declared on columns. Every table has an id made for it, and a unique column is ADD UNIQUE INDEX name (column)",
                c.name
            ));
        }
        Ok(c)
    }

    /// A column, and the MySQL keys said on it.
    fn col_def_keys(&mut self) -> Result<(ColDef, ColKeys), String> {
        let mut keys = ColKeys::default();
        let name = self.new_name()?;
        // SERIAL is MySQL's BIGINT UNSIGNED NOT NULL AUTO_INCREMENT UNIQUE.
        let serial = self.word("serial");
        let ty = if serial { Type::Int { bits: 64, unsigned: true } } else { self.col_type()? };
        let (mut nullable, mut default, mut comment) = (!serial, None, None);
        if serial {
            keys.auto_increment = true;
            keys.unique = true;
        }
        let (mut now, mut on_update) = (None, None);
        let mut said_null = false;
        let mut generated = None;
        let mut checks = Vec::new();
        loop {
            if self.words(&["generated", "always"]) {
                self.expect_word("as")?;
                generated = Some(self.paren_expr_text()?);
                if !self.word("stored") {
                    self.word("virtual");
                }
                continue;
            }
            if self.peek_word("as") {
                self.at += 1;
                generated = Some(self.paren_expr_text()?);
                // VIRTUAL or STORED: the engine stores it either way.
                if !self.word("stored") {
                    self.word("virtual");
                }
                continue;
            }
            if let Some(c) = self.check_clause()? {
                checks.push(c);
                continue;
            }
            if self.words(&["not", "null"]) {
                if said_null && nullable {
                    return Err(format!("column {name} says both NULL and NOT NULL"));
                }
                nullable = false;
                said_null = true;
            } else if self.word("null") {
                if said_null && !nullable {
                    return Err(format!("column {name} says both NULL and NOT NULL"));
                }
                said_null = true;
            } else if self.word("default") {
                if let Some(fsp) = self.now_word()? {
                    now = Some(fsp);
                    default = None;
                    continue;
                }
                now = None;
                let e = self.unary()?;
                default = Some(match e {
                    Expr::Lit(v) => v,
                    Expr::Neg(inner) => match *inner {
                        Expr::Lit(v) => crate::types::arith(crate::types::Arith::Sub, &Value::Int(0), &v)?,
                        _ => return Err(format!("the default for {name} must be a plain value")),
                    },
                    Expr::Func(f, a) if a.is_empty() && f == "json_array" => crate::json::Json::Arr(Vec::new()).value_of(),
                    Expr::Func(f, a) if a.is_empty() && f == "json_object" => crate::json::Json::Obj(Vec::new()).value_of(),
                    _ => return Err(format!("the default for {name} must be a plain value")),
                });
            } else if self.word("comment") {
                comment = Some(self.string()?);
            } else if self.word("auto_increment") {
                keys.auto_increment = true;
            } else if self.words(&["primary", "key"]) {
                keys.primary = true;
            } else if self.word("unique") {
                self.word("key");
                keys.unique = true;
            } else if self.word("key") {
                // KEY on a column is MySQL's PRIMARY KEY.
                keys.primary = true;
            } else if self.word("references") {
                keys.references = Some(self.references(None, vec![name.clone()])?);
            } else if self.words(&["on", "update"]) {
                match self.now_word()? {
                    Some(fsp) => on_update = Some(fsp),
                    None => return Err(format!("column {name}: ON UPDATE takes CURRENT_TIMESTAMP")),
                }
            } else if self.word("collate") || self.words(&["character", "set"]) || self.word("charset") {
                // Text is UTF-8 here, whatever is said.
                self.at += 1;
            } else if self.word("visible") || self.word("invisible") {
            } else if matches!(ty, Type::Text { .. } | Type::Enum(_)) && self.word("binary") {
                // Compared by its bytes, as all text is here.
            } else {
                break;
            }
        }
        if generated.is_some() && (default.is_some() || now.is_some()) {
            return Err(format!("column {name} is worked out: it can't have a DEFAULT too"));
        }
        if (now.is_some() || on_update.is_some()) && !matches!(ty, Type::Timestamp | Type::Date) {
            return Err(format!("column {name}: CURRENT_TIMESTAMP is for DATETIME, TIMESTAMP and DATE columns"));
        }
        Ok((ColDef { name, ty, nullable, default, comment, generated, checks, now, on_update }, keys))
    }

    /// `CURRENT_TIMESTAMP[(n)]`, `NOW([n])`, `LOCALTIMESTAMP`, `CURRENT_DATE`
    /// and the like, maybe in brackets, as a default: its digits of fraction.
    fn now_word(&mut self) -> Result<Option<u8>, String> {
        let save = self.at;
        let bracket = self.sym("(");
        let named = ["current_timestamp", "now", "localtimestamp", "localtime", "current_date", "curdate"].iter().any(|w| self.word(w));
        if !named {
            self.at = save;
            return Ok(None);
        }
        let mut fsp = 0;
        if self.sym("(") {
            if !self.sym(")") {
                fsp = self.number()?;
                self.expect_sym(")")?;
            }
        }
        if fsp > 6 {
            return Err("CURRENT_TIMESTAMP takes 0 to 6 digits of fraction".into());
        }
        if bracket {
            self.expect_sym(")")?;
        }
        Ok(Some(fsp as u8))
    }

    fn paren_numbers(&mut self) -> Result<Vec<u64>, String> {
        let mut v = Vec::new();
        if self.sym("(") {
            v.push(self.number()?);
            while self.sym(",") {
                v.push(self.number()?);
            }
            self.expect_sym(")")?;
        }
        Ok(v)
    }

    fn col_type(&mut self) -> Result<Type, String> {
        let w = match self.peek().cloned() {
            Some(Tok::Word(w)) => {
                self.at += 1;
                w
            }
            _ => return Err(format!("expected a column type but found {}", self.found())),
        };
        let bits = match w.as_str() {
            "tinyint" => Some(8),
            "smallint" => Some(16),
            "int" | "integer" => Some(32),
            "bigint" => Some(64),
            _ => None,
        };
        if let Some(bits) = bits {
            self.paren_numbers()?; // a display width changes nothing
            let unsigned = self.word("unsigned");
            self.word("signed");
            return Ok(Type::Int { bits, unsigned });
        }
        Ok(match w.as_str() {
            "decimal" | "numeric" | "dec" => {
                let n = self.paren_numbers()?;
                let (p, s) = match n.as_slice() {
                    [] => (10, 0),
                    [p] => (*p, 0),
                    [p, s] => (*p, *s),
                    _ => return Err("DECIMAL takes at most two numbers".into()),
                };
                if p == 0 || p > MAX_PRECISION as u64 || s > p {
                    return Err(format!("DECIMAL({p},{s}) isn't allowed: 1 to {MAX_PRECISION} digits, and no more after the point than in all"));
                }
                Type::Decimal { p: p as u8, s: s as u8 }
            }
            "double" | "float" | "real" => {
                self.word("precision");
                if !self.paren_numbers()?.is_empty() {
                    return Err("FLOAT and DOUBLE take no size here".into());
                }
                Type::Double
            }
            "bool" | "boolean" => Type::Bool,
            "varchar" | "char" | "character" => {
                self.word("varying");
                let n = self.paren_numbers()?;
                match n.as_slice() {
                    [n] if *n >= 1 && *n <= u32::MAX as u64 => Type::Text { max: Some(*n as u32) },
                    [] if w == "char" || w == "character" => Type::Text { max: Some(1) },
                    _ => return Err(format!("{} needs a length of at least 1", w.to_uppercase())),
                }
            }
            "text" | "tinytext" | "mediumtext" | "longtext" => Type::Text { max: None },
            "json" => Type::Json,
            "enum" => {
                self.expect_sym("(")?;
                let mut l: Vec<String> = Vec::new();
                loop {
                    let v = self.string()?;
                    if l.iter().any(|x| x.to_lowercase() == v.to_lowercase()) {
                        return Err(format!("ENUM names '{v}' twice"));
                    }
                    l.push(v);
                    if !self.sym(",") {
                        break;
                    }
                }
                self.expect_sym(")")?;
                Type::Enum(l)
            }
            "date" => Type::Date,
            "datetime" | "timestamp" => {
                let n = self.paren_numbers()?;
                if n.iter().any(|x| *x > 6) {
                    return Err("timestamps keep at most 6 digits of fraction".into());
                }
                Type::Timestamp
            }
            other => return Err(format!("'{other}' isn't a column type this engine has yet")),
        })
    }

    /// A type as CAST names it.
    fn cast_type(&mut self) -> Result<Type, String> {
        if self.word("signed") {
            self.word("integer");
            self.word("int");
            return Ok(Type::Int { bits: 64, unsigned: false });
        }
        if self.word("unsigned") {
            self.word("integer");
            self.word("int");
            return Ok(Type::Int { bits: 64, unsigned: true });
        }
        if self.peek_word("char") && !matches!(self.toks.get(self.at + 1), Some(Tok::Sym("("))) {
            self.at += 1;
            return Ok(Type::Text { max: None });
        }
        self.col_type()
    }

    // ---- Queries ---------------------------------------------------------------

    fn query(&mut self) -> Result<Query, String> {
        let mut body = self.set_term()?;
        while self.word("union") {
            let all = self.word("all");
            if !all {
                self.word("distinct");
            }
            let right = self.set_term()?;
            body = SetExpr::Union { left: Box::new(body), right: Box::new(right), all };
        }
        let mut order = Vec::new();
        if self.words(&["order", "by"]) {
            loop {
                let e = self.expr()?;
                let desc = if self.word("desc") {
                    true
                } else {
                    self.word("asc");
                    false
                };
                order.push((e, desc));
                if !self.sym(",") {
                    break;
                }
            }
        }
        let (mut limit, mut offset, mut limit_params) = (None, 0, (None, None));
        if self.word("limit") {
            let (a, pa) = self.count()?;
            if self.sym(",") {
                (offset, limit_params.1) = (a, pa);
                let (b, pb) = self.count()?;
                (limit, limit_params.0) = (Some(b), pb);
            } else {
                (limit, limit_params.0) = (Some(a), pa);
                if self.word("offset") {
                    (offset, limit_params.1) = self.count()?;
                }
            }
        }
        Ok(Query { body, order, limit, offset, limit_params })
    }

    /// One SELECT, or a whole query in brackets.
    fn set_term(&mut self) -> Result<SetExpr, String> {
        if self.sym("(") {
            let q = self.query()?;
            self.expect_sym(")")?;
            // A bracketed query with its own ORDER BY or LIMIT stays a query of its own.
            return Ok(if q.order.is_empty() && q.limit.is_none() && q.offset == 0 {
                q.body
            } else {
                SetExpr::Select(Box::new(Select {
                    distinct: false,
                    items: vec![SelItem::Star(None)],
                    from: Some(From::Sub { query: Box::new(q), alias: "_".into(), lateral: false }),
                    filter: None,
                    group: Vec::new(),
                    having: None,
                }))
            });
        }
        self.expect_word("select")?;
        Ok(SetExpr::Select(Box::new(self.select()?)))
    }

    fn select(&mut self) -> Result<Select, String> {
        let distinct = self.word("distinct");
        if !distinct {
            self.word("all");
        }
        let mut items = Vec::new();
        loop {
            if self.sym("*") {
                items.push(SelItem::Star(None));
            } else if matches!((self.peek(), self.toks.get(self.at + 1), self.toks.get(self.at + 2)), (Some(Tok::Word(_) | Tok::Quoted(_)), Some(Tok::Sym(".")), Some(Tok::Sym("*")))) {
                let t = self.name()?;
                self.at += 2;
                items.push(SelItem::Star(Some(t)));
            } else {
                let t0 = self.at;
                let e = self.expr()?;
                // The header MySQL shows: the alias as written, else a
                // column's name as written, else the expression's text.
                let mut written = if matches!(e, Expr::Col(..)) { self.raw_name(self.at - 1) } else { self.text(t0, self.at) };
                let a0 = self.at;
                let alias = if self.word("as") {
                    Some(self.name().or_else(|_| self.string())?)
                } else {
                    match self.peek() {
                        Some(Tok::Quoted(_)) => Some(self.name()?),
                        Some(Tok::Str(_)) => Some(self.string()?),
                        Some(Tok::Word(w)) if !RESERVED.contains(&w.as_str()) => Some(self.name()?),
                        _ => None,
                    }
                };
                if let Some(a) = &alias {
                    written = if matches!(self.toks[self.at - 1], Tok::Str(_)) || self.at == a0 { a.clone() } else { self.raw_name(self.at - 1) };
                }
                // A text by itself is headed by what it says, as in MySQL: SELECT 'ok' gives a column ok.
                if let (None, Expr::Lit(Value::Text(t))) = (&alias, &e) {
                    written = t.clone();
                }
                items.push(SelItem::Expr(e, alias, written));
            }
            if !self.sym(",") {
                break;
            }
        }
        let from = if self.word("from") { Some(self.from_list()?) } else { None };
        let filter = if self.word("where") { Some(self.expr()?) } else { None };
        let mut group = Vec::new();
        if self.words(&["group", "by"]) {
            loop {
                group.push(self.expr()?);
                if !self.sym(",") {
                    break;
                }
            }
        }
        let having = if self.word("having") { Some(self.expr()?) } else { None };
        Ok(Select { distinct, items, from, filter, group, having })
    }

    fn from_list(&mut self) -> Result<From, String> {
        let mut left = self.joined()?;
        while self.sym(",") {
            let right = self.joined()?;
            left = From::Join { kind: JoinKind::Cross, left: Box::new(left), right: Box::new(right), on: None };
        }
        Ok(left)
    }

    fn joined(&mut self) -> Result<From, String> {
        let mut left = self.table_ref()?;
        loop {
            let kind = if self.word("join") || self.words(&["inner", "join"]) {
                JoinKind::Inner
            } else if self.words(&["left", "join"]) || self.words(&["left", "outer", "join"]) {
                JoinKind::Left
            } else if self.words(&["cross", "join"]) {
                JoinKind::Cross
            } else if self.peek_word("right") {
                return Err("RIGHT JOIN isn't here: swap the two tables and use LEFT JOIN".into());
            } else if self.peek_word("full") || self.peek_word("natural") {
                return Err(format!("{} joins aren't here yet", self.found()));
            } else {
                return Ok(left);
            };
            let right = self.table_ref()?;
            let on = if kind != JoinKind::Cross && self.word("on") {
                Some(self.expr()?)
            } else if kind != JoinKind::Cross && self.word("using") {
                // USING (a, b): the same names on both sides.
                let cols = self.paren_names()?;
                let (l, r) = (from_name(&left), from_name(&right));
                let (Some(l), Some(r)) = (l, r) else { return Err("USING needs a named table on each side".into()) };
                let mut e: Option<Expr> = None;
                for c in cols {
                    let eq = Expr::Cmp("=", Box::new(Expr::Col(Some(l.clone()), c.clone())), Box::new(Expr::Col(Some(r.clone()), c)));
                    e = Some(match e {
                        None => eq,
                        Some(p) => Expr::And(Box::new(p), Box::new(eq)),
                    });
                }
                e
            } else if kind == JoinKind::Left {
                return Err("LEFT JOIN needs ON".into());
            } else {
                None
            };
            // JOIN with no ON pairs every row with every row, as in MySQL.
            let kind = if on.is_none() && kind == JoinKind::Inner { JoinKind::Cross } else { kind };
            left = From::Join { kind, left: Box::new(left), right: Box::new(right), on };
        }
    }

    fn table_ref(&mut self) -> Result<From, String> {
        let lateral = self.word("lateral");
        if lateral && !matches!(self.peek(), Some(Tok::Sym("("))) {
            return Err(format!("LATERAL needs a query in brackets, LATERAL (SELECT ...) AS name, but found {}", self.found()));
        }
        if self.sym("(") {
            if lateral || self.looks_like_query() {
                let q = self.query()?;
                self.expect_sym(")")?;
                self.word("as");
                let alias = self.name().map_err(|_| "a query in FROM needs a name: (SELECT ...) AS name".to_string())?;
                return Ok(From::Sub { query: Box::new(q), alias, lateral });
            }
            let f = self.from_list()?;
            self.expect_sym(")")?;
            return Ok(f);
        }
        let name = self.name()?;
        let alias = if self.word("as") {
            Some(self.name()?)
        } else {
            match self.peek() {
                Some(Tok::Quoted(_)) => Some(self.name()?),
                Some(Tok::Word(w)) if !RESERVED.contains(&w.as_str()) && !["full", "natural", "right"].contains(&w.as_str()) => Some(self.name()?),
                _ => None,
            }
        };
        Ok(From::Table { name, alias })
    }

    // ---- Expressions -------------------------------------------------------------

    fn expr(&mut self) -> Result<Expr, String> {
        let mut e = self.and()?;
        while self.word("or") {
            e = Expr::Or(Box::new(e), Box::new(self.and()?));
        }
        Ok(e)
    }
    fn and(&mut self) -> Result<Expr, String> {
        let mut e = self.not()?;
        while self.word("and") {
            e = Expr::And(Box::new(e), Box::new(self.not()?));
        }
        Ok(e)
    }
    fn not(&mut self) -> Result<Expr, String> {
        if self.word("not") {
            if self.word("exists") {
                return Ok(Expr::Exists(Box::new(self.exists_query()?), true));
            }
            return Ok(Expr::Not(Box::new(self.not()?)));
        }
        self.cmp()
    }
    fn paren_query(&mut self) -> Result<Query, String> {
        self.expect_sym("(")?;
        let q = self.query()?;
        self.expect_sym(")")?;
        Ok(q)
    }
    fn cmp(&mut self) -> Result<Expr, String> {
        let e = self.sum()?;
        for op in ["=", "<>", "<=", ">=", "<", ">"] {
            if self.sym(op) {
                let op: &'static str = match op {
                    "=" => "=",
                    "<>" => "<>",
                    "<=" => "<=",
                    ">=" => ">=",
                    "<" => "<",
                    _ => ">",
                };
                if self.peek_word("any") || self.peek_word("some") || self.peek_word("all") {
                    return Err("comparisons with ANY, SOME and ALL aren't here yet: use IN, EXISTS, MIN or MAX".into());
                }
                return Ok(Expr::Cmp(op, Box::new(e), Box::new(self.sum()?)));
            }
        }
        if self.word("is") {
            let neg = self.word("not");
            if self.word("true") || self.word("false") {
                return Err("IS TRUE and IS FALSE aren't here yet: compare with = true".into());
            }
            self.expect_word("null")?;
            return Ok(Expr::IsNull(Box::new(e), neg));
        }
        let neg = self.word("not");
        if self.word("in") {
            self.expect_sym("(")?;
            if self.peek_word("select") {
                let q = self.query()?;
                self.expect_sym(")")?;
                return Ok(Expr::InSub(Box::new(e), Box::new(q), neg));
            }
            let mut list = vec![self.expr()?];
            while self.sym(",") {
                list.push(self.expr()?);
            }
            self.expect_sym(")")?;
            return Ok(Expr::InList(Box::new(e), list, neg));
        }
        if self.word("between") {
            let lo = self.sum()?;
            self.expect_word("and")?;
            let hi = self.sum()?;
            return Ok(Expr::Between(Box::new(e), Box::new(lo), Box::new(hi), neg));
        }
        if self.word("like") {
            return Ok(Expr::Like(Box::new(e), Box::new(self.sum()?), neg));
        }
        if neg {
            return Err(format!("expected IN, BETWEEN or LIKE after NOT but found {}", self.found()));
        }
        Ok(e)
    }
    fn sum(&mut self) -> Result<Expr, String> {
        use crate::types::Arith;
        let mut e = self.product()?;
        loop {
            let op = if self.sym("+") {
                Arith::Add
            } else if self.sym("-") {
                Arith::Sub
            } else {
                return Ok(e);
            };
            if self.word("interval") {
                let (n, unit) = self.interval()?;
                let n = if op == Arith::Sub { Expr::Neg(Box::new(n)) } else { n };
                e = Expr::Func("date_add".into(), vec![e, n, Expr::Lit(Value::Text(unit))]);
                continue;
            }
            e = Expr::Arith(op, Box::new(e), Box::new(self.product()?));
        }
    }
    /// `INTERVAL n unit`, after the word INTERVAL.
    fn interval(&mut self) -> Result<(Expr, String), String> {
        let n = self.unary()?;
        let unit = match self.peek().cloned() {
            Some(Tok::Word(u)) if UNITS.contains(&u.as_str()) => {
                self.at += 1;
                u
            }
            _ => return Err(format!("expected a unit (DAY, MONTH, ...) after INTERVAL but found {}", self.found())),
        };
        Ok((n, unit))
    }
    fn product(&mut self) -> Result<Expr, String> {
        use crate::types::Arith;
        let mut e = self.unary()?;
        loop {
            let op = if self.sym("*") {
                Arith::Mul
            } else if self.sym("/") {
                Arith::Div
            } else if self.sym("%") || self.word("mod") {
                Arith::Rem
            } else if self.word("div") {
                e = Expr::Func("div".into(), vec![e, self.unary()?]);
                continue;
            } else {
                return Ok(e);
            };
            e = Expr::Arith(op, Box::new(e), Box::new(self.unary()?));
        }
    }
    fn unary(&mut self) -> Result<Expr, String> {
        if self.sym("-") {
            return Ok(Expr::Neg(Box::new(self.unary()?)));
        }
        if self.sym("+") {
            return self.unary();
        }
        let mut e = self.atom()?;
        loop {
            let text = self.sym("->>");
            if !text && !self.sym("->") {
                return Ok(e);
            }
            let path = Expr::Lit(Value::Text(self.string()?));
            e = Expr::Func("json_extract".into(), vec![e, path]);
            if text {
                e = Expr::Func("json_unquote".into(), vec![e]);
            }
        }
    }
    fn args(&mut self) -> Result<Vec<Expr>, String> {
        let mut v = Vec::new();
        if self.sym(")") {
            return Ok(v);
        }
        loop {
            v.push(self.expr()?);
            if !self.sym(",") {
                break;
            }
        }
        self.expect_sym(")")?;
        Ok(v)
    }
    fn atom(&mut self) -> Result<Expr, String> {
        let next_is_paren = self.toks.get(self.at + 1) == Some(&Tok::Sym("("));
        match self.peek().cloned() {
            Some(Tok::Num(n)) => {
                self.at += 1;
                Ok(Expr::Lit(number_literal(&n)?))
            }
            Some(Tok::Str(s)) => {
                self.at += 1;
                Ok(Expr::Lit(Value::Text(s)))
            }
            Some(Tok::Sym("?")) => {
                self.at += 1;
                self.params += 1;
                Ok(Expr::Param(self.params - 1))
            }
            Some(Tok::Sym("(")) => {
                // (SELECT ...) is a subquery; ((SELECT ...) < 7) is an expression holding one.
                if matches!(self.toks.get(self.at + 1), Some(Tok::Word(w)) if w == "select") {
                    return Ok(Expr::Sub(Box::new(self.paren_query()?)));
                }
                self.at += 1;
                let e = self.expr()?;
                self.expect_sym(")")?;
                Ok(e)
            }
            // @v := value: the variable takes the value, which is also the result.
            Some(Tok::Word(w)) if w.starts_with('@') && self.toks.get(self.at + 1) == Some(&Tok::Sym(":=")) => {
                self.at += 2;
                let e = self.expr()?;
                self.assigns = true;
                Ok(Expr::Func("_setvar".into(), vec![Expr::Lit(Value::Text(w)), e]))
            }
            Some(Tok::Word(w)) if w == "null" => {
                self.at += 1;
                Ok(Expr::Lit(Value::Null))
            }
            Some(Tok::Word(w)) if w == "true" || w == "false" => {
                self.at += 1;
                Ok(Expr::Lit(Value::Bool(w == "true")))
            }
            Some(Tok::Word(w)) if (w == "date" || w == "timestamp") && matches!(self.toks.get(self.at + 1), Some(Tok::Str(_))) => {
                self.at += 1;
                let s = self.string()?;
                let ty = if w == "date" { Type::Date } else { Type::Timestamp };
                Ok(Expr::Lit(crate::types::fit(&Value::Text(s), &ty)?))
            }
            Some(Tok::Word(w)) if w == "exists" => {
                self.at += 1;
                Ok(Expr::Exists(Box::new(self.exists_query()?), false))
            }
            Some(Tok::Word(w)) if w == "case" => {
                self.at += 1;
                let operand = if self.peek_word("when") { None } else { Some(Box::new(self.expr()?)) };
                let mut whens = Vec::new();
                while self.word("when") {
                    let c = self.expr()?;
                    self.expect_word("then")?;
                    whens.push((c, self.expr()?));
                }
                if whens.is_empty() {
                    return Err("CASE needs at least one WHEN".into());
                }
                let els = if self.word("else") { Some(Box::new(self.expr()?)) } else { None };
                self.expect_word("end")?;
                Ok(Expr::Case { operand, whens, els })
            }
            Some(Tok::Word(w)) if (w == "current_date" || w == "current_timestamp" || w == "localtimestamp" || w == "localtime") && !next_is_paren => {
                self.at += 1;
                Ok(Expr::Func(if w == "current_date" { "curdate".into() } else { "now".into() }, Vec::new()))
            }
            Some(Tok::Word(w)) if next_is_paren => {
                self.at += 2;
                let agg = match w.as_str() {
                    "count" => Some(AggF::Count),
                    "sum" => Some(AggF::Sum),
                    "avg" => Some(AggF::Avg),
                    "min" => Some(AggF::Min),
                    "max" => Some(AggF::Max),
                    "json_arrayagg" => Some(AggF::JsonArrayagg),
                    _ => None,
                };
                if let Some(f) = agg {
                    if f == AggF::Count && self.sym("*") {
                        self.expect_sym(")")?;
                        return Ok(Expr::Agg { f, arg: None, distinct: false });
                    }
                    let distinct = self.word("distinct");
                    if distinct && f == AggF::JsonArrayagg {
                        return Err("JSON_ARRAYAGG() doesn't take DISTINCT, as in MySQL".into());
                    }
                    if !distinct {
                        self.word("all");
                    }
                    let arg = self.expr()?;
                    if self.sym(",") {
                        return Err(format!("{}() takes one value", f.name()));
                    }
                    self.expect_sym(")")?;
                    if self.peek_word("over") {
                        return Err(format!("{}() OVER isn't here yet: the window functions here are ROW_NUMBER, RANK and DENSE_RANK", f.name()));
                    }
                    return Ok(Expr::Agg { f, arg: Some(Box::new(arg)), distinct });
                }
                match w.as_str() {
                    "json_objectagg" => {
                        let k = self.expr()?;
                        self.expect_sym(",")?;
                        let v = self.expr()?;
                        self.expect_sym(")")?;
                        Ok(Expr::Agg { f: AggF::JsonObjectagg, arg: Some(Box::new(Expr::Func("json_object".into(), vec![k, v]))), distinct: false })
                    }
                    "group_concat" => {
                        // GROUP_CONCAT([DISTINCT] v, ... [ORDER BY k [ASC|DESC], ...] [SEPARATOR 's'])
                        let distinct = self.word("distinct");
                        let mut vals = vec![self.expr()?];
                        while self.sym(",") {
                            vals.push(self.expr()?);
                        }
                        let mut keys = Vec::new();
                        if self.words(&["order", "by"]) {
                            loop {
                                let k = self.expr()?;
                                let desc = if self.word("desc") {
                                    true
                                } else {
                                    self.word("asc");
                                    false
                                };
                                keys.push((k, desc));
                                if !self.sym(",") {
                                    break;
                                }
                            }
                        }
                        let sep = if self.word("separator") { self.string()? } else { ",".to_string() };
                        self.expect_sym(")")?;
                        let v = if vals.len() == 1 { vals.pop().unwrap() } else { Expr::Func("concat".into(), vals) };
                        let mut args = vec![v, Expr::Lit(Value::Text(sep))];
                        for (k, d) in keys {
                            args.push(k);
                            args.push(Expr::Lit(Value::Bool(d)));
                        }
                        Ok(Expr::Agg { f: AggF::GroupConcat, arg: Some(Box::new(Expr::Func("_gc".into(), args))), distinct })
                    }
                    "timestampdiff" => {
                        let unit = match self.peek().cloned() {
                            Some(Tok::Word(u)) if UNITS.contains(&u.as_str()) || u == "week" => {
                                self.at += 1;
                                u
                            }
                            _ => return Err(format!("expected a unit in TIMESTAMPDIFF but found {}", self.found())),
                        };
                        self.expect_sym(",")?;
                        let a = self.expr()?;
                        self.expect_sym(",")?;
                        let b = self.expr()?;
                        self.expect_sym(")")?;
                        Ok(Expr::Func("timestampdiff".into(), vec![Expr::Lit(Value::Text(unit)), a, b]))
                    }
                    "cast" | "convert" => {
                        let x = self.expr()?;
                        if w == "cast" {
                            self.expect_word("as")?;
                        } else {
                            self.expect_sym(",")?;
                        }
                        let ty = self.cast_type()?;
                        self.expect_sym(")")?;
                        Ok(Expr::Cast(Box::new(x), ty))
                    }
                    "date_add" | "date_sub" | "adddate" | "subdate" => {
                        let d = self.expr()?;
                        self.expect_sym(",")?;
                        let (n, unit) = if self.word("interval") { self.interval()? } else { (self.expr()?, "day".to_string()) };
                        self.expect_sym(")")?;
                        let n = if w == "date_sub" || w == "subdate" { Expr::Neg(Box::new(n)) } else { n };
                        Ok(Expr::Func("date_add".into(), vec![d, n, Expr::Lit(Value::Text(unit))]))
                    }
                    "extract" => {
                        let unit = match self.peek().cloned() {
                            Some(Tok::Word(u)) if UNITS.contains(&u.as_str()) => {
                                self.at += 1;
                                u
                            }
                            _ => return Err(format!("expected a unit in EXTRACT but found {}", self.found())),
                        };
                        self.expect_word("from")?;
                        let x = self.expr()?;
                        self.expect_sym(")")?;
                        Ok(Expr::Func(unit, vec![x]))
                    }
                    "trim" => {
                        // TRIM([BOTH|LEADING|TRAILING] [chars FROM] s)
                        let side = if self.word("leading") {
                            "ltrim"
                        } else if self.word("trailing") {
                            "rtrim"
                        } else {
                            self.word("both");
                            "trim"
                        };
                        let first = self.expr()?;
                        let (chars, s) = if self.word("from") { (Some(first), self.expr()?) } else { (None, first) };
                        self.expect_sym(")")?;
                        let mut args = vec![s];
                        args.extend(chars);
                        Ok(Expr::Func(side.into(), args))
                    }
                    "substring" | "substr" if !matches!(self.toks.get(self.at + 1), Some(Tok::Sym(")"))) => {
                        let s = self.expr()?;
                        let mut args = vec![s];
                        if self.word("from") {
                            args.push(self.expr()?);
                            if self.word("for") {
                                args.push(self.expr()?);
                            }
                            self.expect_sym(")")?;
                        } else {
                            self.expect_sym(",")?;
                            args.extend(self.args()?);
                        }
                        Ok(Expr::Func("substring".into(), args))
                    }
                    "row_number" | "rank" | "dense_rank" => {
                        // f() OVER ([PARTITION BY e, ...] [ORDER BY k [ASC|DESC], ...]), as
                        // _window(f, number of partition values, values..., key, desc, ...)
                        self.expect_sym(")")?;
                        self.expect_word("over")?;
                        self.expect_sym("(")?;
                        let mut part = Vec::new();
                        if self.words(&["partition", "by"]) {
                            part.push(self.expr()?);
                            while self.sym(",") {
                                part.push(self.expr()?);
                            }
                        }
                        let mut keys = Vec::new();
                        if self.words(&["order", "by"]) {
                            loop {
                                let k = self.expr()?;
                                let desc = if self.word("desc") {
                                    true
                                } else {
                                    self.word("asc");
                                    false
                                };
                                keys.push(k);
                                keys.push(Expr::Lit(Value::Bool(desc)));
                                if !self.sym(",") {
                                    break;
                                }
                            }
                        }
                        if !matches!(self.peek(), Some(Tok::Sym(")"))) {
                            return Err(format!("window frames (ROWS, RANGE) aren't here yet: found {}", self.found()));
                        }
                        self.expect_sym(")")?;
                        let mut args = vec![Expr::Lit(Value::Text(w.clone())), Expr::Lit(Value::Int(part.len() as i64))];
                        args.extend(part);
                        args.extend(keys);
                        Ok(Expr::Func("_window".into(), args))
                    }
                    _ => {
                        let args = self.args()?;
                        if self.peek_word("over") {
                            return Err(format!("{}() OVER isn't here yet: the window functions here are ROW_NUMBER, RANK and DENSE_RANK", w.to_uppercase()));
                        }
                        Ok(Expr::Func(w, args))
                    }
                }
            }
            Some(Tok::Word(_) | Tok::Quoted(_)) => {
                let first = self.name()?;
                if self.sym(".") {
                    Ok(Expr::Col(Some(first), self.name_after_dot()?))
                } else {
                    Ok(Expr::Col(None, first))
                }
            }
            _ => Err(format!("expected a value but found {}", self.found())),
        }
    }
}

fn from_name(f: &From) -> Option<String> {
    match f {
        From::Table { name, alias } => Some(alias.clone().unwrap_or_else(|| name.clone())),
        From::Sub { alias, .. } => Some(alias.clone()),
        From::Join { right, .. } => from_name(right),
    }
}

fn number_literal(n: &str) -> Result<Value, String> {
    if n.contains(['e', 'E']) {
        let x: f64 = n.parse().map_err(|_| format!("{n} isn't a number"))?;
        return if x.is_finite() { Ok(Value::Double(x)) } else { Err(format!("{n} is too large")) };
    }
    match parse_decimal(n) {
        Some((v, 0)) => match i64::try_from(v) {
            Ok(i) => Ok(Value::Int(i)),
            Err(_) => Ok(Value::Dec { v, s: 0 }),
        },
        Some((v, s)) => Ok(Value::Dec { v, s }),
        None => Err(format!("{n} isn't a number this engine can hold exactly")),
    }
}

/// Take a closing FOR UPDATE, FOR SHARE or LOCK IN SHARE MODE off a SELECT,
/// and say whether there was one. The server holds the database for the rest
/// of the transaction from such a read, as from a write.
pub fn strip_locking(src: &str) -> (&str, bool) {
    let body = src.trim_end().trim_end_matches(';').trim_end();
    for tail in ["lock in share mode", "for update", "for share"] {
        let at = body.len().saturating_sub(tail.len());
        if at > 0 && body.as_bytes()[at..].eq_ignore_ascii_case(tail.as_bytes()) {
            let head = &body[..at];
            // Only as words of their own, and only on a SELECT.
            let select = head.trim_start().as_bytes().get(..6).is_some_and(|w| w.eq_ignore_ascii_case(b"select"));
            if select && head.ends_with(|c: char| c.is_ascii_whitespace() || c == ')') {
                return (head, true);
            }
        }
    }
    (src, false)
}

/// Read one statement that may hold `?` placeholders, and count them.
pub fn parse_prepared(src: &str) -> Result<(Stmt, usize), String> {
    let mut p = P::new(src)?;
    while p.sym(";") {}
    let s = p.stmt()?;
    while p.sym(";") {}
    if p.peek().is_some() {
        return Err(format!("unexpected {} after the statement: prepare one statement at a time", p.found()));
    }
    Ok((s, p.params))
}

/// Read one expression, as a worked-out column or CHECK stores it.
pub fn parse_expr(src: &str) -> Result<Expr, String> {
    let mut p = P::new(src)?;
    let e = p.expr()?;
    if p.peek().is_some() {
        return Err(format!("unexpected {} after the expression", p.found()));
    }
    if p.params > 0 {
        return Err("? can't stand in a column's definition".into());
    }
    Ok(e)
}

/// Read one or more statements separated by semicolons.
pub fn parse(src: &str) -> Result<Vec<Stmt>, String> {
    // DELIMITER lines, as the mysql client reads them around procedures:
    // between them a statement ends at the delimiter named, not at `;`.
    let is_delim = |l: &str| l.trim_start().get(..10).is_some_and(|w| w.eq_ignore_ascii_case("delimiter "));
    if src.lines().any(is_delim) {
        let (mut out, mut buf, mut delim) = (Vec::new(), String::new(), ";".to_string());
        let flush = |buf: &mut String, delim: &str, out: &mut Vec<Stmt>| -> Result<(), String> {
            if delim == ";" {
                out.extend(parse_plain(buf)?);
            } else {
                for piece in buf.split(delim) {
                    out.extend(parse_plain(piece)?);
                }
            }
            buf.clear();
            Ok(())
        };
        for line in src.lines() {
            if is_delim(line) {
                flush(&mut buf, &delim, &mut out)?;
                delim = line.trim_start()[10..].trim().to_string();
                if delim.is_empty() {
                    return Err("DELIMITER needs the text statements will end with".into());
                }
            } else {
                buf.push_str(line);
                buf.push('\n');
            }
        }
        flush(&mut buf, &delim, &mut out)?;
        return Ok(out);
    }
    parse_plain(src)
}

fn parse_plain(src: &str) -> Result<Vec<Stmt>, String> {
    parse_lexed(src, lex_spans(src)?)
}

/// `parse`, of a text without DELIMITER lines that `lex_spans` has been through.
pub fn parse_lexed(src: &str, lexed: (Vec<Tok>, Vec<(usize, usize)>)) -> Result<Vec<Stmt>, String> {
    let mut p = P::of(src, lexed);
    let mut out = Vec::new();
    while p.sym(";") {}
    while p.peek().is_some() {
        out.push(p.stmt()?);
        if p.params > 0 {
            return Err("? stands for a value only in a prepared statement".into());
        }
        if p.peek().is_some() && !p.sym(";") {
            return Err(format!("unexpected {} after the statement", p.found()));
        }
        while p.sym(";") {}
    }
    Ok(out)
}

// ---- Walking every expression -----------------------------------------------------

/// Change every expression in a query, inner queries included, with `f`,
/// which sees each expression before its parts.
pub fn map_query(q: &Query, f: &mut dyn FnMut(&Expr) -> Result<Option<Expr>, String>) -> Result<Query, String> {
    let (mut limit, mut offset, mut left) = (q.limit, q.offset, q.limit_params);
    let mut count = |p: &mut Option<usize>| -> Result<Option<u64>, String> {
        let Some(i) = *p else { return Ok(None) };
        let v = match f(&Expr::Param(i))? {
            Some(Expr::Lit(v)) => v,
            // Numbered anew: still to be given a value.
            Some(Expr::Param(k)) => {
                *p = Some(k);
                return Ok(None);
            }
            _ => return Ok(None),
        };
        *p = None;
        match crate::types::fit(&v, &Type::Int { bits: 64, unsigned: true }) {
            Ok(Value::Int(n)) => Ok(Some(n as u64)),
            _ => Err(format!("LIMIT and OFFSET take a whole number, not {}", crate::types::describe(&v))),
        }
    };
    if let Some(n) = count(&mut left.0)? {
        limit = Some(n);
    }
    if let Some(n) = count(&mut left.1)? {
        offset = n;
    }
    Ok(Query {
        body: map_set(&q.body, f)?,
        order: q.order.iter().map(|(e, d)| Ok((map_expr(e, f)?, *d))).collect::<Result<_, String>>()?,
        limit,
        offset,
        limit_params: left,
    })
}

fn map_set(s: &SetExpr, f: &mut dyn FnMut(&Expr) -> Result<Option<Expr>, String>) -> Result<SetExpr, String> {
    Ok(match s {
        SetExpr::Select(sel) => SetExpr::Select(Box::new(Select {
            distinct: sel.distinct,
            items: sel
                .items
                .iter()
                .map(|i| match i {
                    SelItem::Star(t) => Ok(SelItem::Star(t.clone())),
                    SelItem::Expr(e, a, w) => Ok(SelItem::Expr(map_expr(e, f)?, a.clone(), w.clone())),
                })
                .collect::<Result<_, String>>()?,
            from: sel.from.as_ref().map(|x| map_from(x, f)).transpose()?,
            filter: sel.filter.as_ref().map(|e| map_expr(e, f)).transpose()?,
            group: sel.group.iter().map(|e| map_expr(e, f)).collect::<Result<_, _>>()?,
            having: sel.having.as_ref().map(|e| map_expr(e, f)).transpose()?,
        })),
        SetExpr::Union { left, right, all } => SetExpr::Union { left: Box::new(map_set(left, f)?), right: Box::new(map_set(right, f)?), all: *all },
    })
}

fn map_from(x: &From, f: &mut dyn FnMut(&Expr) -> Result<Option<Expr>, String>) -> Result<From, String> {
    Ok(match x {
        From::Table { .. } => x.clone(),
        From::Sub { query, alias, lateral } => From::Sub { query: Box::new(map_query(query, f)?), alias: alias.clone(), lateral: *lateral },
        From::Join { kind, left, right, on } => From::Join {
            kind: *kind,
            left: Box::new(map_from(left, f)?),
            right: Box::new(map_from(right, f)?),
            on: on.as_ref().map(|e| map_expr(e, f)).transpose()?,
        },
    })
}

pub fn map_expr(x: &Expr, f: &mut dyn FnMut(&Expr) -> Result<Option<Expr>, String>) -> Result<Expr, String> {
    if let Some(done) = f(x)? {
        return Ok(done);
    }
    macro_rules! b {
        ($y:expr) => {
            map_expr($y, f).map(Box::new)
        };
    }
    Ok(match x {
        Expr::Lit(_) | Expr::Col(..) | Expr::Param(_) | Expr::Default => x.clone(),
        Expr::Neg(a) => Expr::Neg(b!(a)?),
        Expr::Not(a) => Expr::Not(b!(a)?),
        Expr::Arith(op, a, c) => Expr::Arith(*op, b!(a)?, b!(c)?),
        Expr::Cmp(op, a, c) => Expr::Cmp(op, b!(a)?, b!(c)?),
        Expr::And(a, c) => Expr::And(b!(a)?, b!(c)?),
        Expr::Or(a, c) => Expr::Or(b!(a)?, b!(c)?),
        Expr::IsNull(a, n) => Expr::IsNull(b!(a)?, *n),
        Expr::InList(a, l, n) => {
            let a = b!(a)?;
            Expr::InList(a, l.iter().map(|y| map_expr(y, f)).collect::<Result<_, _>>()?, *n)
        }
        Expr::Between(a, l, h, n) => Expr::Between(b!(a)?, b!(l)?, b!(h)?, *n),
        Expr::Like(a, p, n) => Expr::Like(b!(a)?, b!(p)?, *n),
        Expr::Func(name, args) => Expr::Func(name.clone(), args.iter().map(|y| map_expr(y, f)).collect::<Result<_, _>>()?),
        Expr::Agg { f: af, arg, distinct } => Expr::Agg { f: *af, arg: arg.as_ref().map(|y| b!(y)).transpose()?, distinct: *distinct },
        Expr::Case { operand, whens, els } => Expr::Case {
            operand: operand.as_ref().map(|y| b!(y)).transpose()?,
            whens: whens.iter().map(|(c, v)| Ok((map_expr(c, f)?, map_expr(v, f)?))).collect::<Result<_, String>>()?,
            els: els.as_ref().map(|y| b!(y)).transpose()?,
        },
        Expr::Cast(a, t) => Expr::Cast(b!(a)?, t.clone()),
        Expr::Sub(q) => Expr::Sub(Box::new(map_query(q, f)?)),
        Expr::InSub(a, q, n) => {
            let a = b!(a)?;
            Expr::InSub(a, Box::new(map_query(q, f)?), *n)
        }
        Expr::Exists(q, n) => Expr::Exists(Box::new(map_query(q, f)?), *n),
    })
}

/// Put values in place of a statement's `?`s.
pub fn bind(stmt: &Stmt, values: &[Value]) -> Result<Stmt, String> {
    map_stmt(stmt, &mut |e: &Expr| -> Result<Option<Expr>, String> {
        match e {
            Expr::Param(i) => Ok(Some(Expr::Lit(values.get(*i).cloned().ok_or_else(|| format!("no value for placeholder {}", i + 1))?))),
            _ => Ok(None),
        }
    })
}

/// Change every expression of a statement that reads or changes rows.
pub fn map_stmt(stmt: &Stmt, mut f: &mut dyn FnMut(&Expr) -> Result<Option<Expr>, String>) -> Result<Stmt, String> {
    let o = |x: &Option<Expr>, f: &mut dyn FnMut(&Expr) -> Result<Option<Expr>, String>| x.as_ref().map(|y| map_expr(y, f)).transpose();
    Ok(match stmt {
        Stmt::Insert { table, cols, source, on_dup, ignore } => Stmt::Insert {
            ignore: *ignore,
            table: table.clone(),
            cols: cols.clone(),
            on_dup: match on_dup {
                Some(sets) => Some(sets.iter().map(|(c, x)| Ok((c.clone(), map_expr(x, &mut f)?))).collect::<Result<_, String>>()?),
                None => None,
            },
            source: match source {
                InsertSource::Values(rows) => {
                    InsertSource::Values(rows.iter().map(|r| r.iter().map(|y| map_expr(y, &mut f)).collect::<Result<_, _>>()).collect::<Result<_, _>>()?)
                }
                InsertSource::Query(q) => InsertSource::Query(Box::new(map_query(q, &mut f)?)),
            },
        },
        Stmt::Select(q) => Stmt::Select(Box::new(map_query(q, &mut f)?)),
        Stmt::Explain(q, a) => Stmt::Explain(Box::new(map_query(q, &mut f)?), *a),
        Stmt::Update { target, from, sets, filter } => Stmt::Update {
            target: target.clone(),
            from: map_from(from, &mut f)?,
            sets: sets.iter().map(|(c, x)| Ok((c.clone(), map_expr(x, &mut f)?))).collect::<Result<_, String>>()?,
            filter: o(filter, &mut f)?,
        },
        Stmt::UpdateMany { from, groups, filter } => Stmt::UpdateMany {
            from: map_from(from, &mut f)?,
            groups: groups
                .iter()
                .map(|(t, l)| Ok((t.clone(), l.iter().map(|(c, x)| Ok((c.clone(), map_expr(x, &mut f)?))).collect::<Result<_, String>>()?)))
                .collect::<Result<_, String>>()?,
            filter: o(filter, &mut f)?,
        },
        Stmt::Delete { target, from, filter } => Stmt::Delete { target: target.clone(), from: map_from(from, &mut f)?, filter: o(filter, &mut f)? },
        Stmt::Call { name, args } => Stmt::Call { name: name.clone(), args: args.iter().map(|a| map_expr(a, &mut f)).collect::<Result<_, _>>()? },
        Stmt::SetVars(sets) => Stmt::SetVars(sets.iter().map(|(n, x)| Ok((n.clone(), map_expr(x, &mut f)?))).collect::<Result<_, String>>()?),
        other => other.clone(),
    })
}

/// Every table a FROM reads, inner queries (in ON or in FROM) included.
pub fn from_reads(f: &From, out: &mut Vec<String>) {
    let q = Query {
        body: SetExpr::Select(Box::new(Select { distinct: false, items: Vec::new(), from: Some(f.clone()), filter: None, group: Vec::new(), having: None })),
        order: Vec::new(),
        limit: None,
        offset: 0,
        limit_params: (None, None),
    };
    query_tables(&q, out);
}

/// Every table a query reads, inner queries included.
pub fn query_tables(q: &Query, out: &mut Vec<String>) {
    fn from_tables(f: &From, out: &mut Vec<String>) {
        match f {
            From::Table { name, .. } => out.push(name.clone()),
            From::Sub { query, .. } => query_tables(query, out),
            From::Join { left, right, .. } => {
                from_tables(left, out);
                from_tables(right, out);
            }
        }
    }
    fn set_tables(s: &SetExpr, out: &mut Vec<String>) {
        match s {
            SetExpr::Select(sel) => {
                if let Some(f) = &sel.from {
                    from_tables(f, out);
                }
            }
            SetExpr::Union { left, right, .. } => {
                set_tables(left, out);
                set_tables(right, out);
            }
        }
    }
    set_tables(&q.body, out);
    let mut inner: Vec<Query> = Vec::new();
    let _ = map_query(q, &mut |e: &Expr| inner_query(e, &mut inner));
    for iq in inner {
        query_tables(&iq, out);
    }
    out.sort();
    out.dedup();
}

/// Every table read by queries inside an expression.
pub fn expr_tables(e: &Expr, out: &mut Vec<String>) {
    let mut inner: Vec<Query> = Vec::new();
    let _ = map_expr(e, &mut |x: &Expr| inner_query(x, &mut inner));
    for iq in inner {
        query_tables(&iq, out);
    }
    out.sort();
    out.dedup();
}

/// Note a query inside an expression, and don't walk into it.
fn inner_query(e: &Expr, inner: &mut Vec<Query>) -> Result<Option<Expr>, String> {
    match e {
        Expr::Sub(q) | Expr::Exists(q, _) | Expr::InSub(_, q, _) => {
            inner.push((**q).clone());
            if let Expr::InSub(a, _, _) = e {
                let _ = map_expr(a, &mut |x: &Expr| inner_query(x, inner));
            }
            Ok(Some(e.clone()))
        }
        _ => Ok(None),
    }
}

// ---- Statements of one shape ------------------------------------------------------

/// What statements that differ only in their numbers and quoted texts share:
/// the statement read once, each value a placeholder.
#[derive(Debug)]
pub struct Shape {
    /// Its own number, for whoever keeps something by shape.
    pub id: u64,
    pub stmt: Stmt,
    /// Whether a plan made for the shape may be kept and given each
    /// statement's values: a SELECT, UPDATE or DELETE whose values all stand
    /// where rows are chosen or a column is set, never where one would name,
    /// group or order a column.
    pub plannable: bool,
    /// Microseconds the last run of a statement of this shape took, as the
    /// server measured it: how long the next may take. The most until one ran.
    pub took: std::sync::atomic::AtomicU32,
    /// Set by the server once it has found that a statement of this shape is
    /// the engine's to answer, and none of the questions it answers itself.
    pub engines: std::sync::atomic::AtomicBool,
    /// The last SELECT of this shape took so long that it is better run
    /// beside the writes from the start (`Db::report`).
    pub long: std::sync::atomic::AtomicBool,
    /// How often in a row a statement of this shape could not run beside
    /// others (`Db::small`).
    pub not_small: std::sync::atomic::AtomicU32,
}

impl Shape {
    /// Whether to try a statement of this shape as a small write: not each
    /// time where the last eight were none, which is so for a whole table.
    pub fn worth_a_try(&self) -> bool {
        let n = self.not_small.load(std::sync::atomic::Ordering::Relaxed);
        n < 8 || {
            self.not_small.store(if n >= 72 { 8 } else { n + 1 }, std::sync::atomic::Ordering::Relaxed);
            n >= 72
        }
    }

    pub fn was_small(&self, yes: bool) {
        use std::sync::atomic::Ordering::Relaxed;
        let n = self.not_small.load(Relaxed);
        if yes && n > 0 {
            self.not_small.store(0, Relaxed);
        } else if !yes {
            self.not_small.store(n + 1, Relaxed);
        }
    }
}

/// One statement's shape and the values it came with.
#[derive(Clone, Debug)]
pub struct Fill {
    pub shape: std::sync::Arc<Shape>,
    pub values: Vec<Value>,
}

/// One statement as its shape and values, and as it reads with them in.
#[derive(Debug)]
pub struct Shaped {
    pub fill: Fill,
    pub stmt: Stmt,
}

/// A statement's text with each number and quoted text taken out, the kind
/// of each value written after it, and the values. None for anything but one
/// plain SELECT, INSERT, UPDATE or DELETE, and for texts with comments,
/// variables or placeholders: those are read the ordinary way.
fn shape_key(src: &str) -> Option<(String, Vec<Value>)> {
    let b = src.as_bytes();
    let head = src.trim_start();
    let word = head.bytes().take_while(|c| c.is_ascii_alphabetic()).count();
    if !["select", "insert", "update", "delete"].iter().any(|w| head[..word].eq_ignore_ascii_case(w)) {
        return None;
    }
    let mut key = String::with_capacity(src.len() + 16);
    let mut kinds = String::new();
    let mut values = Vec::new();
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        // A long INSERT is given up at once, not read to its end.
        if values.len() > SHAPE_VALUES {
            return None;
        }
        let c = b[i];
        let next = b.get(i + 1).copied();
        if matches!(c, b'#' | b'@' | b'?' | b':') || (c == b'-' && next == Some(b'-')) || (c == b'/' && next == Some(b'*')) {
            return None;
        }
        if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            let from = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80) {
                i += 1;
            }
            // A connection's own, as its variables are.
            if b[from..i].eq_ignore_ascii_case(b"last_insert_id") {
                return None;
            }
        } else if c.is_ascii_digit() || (c == b'.' && next.is_some_and(|d| d.is_ascii_digit())) {
            let end = num_end(b, i);
            if end < b.len() && (b[end].is_ascii_alphabetic() || b[end] == b'_') {
                return None;
            }
            let v = number_literal(&src[i..end]).ok()?;
            match &v {
                Value::Int(_) => kinds.push('i'),
                Value::Dec { s, .. } => kinds.push_str(&format!("d{s},")),
                _ => kinds.push('f'),
            }
            values.push(v);
            key.push_str(&src[copied..i]);
            key.push('?');
            (i, copied) = (end, end);
        } else if c == b'\'' || c == b'"' {
            let (s, end) = str_lit(b, i).ok()?;
            values.push(Value::Text(String::from_utf8(s).ok()?));
            kinds.push('s');
            key.push_str(&src[copied..i]);
            key.push('?');
            (i, copied) = (end, end);
        } else if c == b'`' {
            i += src[i + 1..].find('`')? + 2;
        } else {
            i += 1;
        }
    }
    if values.len() > SHAPE_VALUES {
        return None;
    }
    key.push_str(&src[copied..]);
    key.push('\0');
    key.push_str(&kinds);
    Some((key, values))
}

/// A statement with more values than this is read the ordinary way: an
/// INSERT of many rows has a shape of its own for every count of rows.
const SHAPE_VALUES: usize = 64;
/// How many shapes are remembered before all are forgotten.
const SHAPES_KEPT: usize = 4096;

type Shapes = std::sync::RwLock<std::collections::HashMap<String, Option<std::sync::Arc<Shape>>>>;

fn shapes() -> &'static Shapes {
    static SHAPES: std::sync::OnceLock<Shapes> = std::sync::OnceLock::new();
    SHAPES.get_or_init(Default::default)
}

/// How many shapes are remembered, with those found to have none. For checks.
#[doc(hidden)]
pub fn shapes_kept() -> usize {
    shapes().read().unwrap_or_else(|e| e.into_inner()).len()
}

/// Whether every value of a query stands where a plan made without it stays
/// the plan: not in the SELECT list, GROUP BY or ORDER BY, here or in a
/// query inside.
fn query_keeps(q: &Query) -> bool {
    query_keeps_as(q, false)
}

/// `query_keeps`, for the query of an EXISTS if `exists`: there a value by
/// itself in the SELECT list is never looked at.
fn query_keeps_as(q: &Query, exists: bool) -> bool {
    if let (true, SetExpr::Select(sel)) = (exists, &q.body) {
        if sel.items.iter().any(|i| matches!(i, SelItem::Expr(Expr::Param(_), None, _))) {
            let mut without = q.clone();
            if let SetExpr::Select(s) = &mut without.body {
                s.items.retain(|i| !matches!(i, SelItem::Expr(Expr::Param(_), None, _)));
            }
            return query_keeps(&without);
        }
    }
    fn set_keeps(s: &SetExpr) -> bool {
        match s {
            SetExpr::Select(sel) => {
                sel.items.iter().all(|i| !matches!(i, SelItem::Expr(e, ..) if has_param(e)))
                    && sel.group.iter().all(|e| !has_param(e))
                    && sel.from.as_ref().is_none_or(from_keeps)
                    && sel.filter.as_ref().is_none_or(expr_keeps)
                    && sel.having.as_ref().is_none_or(expr_keeps)
            }
            SetExpr::Union { left, right, .. } => set_keeps(left) && set_keeps(right),
        }
    }
    q.order.iter().all(|(e, _)| !has_param(e)) && set_keeps(&q.body)
}

fn from_keeps(f: &From) -> bool {
    match f {
        From::Table { .. } => true,
        From::Sub { query, .. } => query_keeps(query),
        From::Join { left, right, on, .. } => from_keeps(left) && from_keeps(right) && on.as_ref().is_none_or(expr_keeps),
    }
}

fn has_param(e: &Expr) -> bool {
    let mut found = false;
    let _ = map_expr(e, &mut |x| {
        found |= matches!(x, Expr::Param(_));
        Ok(None)
    });
    found
}

/// Every query inside an expression keeps, as `query_keeps` says, and no
/// value stands where the planner reads it: the digits of ROUND and
/// TRUNCATE settle the digits of the result, and two aggregates that come
/// out the same are worked out once.
fn expr_keeps(e: &Expr) -> bool {
    let mut ok = true;
    let _ = map_expr(e, &mut |x| {
        if let Expr::Sub(q) | Expr::InSub(_, q, _) | Expr::Exists(q, _) = x {
            ok &= query_keeps_as(q, matches!(x, Expr::Exists(..)));
        }
        match x {
            Expr::Func(f, args) if f == "round" || f == "truncate" => ok &= !args.get(1).is_some_and(has_param),
            Expr::Agg { .. } => ok &= !has_param(x),
            // An @variable assigned as it runs lives on its connection's thread:
            // without a shape, no other connection runs it (server/line.rs).
            Expr::Func(f, _) if f == "_setvar" || f == "_getvar" => ok = false,
            _ => {}
        }
        Ok(None)
    });
    ok
}

/// Whether a plan made for a statement with placeholders may be kept.
fn stmt_keeps(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Select(q) => query_keeps(q),
        Stmt::Update { from, sets, filter, .. } => from_keeps(from) && sets.iter().all(|(_, e)| expr_keeps(e)) && filter.as_ref().is_none_or(expr_keeps),
        Stmt::Delete { from, filter, .. } => from_keeps(from) && filter.as_ref().is_none_or(expr_keeps),
        _ => false,
    }
}

fn next_shape() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The kind of a value: what the planner takes a placeholder's type from
/// (`lit_type` in query.rs). Plans are shared only between values of one kind.
fn kind_of(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push('n'),
        Value::Int(_) => out.push('i'),
        Value::Dec { s, .. } => {
            out.push('d');
            out.push_str(&s.to_string());
            out.push(',');
        }
        Value::Double(_) => out.push('f'),
        Value::Bool(_) => out.push('b'),
        Value::Text(_) => out.push('s'),
        Value::Date(_) => out.push('D'),
        Value::Ts(_) => out.push('T'),
        Value::Json(_) => out.push('j'),
    }
}

/// The shapes of one statement that is read once and run with other values:
/// a procedure's, its variables the values, or a prepared one. A shape for
/// each set of kinds its values have come in, and None for a set whose plan
/// can't be kept. It is kept beside the statement and goes when that goes,
/// so it is no part of what the statement is: a copy starts with none.
#[derive(Default)]
pub struct OwnShapes(std::sync::Mutex<Vec<(String, Option<std::sync::Arc<Shape>>)>>);

/// The shapes of prepared statements, by their text and the kinds of their values.
fn prepared() -> &'static std::sync::RwLock<std::collections::HashMap<String, std::sync::Arc<Shape>>> {
    static PREPARED: std::sync::OnceLock<std::sync::RwLock<std::collections::HashMap<String, std::sync::Arc<Shape>>>> = std::sync::OnceLock::new();
    PREPARED.get_or_init(Default::default)
}

/// How many sets of kinds are remembered for one statement.
const OWN_SHAPES: usize = 16;

impl Clone for OwnShapes {
    fn clone(&self) -> OwnShapes {
        OwnShapes::default()
    }
}

impl PartialEq for OwnShapes {
    fn eq(&self, _: &OwnShapes) -> bool {
        true
    }
}

impl std::fmt::Debug for OwnShapes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnShapes")
    }
}

impl OwnShapes {
    /// The shape for these values, or None if its plan can't be kept.
    /// `names`: what each value was put in for, if that can differ from one
    /// run to the next. `full` is the statement with the values in, and
    /// `with_places` makes it with a placeholder for each, numbered as they
    /// stand in `values`.
    /// `text`, if it is all the statement depends on: other connections that
    /// prepared the same share its shape, and with it the plan.
    pub fn fill(&self, names: &[String], values: Vec<Value>, full: &Stmt, text: Option<&str>, with_places: impl FnOnce() -> Option<Stmt>) -> Option<Fill> {
        if !matches!(full, Stmt::Select(_) | Stmt::Update { .. } | Stmt::Delete { .. }) || values.len() > SHAPE_VALUES {
            return None;
        }
        let mut key = String::new();
        for (i, v) in values.iter().enumerate() {
            kind_of(v, &mut key);
            if let Some(n) = names.get(i) {
                key.push_str(n);
                key.push('\0');
            }
        }
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, s)) = all.iter().find(|(k, _)| *k == key) {
            return s.clone().map(|shape| Fill { shape, values });
        }
        // As in `make_shape`: with these values in, it must be the statement.
        // The same is asked of a shape another connection made.
        let shared = text.map(|t| format!("{t}\0{key}"));
        let theirs = shared.as_ref().and_then(|k| prepared().read().unwrap_or_else(|e| e.into_inner()).get(k).cloned());
        let theirs = theirs.filter(|s| bind(&s.stmt, &values).is_ok_and(|b| b == *full));
        let found = theirs.is_some();
        let shape = theirs.or_else(|| with_places()
            .filter(|s| stmt_keeps(s) && bind(s, &values).is_ok_and(|b| b == *full))
            .map(|stmt| std::sync::Arc::new(Shape { id: next_shape(), stmt, plannable: true, took: u32::MAX.into(), engines: false.into(), long: Default::default(), not_small: Default::default() })));
        if let (Some(k), Some(s), false) = (shared, &shape, found) {
            let mut p = prepared().write().unwrap_or_else(|e| e.into_inner());
            if p.len() >= SHAPES_KEPT {
                p.clear();
            }
            p.insert(k, std::sync::Arc::clone(s));
        }
        if all.len() >= OWN_SHAPES {
            all.clear();
        }
        all.push((key, shape.clone()));
        shape.map(|shape| Fill { shape, values })
    }
}

fn make_shape(src: &str, key: &str, values: &[Value]) -> Option<(Shape, Stmt)> {
    let mut stmts = parse(src).ok()?;
    if stmts.len() != 1 {
        return None;
    }
    let read = stmts.remove(0);
    let text = &key[..key.find('\0')?];
    let (stmt, n) = parse_prepared(text).ok()?;
    // The shape with these values in must be the statement as it reads: a
    // value the reader looks at (a column's place in ORDER BY, the text a
    // column is headed with) makes a shape that isn't kept.
    if n != values.len() || bind(&stmt, values).ok()? != read {
        return None;
    }
    if !matches!(stmt, Stmt::Select(_) | Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::UpdateMany { .. } | Stmt::Delete { .. }) {
        return None;
    }
    let plannable = stmt_keeps(&stmt);
    Some((Shape { id: next_shape(), stmt, plannable, took: u32::MAX.into(), engines: false.into(), long: Default::default(), not_small: Default::default() }, read))
}

/// Read one SELECT, INSERT, UPDATE or DELETE through its shape: the same
/// statement `parse` gives, read once for all the values it comes with. None
/// if it has no shape to keep; read it with `parse`.
pub fn shaped(src: &str) -> Option<Shaped> {
    let (key, values) = shape_key(src)?;
    let known = shapes().read().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
    if let Some(known) = known {
        let shape = known?;
        let stmt = bind(&shape.stmt, &values).ok()?;
        return Some(Shaped { fill: Fill { shape, values }, stmt });
    }
    let made = make_shape(src, &key, &values).map(|(s, read)| (std::sync::Arc::new(s), read));
    let mut all = shapes().write().unwrap_or_else(|e| e.into_inner());
    if all.len() >= SHAPES_KEPT {
        all.clear();
    }
    // Another connection may have made it since it was looked for: the first
    // one stays, as plans are kept by its number.
    let kept = all.entry(key).or_insert_with(|| made.as_ref().map(|(s, _)| std::sync::Arc::clone(s))).clone();
    drop(all);
    let (_, stmt) = made?;
    Some(Shaped { fill: Fill { shape: kept?, values }, stmt })
}
