//! Database connection, transaction management, and the Executor trait.
//!
//! Supports both PostgreSQL and SQLite backends via feature flags.
//! Both can be enabled simultaneously; the backend is selected at
//! runtime based on the `DATABASE_URL` scheme.
//!
//! ```ignore
//! use floz::prelude::*;
//!
//! // Postgres
//! let db = Db::connect("postgres://user:pass@localhost/mydb").await?;
//!
//! // SQLite (file or in-memory)
//! let db = Db::connect("sqlite::memory:").await?;
//! let db = Db::connect("sqlite://path/to/db.sqlite").await?;
//!
//! // Usage is identical regardless of backend:
//! let result = db.execute_raw("SELECT 1", vec![]).await?;
//! ```

#[cfg(feature = "postgres")]
use sqlx::postgres::{PgPool, PgPoolOptions, PgRow};
#[cfg(feature = "sqlite")]
use sqlx::sqlite::{SqlitePool, SqlitePoolOptions, SqliteRow};

use tokio::sync::Mutex;

use crate::error::FlozError;
use crate::value::Value;

// ═══════════════════════════════════════════════════════════════
// FlozRowBound — cfg-gated trait alias for sqlx::FromRow bounds
// ═══════════════════════════════════════════════════════════════

/// Marker trait that ensures a type can be deserialized from the enabled
/// database row type(s). This is blanket-implemented for all types that
/// satisfy the required `sqlx::FromRow` bounds.
///
/// `#[derive(sqlx::FromRow)]` generates a generic impl that covers all
/// row types, so any schema! model automatically satisfies this.
#[cfg(all(feature = "postgres", not(feature = "sqlite")))]
pub trait FlozRowBound: for<'r> sqlx::FromRow<'r, PgRow> {}
#[cfg(all(feature = "postgres", not(feature = "sqlite")))]
impl<T> FlozRowBound for T where T: for<'r> sqlx::FromRow<'r, PgRow> {}

#[cfg(all(feature = "sqlite", not(feature = "postgres")))]
pub trait FlozRowBound: for<'r> sqlx::FromRow<'r, SqliteRow> {}
#[cfg(all(feature = "sqlite", not(feature = "postgres")))]
impl<T> FlozRowBound for T where T: for<'r> sqlx::FromRow<'r, SqliteRow> {}

#[cfg(all(feature = "postgres", feature = "sqlite"))]
pub trait FlozRowBound: for<'r> sqlx::FromRow<'r, PgRow> + for<'r> sqlx::FromRow<'r, SqliteRow> {}
#[cfg(all(feature = "postgres", feature = "sqlite"))]
impl<T> FlozRowBound for T
where
    T: for<'r> sqlx::FromRow<'r, PgRow> + for<'r> sqlx::FromRow<'r, SqliteRow>,
{}

// Fallback when no database feature is enabled — everything satisfies it
#[cfg(not(any(feature = "postgres", feature = "sqlite")))]
pub trait FlozRowBound {}
#[cfg(not(any(feature = "postgres", feature = "sqlite")))]
impl<T> FlozRowBound for T {}

// ═══════════════════════════════════════════════════════════════
// Db — Connection Pool Wrapper (polymorphic)
// ═══════════════════════════════════════════════════════════════

/// The inner pool enum — one variant per enabled backend.
#[derive(Debug, Clone)]
enum DbInner {
    #[cfg(feature = "postgres")]
    Postgres(PgPool),
    #[cfg(feature = "sqlite")]
    Sqlite(SqlitePool),
}

/// A database connection pool that auto-selects the backend based on
/// the connection URL scheme.
///
/// `Db` is cheap to clone (internally reference-counted) and safe to share
/// across tokio tasks.
#[derive(Debug, Clone)]
pub struct Db {
    inner: DbInner,
}

