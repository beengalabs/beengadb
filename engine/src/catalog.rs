//! Tables, and the bytes they and their rows are written as.

use crate::types::{Type, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: Type,
    pub nullable: bool,
    pub default: Option<Value>,
    pub comment: Option<String>,
    /// A worked-out column: the SQL of the expression the database fills
    /// it in from, on every write (`AS (...)`).
    pub generated: Option<String>,
    /// `DEFAULT CURRENT_TIMESTAMP(n)`: n digits of fraction.
    pub now: Option<u8>,
    /// `ON UPDATE CURRENT_TIMESTAMP(n)`.
    pub on_update: Option<u8>,
}

/// A CHECK on a table: on each row's own columns, or (`SUM(col) >= n` and
/// the like) on the total of a column under each owner.
#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub name: String,
    pub sql: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    pub name: String,
    /// Fixed for the life of the table; never reused after a drop.
    pub tag: u32,
    /// The table that owns this one's rows (`IN`).
    pub parent: Option<String>,
    /// Other tables each row points at (`ALSO`): a `<table>_id` column each.
    pub also: Vec<String>,
    pub columns: Vec<Column>,
    pub comment: Option<String>,
    pub checks: Vec<Check>,
    /// The owner link's column, if not `<parent>_id` (`IN users AS user_id`).
    pub owner_name: Option<String>,
    /// Each `ALSO` link's column, if not `<table>_id`: empty, or one for each.
    pub also_names: Vec<Option<String>>,
    /// Column names as they were declared, for those not all in lower case.
    /// Everything else here has names in lower case, which is how they match.
    pub shown: Vec<String>,
    /// Foreign keys that were given a name: (the name as written, its column).
    pub fks: Vec<(String, String)>,
    /// Foreign keys on ordinary columns: those that can't be `IN` or `ALSO`.
    pub keys: Vec<ForeignKey>,
    /// The columns in the order they were declared, where that isn't the
    /// order they are kept in: a foreign key declared last may be a link, and
    /// links are kept first. `id` is in it only if it wasn't declared first.
    pub order: Vec<String>,
    /// The name of the number the engine gives each row, where the app named
    /// its counting primary key something other than `id` (`gid BIGINT
    /// AUTO_INCREMENT PRIMARY KEY`). In lower case.
    pub id_name: Option<String>,
}

/// What deleting a row does to the rows whose foreign key names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnDelete {
    Restrict,
    Cascade,
    SetNull,
}

impl OnDelete {
    pub fn sql(&self) -> &'static str {
        match self {
            OnDelete::Restrict => "RESTRICT",
            OnDelete::Cascade => "CASCADE",
            OnDelete::SetNull => "SET NULL",
        }
    }
}

/// A foreign key on an ordinary column: its value is NULL or the id of a row
/// of `to`. The table may not be there yet (a dump makes tables in any order).
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignKey {
    pub col: String,
    pub to: String,
    /// The column of `to` it names: its id, or one with a unique index alone.
    pub to_col: String,
    pub on_delete: OnDelete,
    /// ON UPDATE CASCADE: when the value named changes, so does this one.
    /// Otherwise a value that is named can't change.
    pub follows: bool,
}

/// A foreign key: a link, or a key on an ordinary column.
pub struct Link {
    /// Its name, or the one MySQL would give it.
    pub name: String,
    pub col: String,
    pub to: String,
    pub to_col: String,
    pub kind: LinkKind,
    pub on_delete: OnDelete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
    /// `IN`: rows are stored with the owner's.
    Owner,
    Also,
    /// On an ordinary column.
    Key,
}

