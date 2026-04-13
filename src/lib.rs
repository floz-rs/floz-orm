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
mod column;
mod db;
mod error;
mod expr;
mod hooks;
mod paginate;
mod query;
pub mod types;
mod value;

// Public API
pub use column::{AnyColumn, Column};
pub use db::{Db, Executor, FlozRowBound, Tx};
pub use error::FlozError;
pub use expr::{Expr, OrderDirection, OrderExpr};
pub use hooks::FlozHooks;
pub use paginate::{PaginateQuery, Paginated};
pub use query::delete::DeleteQuery;
pub use query::insert::{InsertManyQuery, InsertQuery};
pub use query::select::SelectQuery;
pub use query::update::UpdateQuery;
pub use value::Value;

// Re-export sqlx — the floz crate accesses SQL primitives through floz_orm,
// keeping sqlx as a single-owner dependency.
pub use sqlx;

pub mod migration;
pub mod prelude;