impl Db {
    /// Connect to a database, auto-detecting the backend from the URL scheme.
    ///
    /// - `postgres://...` or `postgresql://...` → PostgreSQL
    /// - `sqlite://...` or `sqlite::memory:` → SQLite
    ///
    /// ```ignore
    /// let db = Db::connect("postgres://user:pass@localhost/mydb").await?;
    /// let db = Db::connect("sqlite::memory:").await?;
    /// ```
    pub async fn connect(url: &str) -> Result<Self, FlozError> {
        #[cfg(feature = "sqlite")]
        if url.starts_with("sqlite:") {
            let pool = SqlitePoolOptions::new()
                .max_connections(5)
                .connect(url)
                .await?;
            return Ok(Self {
                inner: DbInner::Sqlite(pool),
            });
        }

        #[cfg(feature = "postgres")]
        if url.starts_with("postgres:") || url.starts_with("postgresql:") {
            let pool = PgPoolOptions::new()
                .max_connections(10)
                .connect(url)
                .await?;
            return Ok(Self {
                inner: DbInner::Postgres(pool),
            });
        }

        Err(FlozError::Database(sqlx::Error::Configuration(
            format!(
                "Unsupported database URL scheme: {}. Enable the `postgres` or `sqlite` feature.",
                url
            )
            .into(),
        )))
    }

    /// Connect using an environment variable, falling back to a default URL.
    ///
    /// ```ignore
    /// let db = Db::connect_env("DATABASE_URL", "sqlite::memory:").await?;
    /// ```
    pub async fn connect_env(env_var: &str, default_url: &str) -> Result<Self, FlozError> {
        let url = std::env::var(env_var).unwrap_or_else(|_| default_url.to_string());
        Self::connect(&url).await
    }

    /// Wrap an existing PostgreSQL pool.
    #[cfg(feature = "postgres")]
    pub fn from_pg_pool(pool: PgPool) -> Self {
        Self {
            inner: DbInner::Postgres(pool),
        }
    }

    /// Wrap an existing SQLite pool.
    #[cfg(feature = "sqlite")]
    pub fn from_sqlite_pool(pool: SqlitePool) -> Self {
        Self {
            inner: DbInner::Sqlite(pool),
        }
    }

    /// Begin a new transaction.
    pub async fn begin(&self) -> Result<Tx, FlozError> {
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            DbInner::Postgres(pool) => {
                let mut conn = pool.acquire().await?;
                sqlx::query("BEGIN").execute(&mut *conn).await?;
                Ok(Tx {
                    inner: TxInner::Postgres(Mutex::new(conn)),
                    committed: false,
                })
            }
            #[cfg(feature = "sqlite")]
            DbInner::Sqlite(pool) => {
                let mut conn = pool.acquire().await?;
                sqlx::query("BEGIN").execute(&mut *conn).await?;
                Ok(Tx {
                    inner: TxInner::Sqlite(Mutex::new(conn)),
                    committed: false,
                })
            }
        }
    }

    /// Adjust SQL placeholder syntax for the current backend.
    /// Postgres uses `$1, $2, ...`; SQLite uses `?1, ?2, ...`.
    /// Generated code always emits `$N` style; this converts for SQLite.
    fn adjust_sql(&self, sql: &str) -> String {
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            DbInner::Postgres(_) => sql.to_string(),
            #[cfg(feature = "sqlite")]
            DbInner::Sqlite(_) => replace_pg_placeholders(sql),
        }
    }
}

// ═══════════════════════════════════════════════════════════════
// Tx — Transaction Wrapper (polymorphic)
// ═══════════════════════════════════════════════════════════════

/// Inner transaction enum.
enum TxInner {
    #[cfg(feature = "postgres")]
    Postgres(Mutex<sqlx::pool::PoolConnection<sqlx::Postgres>>),
    #[cfg(feature = "sqlite")]
    Sqlite(Mutex<sqlx::pool::PoolConnection<sqlx::Sqlite>>),
}