impl Table {
    /// Whether the app declared an `id` of its own (a UUID, say): an ordinary
    /// column, and the number the engine gives each row is out of sight.
    pub fn own_id(&self) -> bool {
        self.id_name.is_none() && self.columns.iter().any(|c| c.name == "id")
    }
    /// The name of the number the engine gives each row: `id`, the name the
    /// app gave its counting key, or `_row` where `id` is the app's own.
    pub fn row_name(&self) -> &str {
        match &self.id_name {
            Some(n) => n,
            None if self.own_id() => "_row",
            None => "id",
        }
    }
    /// A column's name as it was declared.
    pub fn show<'a>(&'a self, col: &'a str) -> &'a str {
        self.shown.iter().find(|w| w.to_lowercase() == col).map_or(col, |w| w)
    }
    /// The foreign keys: the owner's link, the other links, then the keys on
    /// ordinary columns.
    pub fn links(&self) -> Vec<Link> {
        let owner = self.parent.iter().map(|p| (self.owner_col().unwrap(), p, "id", LinkKind::Owner, OnDelete::Cascade));
        let also = self.also.iter().enumerate().map(|(i, a)| (self.also_col(i), a, "id", LinkKind::Also, OnDelete::Restrict));
        let keys = self.keys.iter().map(|k| (k.col.clone(), &k.to, k.to_col.as_str(), LinkKind::Key, k.on_delete));
        owner
            .chain(also)
            .chain(keys)
            .enumerate()
            .map(|(i, (col, to, to_col, kind, on_delete))| {
                let name = self.fks.iter().find(|(_, c)| *c == col).map_or_else(|| format!("{}_ibfk_{}", self.name, i + 1), |(n, _)| n.clone());
                Link { name, col, to: to.clone(), to_col: to_col.to_string(), kind, on_delete }
            })
            .collect()
    }
    /// The column holding the owner's id, if the table has an owner.
    pub fn owner_col(&self) -> Option<String> {
        self.parent.as_ref().map(|p| self.owner_name.clone().unwrap_or_else(|| format!("{p}_id")))
    }
    /// The column of the `i`th `ALSO` link.
    pub fn also_col(&self, i: usize) -> String {
        self.also_names.get(i).cloned().flatten().unwrap_or_else(|| format!("{}_id", self.also[i]))
    }
}

/// Where a row sits: its owners' (tag, id) from the top down, then its own.
/// Rows sorted by key keep each owner next to everything it owns.
/// Three levels lie in place: a deeper row's key is on the heap.
pub type Key = crate::short::Short<(u32, u64), 3>;

/// The stored part of a row: one value per `ALSO` link, then one per column.
pub type Row = Vec<Value>;

// ---- Bytes --------------------------------------------------------------------

pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub fn u32(&mut self, v: u32) {
        self.0.extend(v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.0.extend(v.to_le_bytes());
    }
    pub fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend(s.as_bytes());
    }
    pub fn opt_str(&mut self, s: &Option<String>) {
        match s {
            None => self.u8(0),
            Some(s) => {
                self.u8(1);
                self.str(s);
            }
        }
    }
    pub fn ty(&mut self, t: &Type) {
        match t {
            Type::Int { bits, unsigned } => {
                self.u8(0);
                self.u8(*bits);
                self.u8(*unsigned as u8);
            }
            Type::Decimal { p, s } => {
                self.u8(1);
                self.u8(*p);
                self.u8(*s);
            }
            Type::Double => self.u8(2),
            Type::Bool => self.u8(3),
            Type::Text { max } => {
                self.u8(4);
                self.u32(max.unwrap_or(0));
            }
            Type::Date => self.u8(5),
            Type::Timestamp => self.u8(6),
            Type::Json => self.u8(7),
            Type::Enum(l) => {
                self.u8(8);
                self.u32(l.len() as u32);
                for v in l {
                    self.str(v);
                }
            }
        }
    }
    pub fn value(&mut self, v: &Value) {
        match v {
            Value::Null => self.u8(0),
            Value::Int(n) => {
                self.u8(1);
                self.u64(*n as u64);
            }
            Value::Dec { v, s } => {
                self.u8(2);
                self.0.extend(v.to_le_bytes());
                self.u8(*s);
            }
            Value::Double(x) => {
                self.u8(3);
                self.u64(x.to_bits());
            }
            Value::Bool(b) => self.u8(if *b { 5 } else { 4 }),
            Value::Text(t) => {
                self.u8(6);
                self.str(t);
            }
            Value::Date(d) => {
                self.u8(7);
                self.u32(*d as u32);
            }
            Value::Ts(t) => {
                self.u8(8);
                self.u64(*t as u64);
            }
            Value::Json(t) => {
                self.u8(9);
                self.str(t);
            }
        }
    }
    pub fn key(&mut self, k: &Key) {
        self.u32(k.len() as u32);
        for (tag, id) in k {
            self.u32(*tag);
            self.u64(*id);
        }
    }
    pub fn table(&mut self, t: &Table) {
        self.str(&t.name);
        self.u32(t.tag);
        self.opt_str(&t.parent);
        self.u32(t.also.len() as u32);
        for a in &t.also {
            self.str(a);
        }
        self.u32(t.columns.len() as u32);
        for c in &t.columns {
            self.str(&c.name);
            self.ty(&c.ty);
            self.u8(c.nullable as u8);
            match &c.default {
                None => self.u8(0),
                Some(v) => {
                    self.u8(1);
                    self.value(v);
                }
            }
            self.opt_str(&c.comment);
            self.opt_str(&c.generated);
        }
        self.opt_str(&t.comment);
        self.u32(t.checks.len() as u32);
        for c in &t.checks {
            self.str(&c.name);
            self.str(&c.sql);
        }
        self.opt_str(&t.owner_name);
        self.u32(t.also_names.len() as u32);
        for n in &t.also_names {
            self.opt_str(n);
        }
        // Version 4: for each column, its time default and time on update (0: none; 1 + digits).
        for c in &t.columns {
            self.u8(c.now.map_or(0, |f| f + 1));
            self.u8(c.on_update.map_or(0, |f| f + 1));
        }
        // Version 5: names as declared, and foreign keys' names.
        self.u32(t.shown.len() as u32);
        for n in &t.shown {
            self.str(n);
        }
        self.u32(t.fks.len() as u32);
        for (n, c) in &t.fks {
            self.str(n);
            self.str(c);
        }
        // Version 6: foreign keys on ordinary columns, and the declared order.
        self.u32(t.keys.len() as u32);
        for k in &t.keys {
            self.str(&k.col);
            self.str(&k.to);
            self.u8(k.on_delete as u8);
            // Version 7: the column named, and whether it follows a change.
            self.str(&k.to_col);
            self.u8(k.follows as u8);
        }
        self.u32(t.order.len() as u32);
        for c in &t.order {
            self.str(c);
        }
        // Version 8: the counting key's name, if it isn't id.
        self.opt_str(&t.id_name);
    }
}

