//! BeengaDB engine.
//!
//! Ordinary tables and SQL, with each row stored next to the row that owns it.

pub mod alloc;
pub mod bulk;
pub mod catalog;
pub mod db;
pub mod json;
pub mod log;
pub mod parts;
pub mod follow;
pub mod backup;
pub mod base;
pub mod port;
pub mod proc;
pub mod query;
#[cfg(feature = "crypto")]
pub mod sealed;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "crypto")]
pub mod signed;
pub mod sha256;
pub mod short;
pub mod sql;
pub mod store;
pub mod pages;
pub mod latch;
pub mod turns;
pub mod types;

pub use db::{Db, Error, Output};
pub use log::{Flush, Mem, Medium};
pub use types::{Type, Value};