/// A database transaction.
///
/// Wraps a pooled connection with an active transaction.
/// If `commit()` is not called before the `Tx` is dropped,
/// the transaction is automatically rolled back when the connection
/// returns to the pool.
pub struct Tx {
    inner: TxInner,
    committed: bool,
}

impl Tx {
    /// Commit the transaction.
    pub async fn commit(mut self) -> Result<(), FlozError> {
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            TxInner::Postgres(conn) => {
                let mut c = conn.lock().await;
                sqlx::query("COMMIT").execute(&mut **c).await?;
            }
            #[cfg(feature = "sqlite")]
            TxInner::Sqlite(conn) => {
                let mut c = conn.lock().await;
                sqlx::query("COMMIT").execute(&mut **c).await?;
            }
        }
        self.committed = true;
        Ok(())
    }

    /// Explicitly rollback the transaction.
    pub async fn rollback(self) -> Result<(), FlozError> {
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            TxInner::Postgres(conn) => {
                let mut c = conn.lock().await;
                sqlx::query("ROLLBACK").execute(&mut **c).await?;
            }
            #[cfg(feature = "sqlite")]
            TxInner::Sqlite(conn) => {
                let mut c = conn.lock().await;
                sqlx::query("ROLLBACK").execute(&mut **c).await?;
            }
        }
        Ok(())
    }

    /// Adjust SQL placeholder syntax for the current backend.
    fn adjust_sql(&self, sql: &str) -> String {
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            TxInner::Postgres(_) => sql.to_string(),
            #[cfg(feature = "sqlite")]
            TxInner::Sqlite(_) => replace_pg_placeholders(sql),
        }
    }
}

impl std::fmt::Debug for Tx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tx")
            .field("committed", &self.committed)
            .finish()
    }
}

// ═══════════════════════════════════════════════════════════════
// Placeholder conversion: $N → ?N
// ═══════════════════════════════════════════════════════════════

/// Replace Postgres-style `$1, $2, ...` placeholders with
/// SQLite-style `?1, ?2, ...` placeholders.
fn replace_pg_placeholders(sql: &str) -> String {
    let mut result = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '$' {
            // Check if followed by digits
            let mut digits = String::new();
            while let Some(&d) = chars.peek() {
                if d.is_ascii_digit() {
                    digits.push(d);
                    chars.next();
                } else {
                    break;
                }
            }
            if digits.is_empty() {
                result.push(ch); // bare $, keep as-is
            } else {
                result.push('?');
                result.push_str(&digits);
            }
        } else {
            result.push(ch);
        }
    }

    result
}

// ═══════════════════════════════════════════════════════════════
// Executor Trait
// ═══════════════════════════════════════════════════════════════

/// The core database execution trait.
///
/// All floz DAO and DSL methods accept `&impl Executor`, allowing
/// seamless switching between connection pools, transactions, and mocks.
///
/// ```ignore
/// // Both work:
/// let users = User::all(&db).await?;
/// let users = User::all(&tx).await?;
/// ```
pub trait Executor {
    /// Execute a raw SQL statement, returning the number of affected rows.
    fn execute_raw(
        &self,
        sql: &str,
        params: Vec<Value>,
    ) -> impl std::future::Future<Output = Result<u64, FlozError>> + Send;

    /// Fetch all matching rows.
    fn fetch_all<T>(
        &self,
        sql: &str,
        params: Vec<Value>,
    ) -> impl std::future::Future<Output = Result<Vec<T>, FlozError>> + Send
    where
        T: Send + Unpin + FlozRowBound;

    /// Fetch exactly one row. Returns `FlozError::NotFound` if no rows match.
    fn fetch_one<T>(
        &self,
        sql: &str,
        params: Vec<Value>,
    ) -> impl std::future::Future<Output = Result<T, FlozError>> + Send
    where
        T: Send + Unpin + FlozRowBound;