pub struct Reader<'a> {
    pub b: &'a [u8],
    pub at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Reader { b, at: 0 }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }
    pub fn done(&self) -> bool {
        self.at == self.b.len()
    }
    pub fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    pub fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    pub fn opt_str(&mut self) -> Option<Option<String>> {
        match self.u8()? {
            0 => Some(None),
            1 => Some(Some(self.str()?)),
            _ => None,
        }
    }
    pub fn ty(&mut self) -> Option<Type> {
        Some(match self.u8()? {
            0 => Type::Int { bits: self.u8().filter(|b| [8, 16, 32, 64].contains(b))?, unsigned: self.u8()? == 1 },
            1 => Type::Decimal { p: self.u8()?, s: self.u8()? },
            2 => Type::Double,
            3 => Type::Bool,
            4 => Type::Text { max: Some(self.u32()?).filter(|m| *m > 0) },
            5 => Type::Date,
            6 => Type::Timestamp,
            7 => Type::Json,
            8 => {
                let n = self.u32()?;
                Type::Enum((0..n).map(|_| self.str()).collect::<Option<_>>()?)
            }
            _ => return None,
        })
    }
    pub fn value(&mut self) -> Option<Value> {
        Some(match self.u8()? {
            0 => Value::Null,
            1 => Value::Int(self.u64()? as i64),
            2 => Value::Dec { v: i128::from_le_bytes(self.take(16)?.try_into().ok()?), s: self.u8()? },
            3 => Value::Double(f64::from_bits(self.u64()?)),
            4 => Value::Bool(false),
            5 => Value::Bool(true),
            6 => Value::Text(self.str()?),
            7 => Value::Date(self.u32()? as i32),
            8 => Value::Ts(self.u64()? as i64),
            9 => Value::Json(self.str()?),
            _ => return None,
        })
    }
    pub fn key(&mut self) -> Option<Key> {
        let n = self.u32()? as usize;
        if n == 0 || n > 64 {
            return None;
        }
        (0..n).map(|_| Some((self.u32()?, self.u64()?))).collect()
    }
    /// A table as `Writer::table` writes it. `ver` 1: as the first versions wrote
    /// it, with no worked-out columns or checks; 2: with no link names; 3:
    /// with no time defaults; 4: with no declared names or foreign keys' names;
    /// 5: with no foreign keys on ordinary columns and no declared order;
    /// 6: with every foreign key to an id.
    pub fn table(&mut self, ver: u8) -> Option<Table> {
        let v1 = ver == 1;
        let name = self.str()?;
        let tag = self.u32()?;
        let parent = self.opt_str()?;
        let n = self.u32()? as usize;
        let also = (0..n).map(|_| self.str()).collect::<Option<Vec<_>>>()?;
        let n = self.u32()? as usize;
        let mut columns = Vec::new();
        for _ in 0..n {
            let name = self.str()?;
            let ty = self.ty()?;
            let nullable = self.u8()? == 1;
            let default = match self.u8()? {
                0 => None,
                1 => Some(self.value()?),
                _ => return None,
            };
            let comment = self.opt_str()?;
            let generated = if v1 { None } else { self.opt_str()? };
            columns.push(Column { name, ty, nullable, default, comment, generated, now: None, on_update: None });
        }
        let comment = self.opt_str()?;
        let mut checks = Vec::new();
        if !v1 {
            let n = self.u32()? as usize;
            for _ in 0..n.min(1 << 16) {
                checks.push(Check { name: self.str()?, sql: self.str()? });
            }
        }
        let (mut owner_name, mut also_names) = (None, Vec::new());
        if ver >= 3 {
            owner_name = self.opt_str()?;
            let n = self.u32()? as usize;
            if n != 0 && n != also.len() {
                return None;
            }
            for _ in 0..n {
                also_names.push(self.opt_str()?);
            }
        }
        if ver >= 4 {
            let time = |b: u8| if b == 0 { Ok(None) } else if b <= 7 { Ok(Some(b - 1)) } else { Err(()) };
            for c in columns.iter_mut() {
                c.now = time(self.u8()?).ok()?;
                c.on_update = time(self.u8()?).ok()?;
            }
        }
        let (mut shown, mut fks) = (Vec::new(), Vec::new());
        if ver >= 5 {
            for _ in 0..self.u32()? {
                shown.push(self.str()?);
            }
            for _ in 0..self.u32()? {
                fks.push((self.str()?, self.str()?));
            }
        }
        let (mut keys, mut order) = (Vec::new(), Vec::new());
        if ver >= 6 {
            for _ in 0..self.u32()? {
                let (col, to) = (self.str()?, self.str()?);
                let on_delete = match self.u8()? {
                    0 => OnDelete::Restrict,
                    1 => OnDelete::Cascade,
                    2 => OnDelete::SetNull,
                    _ => return None,
                };
                let (to_col, follows) = if ver >= 7 { (self.str()?, self.u8()? == 1) } else { ("id".to_string(), false) };
                keys.push(ForeignKey { col, to, to_col, on_delete, follows });
            }
            for _ in 0..self.u32()? {
                order.push(self.str()?);
            }
        }
        let id_name = if ver >= 8 { self.opt_str()? } else { None };
        Some(Table { name, tag, parent, also, columns, comment, checks, owner_name, also_names, shown, fks, keys, order, id_name })
    }
}
