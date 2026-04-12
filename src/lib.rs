//! # floz
//!
//! A lightweight, typesafe Rust ORM that unifies DAO (Active Record) and
//! DSL (Query Builder) APIs from a single `schema!` definition.
//!
//! ```ignore
//! use floz::prelude::*;
//!
//! floz::schema! {
//!     model User("users") {
//!         id:   integer("id").auto_increment().primary(),
//!         name: varchar("name", 100),
//!         age:  short("age"),
//!     }
//! }
//! ```

// Allow the proc macro codegen to reference `floz::` paths regardless of
// how consumers alias this crate (e.g. `floz-orm` vs `floz`).
extern crate self as floz;



// Re-export the #[model] attribute macro
pub use floz_macros::model;

// Core modules
pub mod types;
mod value;
mod error;
mod column;
mod expr;
mod query;
mod db;
mod paginate;
mod hooks;

// Public API
pub use value::Value;
pub use error::FlozError;
pub use column::{Column, AnyColumn};
pub use expr::{Expr, OrderExpr, OrderDirection};
pub use db::{Db, Tx, Executor, FlozRowBound};
pub use query::select::SelectQuery;
pub use query::insert::{InsertQuery, InsertManyQuery};
pub use query::update::UpdateQuery;
pub use query::delete::DeleteQuery;
pub use paginate::{Paginated, PaginateQuery};
pub use hooks::FlozHooks;

// Re-export sqlx — the floz crate accesses SQL primitives through floz_orm,
// keeping sqlx as a single-owner dependency.
pub use sqlx;

pub mod prelude;
pub mod migration;