    /// Fetch zero or one row.
    fn fetch_optional<T>(
        &self,
        sql: &str,
        params: Vec<Value>,
    ) -> impl std::future::Future<Output = Result<Option<T>, FlozError>> + Send
    where
        T: Send + Unpin + FlozRowBound;
}

// ═══════════════════════════════════════════════════════════════
// Value → sqlx bind (database-generic)
// ═══════════════════════════════════════════════════════════════

/// Bind a `Vec<Value>` to a `sqlx::query()` builder.
///
/// Each `Value` variant is pattern-matched to call `.bind()` with the
/// concrete type. This works for both Postgres and SQLite because all
/// scalar types in `Value` implement `sqlx::Encode` for both backends.
macro_rules! bind_params {
    ($query:expr, $params:expr) => {{
        let mut q = $query;
        for param in $params {
            q = match param {
                // Non-nullable
                Value::Short(v) => q.bind(v),
                Value::Int(v) => q.bind(v),
                Value::BigInt(v) => q.bind(v),
                Value::Real(v) => q.bind(v),
                Value::Double(v) => q.bind(v),
                Value::Bool(v) => q.bind(v),
                Value::String(v) => q.bind(v),
                Value::Bytes(v) => q.bind(v),
                Value::Uuid(v) => q.bind(v.to_string()),
                Value::DateTime(v) => q.bind(v),
                Value::NaiveDateTime(v) => q.bind(v),
                Value::NaiveDate(v) => q.bind(v),
                Value::NaiveTime(v) => q.bind(v),
                Value::Json(v) => q.bind(v.to_string()),
                Value::Jsonb(v) => q.bind(v.to_string()),
                // Nullable (preserves type for NULLs)
                Value::OptionShort(v) => q.bind(v),
                Value::OptionInt(v) => q.bind(v),
                Value::OptionBigInt(v) => q.bind(v),
                Value::OptionReal(v) => q.bind(v),
                Value::OptionDouble(v) => q.bind(v),
                Value::OptionBool(v) => q.bind(v),
                Value::OptionString(v) => q.bind(v),
                Value::OptionBytes(v) => q.bind(v),
                Value::OptionUuid(v) => q.bind(v.map(|u| u.to_string())),
                Value::OptionDateTime(v) => q.bind(v),
                Value::OptionNaiveDateTime(v) => q.bind(v),
                Value::OptionNaiveDate(v) => q.bind(v),
                Value::OptionNaiveTime(v) => q.bind(v),
                Value::OptionJson(v) => q.bind(v.map(|j| j.to_string())),
                Value::OptionJsonb(v) => q.bind(v.map(|j| j.to_string())),
            };
        }
        q
    }};
}

// ═══════════════════════════════════════════════════════════════
// impl Executor for Db
// ═══════════════════════════════════════════════════════════════

impl Executor for Db {
    async fn execute_raw(&self, sql: &str, params: Vec<Value>) -> Result<u64, FlozError> {
        let sql = self.adjust_sql(sql);
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            DbInner::Postgres(pool) => {
                let query = bind_params!(sqlx::query(&sql), params);
                let result = query.execute(pool).await?;
                Ok(result.rows_affected())
            }
            #[cfg(feature = "sqlite")]
            DbInner::Sqlite(pool) => {
                let query = bind_params!(sqlx::query(&sql), params);
                let result = query.execute(pool).await?;
                Ok(result.rows_affected())
            }
        }
    }

    async fn fetch_all<T>(&self, sql: &str, params: Vec<Value>) -> Result<Vec<T>, FlozError>
    where
        T: Send + Unpin + FlozRowBound,
    {
        let sql = self.adjust_sql(sql);
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            DbInner::Postgres(pool) => {
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let rows = query.fetch_all(pool).await?;
                Ok(rows)
            }
            #[cfg(feature = "sqlite")]
            DbInner::Sqlite(pool) => {
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let rows = query.fetch_all(pool).await?;
                Ok(rows)
            }
        }
    }

    async fn fetch_one<T>(&self, sql: &str, params: Vec<Value>) -> Result<T, FlozError>
    where
        T: Send + Unpin + FlozRowBound,
    {
        let sql = self.adjust_sql(sql);
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            DbInner::Postgres(pool) => {
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let row = query
                    .fetch_optional(pool)
                    .await?
                    .ok_or(FlozError::NotFound)?;
                Ok(row)
            }
            #[cfg(feature = "sqlite")]
            DbInner::Sqlite(pool) => {
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let row = query
                    .fetch_optional(pool)
                    .await?
                    .ok_or(FlozError::NotFound)?;
                Ok(row)
            }
        }
    }

    async fn fetch_optional<T>(
        &self,
        sql: &str,
        params: Vec<Value>,
    ) -> Result<Option<T>, FlozError>
    where
        T: Send + Unpin + FlozRowBound,
    {
        let sql = self.adjust_sql(sql);
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            DbInner::Postgres(pool) => {
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let row = query.fetch_optional(pool).await?;
                Ok(row)
            }
            #[cfg(feature = "sqlite")]
            DbInner::Sqlite(pool) => {
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let row = query.fetch_optional(pool).await?;
                Ok(row)
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════
// impl Executor for Tx
// ═══════════════════════════════════════════════════════════════

impl Executor for Tx {
    async fn execute_raw(&self, sql: &str, params: Vec<Value>) -> Result<u64, FlozError> {
        let sql = self.adjust_sql(sql);
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            TxInner::Postgres(conn) => {
                let mut c = conn.lock().await;
                let query = bind_params!(sqlx::query(&sql), params);
                let result = query.execute(&mut **c).await?;
                Ok(result.rows_affected())
            }
            #[cfg(feature = "sqlite")]
            TxInner::Sqlite(conn) => {
                let mut c = conn.lock().await;
                let query = bind_params!(sqlx::query(&sql), params);
                let result = query.execute(&mut **c).await?;
                Ok(result.rows_affected())
            }
        }
    }

    async fn fetch_all<T>(&self, sql: &str, params: Vec<Value>) -> Result<Vec<T>, FlozError>
    where
        T: Send + Unpin + FlozRowBound,
    {
        let sql = self.adjust_sql(sql);
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            TxInner::Postgres(conn) => {
                let mut c = conn.lock().await;
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let rows = query.fetch_all(&mut **c).await?;
                Ok(rows)
            }
            #[cfg(feature = "sqlite")]
            TxInner::Sqlite(conn) => {
                let mut c = conn.lock().await;
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let rows = query.fetch_all(&mut **c).await?;
                Ok(rows)
            }
        }
    }

    async fn fetch_one<T>(&self, sql: &str, params: Vec<Value>) -> Result<T, FlozError>
    where
        T: Send + Unpin + FlozRowBound,
    {
        let sql = self.adjust_sql(sql);
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            TxInner::Postgres(conn) => {
                let mut c = conn.lock().await;
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let row = query
                    .fetch_optional(&mut **c)
                    .await?
                    .ok_or(FlozError::NotFound)?;
                Ok(row)
            }
            #[cfg(feature = "sqlite")]
            TxInner::Sqlite(conn) => {
                let mut c = conn.lock().await;
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let row = query
                    .fetch_optional(&mut **c)
                    .await?
                    .ok_or(FlozError::NotFound)?;
                Ok(row)
            }
        }
    }

    async fn fetch_optional<T>(
        &self,
        sql: &str,
        params: Vec<Value>,
    ) -> Result<Option<T>, FlozError>
    where
        T: Send + Unpin + FlozRowBound,
    {
        let sql = self.adjust_sql(sql);
        match &self.inner {
            _ => unreachable!("No Database features enabled"),
            #[cfg(feature = "postgres")]
            TxInner::Postgres(conn) => {
                let mut c = conn.lock().await;
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let row = query.fetch_optional(&mut **c).await?;
                Ok(row)
            }
            #[cfg(feature = "sqlite")]
            TxInner::Sqlite(conn) => {
                let mut c = conn.lock().await;
                let query = bind_params!(sqlx::query_as::<_, T>(&sql), params);
                let row = query.fetch_optional(&mut **c).await?;
                Ok(row)
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════
// Tests
// ═══════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    // ── Unit tests (no database needed) ──

    #[test]
    fn db_is_send_sync() {
        fn _assert_send<T: Send>() {}
        fn _assert_sync<T: Sync>() {}
        _assert_send::<Db>();
        _assert_sync::<Db>();
    }

    #[test]
    fn tx_is_debug() {
        fn _assert_debug<T: std::fmt::Debug>() {}
        _assert_debug::<Tx>();
    }

    #[test]
    fn replace_placeholders_basic() {
        assert_eq!(
            replace_pg_placeholders("SELECT * FROM users WHERE id = $1"),
            "SELECT * FROM users WHERE id = ?1"
        );
    }

    #[test]
    fn replace_placeholders_multi() {
        assert_eq!(
            replace_pg_placeholders("INSERT INTO t (a, b, c) VALUES ($1, $2, $3)"),
            "INSERT INTO t (a, b, c) VALUES (?1, ?2, ?3)"
        );
    }

    #[test]
    fn replace_placeholders_no_dollar() {
        let sql = "SELECT 1";
        assert_eq!(replace_pg_placeholders(sql), sql);
    }

    #[test]
    fn replace_placeholders_bare_dollar() {
        assert_eq!(
            replace_pg_placeholders("SELECT $ FROM t"),
            "SELECT $ FROM t"
        );
    }

    // ── SQLite integration tests ──

    #[cfg(feature = "sqlite")]
    mod sqlite_tests {
        use super::*;

        #[tokio::test]
        async fn sqlite_connect_memory() {
            let db = Db::connect("sqlite::memory:").await.unwrap();
            let affected = db.execute_raw("SELECT 1", vec![]).await.unwrap();
            assert_eq!(affected, 0);
        }

        #[tokio::test]
        async fn sqlite_create_insert_fetch() {
            let db = Db::connect("sqlite::memory:").await.unwrap();

            db.execute_raw(
                "CREATE TABLE test_users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
                vec![],
            )
            .await
            .unwrap();

            let affected = db
                .execute_raw(
                    "INSERT INTO test_users (id, name) VALUES ($1, $2)",
                    vec![Value::Int(1), Value::String("Alice".into())],
                )
                .await
                .unwrap();
            assert_eq!(affected, 1);

            #[derive(Debug, sqlx::FromRow)]
            struct User {
                id: i32,
                name: String,
            }

            let users: Vec<User> = db
                .fetch_all("SELECT id, name FROM test_users ORDER BY id", vec![])
                .await
                .unwrap();
            assert_eq!(users.len(), 1);
            assert_eq!(users[0].name, "Alice");
        }

        #[tokio::test]
        async fn sqlite_fetch_one_not_found() {
            let db = Db::connect("sqlite::memory:").await.unwrap();
            db.execute_raw("CREATE TABLE test_nf (id INTEGER)", vec![])
                .await
                .unwrap();

            #[derive(Debug, sqlx::FromRow)]
            struct Row {
                id: i32,
            }

            let result: Result<Row, _> = db
                .fetch_one(
                    "SELECT id FROM test_nf WHERE id = $1",
                    vec![Value::Int(999)],
                )
                .await;
            assert!(matches!(result, Err(FlozError::NotFound)));
        }

        #[tokio::test]
        async fn sqlite_transaction_commit() {
            let db = Db::connect("sqlite::memory:").await.unwrap();
            db.execute_raw("CREATE TABLE test_tx (id INTEGER)", vec![])
                .await
                .unwrap();

            let tx = db.begin().await.unwrap();
            tx.execute_raw(
                "INSERT INTO test_tx VALUES ($1)",
                vec![Value::Int(1)],
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();

            #[derive(Debug, sqlx::FromRow)]
            struct Row {
                id: i32,
            }

            let rows: Vec<Row> = db
                .fetch_all("SELECT id FROM test_tx", vec![])
                .await
                .unwrap();
            assert_eq!(rows.len(), 1);
        }

        #[tokio::test]
        async fn sqlite_transaction_rollback() {
            let db = Db::connect("sqlite::memory:").await.unwrap();
            db.execute_raw("CREATE TABLE test_rb (id INTEGER)", vec![])
                .await
                .unwrap();

            let tx = db.begin().await.unwrap();
            tx.execute_raw(
                "INSERT INTO test_rb VALUES ($1)",
                vec![Value::Int(1)],
            )
            .await
            .unwrap();
            tx.rollback().await.unwrap();

            #[derive(Debug, sqlx::FromRow)]
            struct Row {
                id: i32,
            }

            let rows: Vec<Row> = db
                .fetch_all("SELECT id FROM test_rb", vec![])
                .await
                .unwrap();
            assert_eq!(rows.len(), 0);
        }
    }

    // ── PostgreSQL integration tests (require DATABASE_URL env var) ──

    #[cfg(feature = "postgres")]
    mod pg_tests {
        use super::*;

        fn test_url() -> Option<String> {
            std::env::var("DATABASE_URL").ok()
        }

        #[tokio::test]
        async fn connect_to_postgres() {
            let Some(url) = test_url() else { return };
            let db = Db::connect(&url).await.unwrap();
            let affected = db.execute_raw("SELECT 1", vec![]).await.unwrap();
            assert_eq!(affected, 0);
        }

        #[tokio::test]
        async fn execute_with_params() {
            let Some(url) = test_url() else { return };
            let db = Db::connect(&url).await.unwrap();

            db.execute_raw(
                "CREATE TEMP TABLE floz_test_params (id INT, name TEXT)",
                vec![],
            )
            .await
            .unwrap();

            let affected = db
                .execute_raw(
                    "INSERT INTO floz_test_params (id, name) VALUES ($1, $2)",
                    vec![Value::Int(1), Value::String("Alice".into())],
                )
                .await
                .unwrap();
            assert_eq!(affected, 1);
        }

        #[tokio::test]
        async fn fetch_all_rows() {
            let Some(url) = test_url() else { return };
            let db = Db::connect(&url).await.unwrap();

            db.execute_raw(
                "CREATE TEMP TABLE floz_test_fetch (id INT, name TEXT)",
                vec![],
            )
            .await
            .unwrap();
            db.execute_raw(
                "INSERT INTO floz_test_fetch VALUES (1, 'Alice'), (2, 'Bob')",
                vec![],
            )
            .await
            .unwrap();

            #[derive(Debug, sqlx::FromRow)]
            struct Row {
                id: i32,
                name: String,
            }

            let rows: Vec<Row> = db
                .fetch_all(
                    "SELECT id, name FROM floz_test_fetch ORDER BY id",
                    vec![],
                )
                .await
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].name, "Alice");
            assert_eq!(rows[1].name, "Bob");
        }

        #[tokio::test]
        async fn transaction_commit() {
            let Some(url) = test_url() else { return };
            let db = Db::connect(&url).await.unwrap();

            db.execute_raw("CREATE TEMP TABLE floz_test_tx (id INT)", vec![])
                .await
                .unwrap();

            let tx = db.begin().await.unwrap();
            tx.execute_raw(
                "INSERT INTO floz_test_tx VALUES ($1)",
                vec![Value::Int(1)],
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();

            #[derive(Debug, sqlx::FromRow)]
            struct Row {
                id: i32,
            }

            let rows: Vec<Row> = db
                .fetch_all("SELECT id FROM floz_test_tx", vec![])
                .await
                .unwrap();
            assert_eq!(rows.len(), 1);
        }
    }
}
