use floz_macros_core::model::snapshot::{SnapshotField, SnapshotModel};
use sqlx::{AnyPool, Row};

/// Structural Fingerprinting Engine entry point.
/// Compares Rust Abstract Syntax Tree snapshots loaded from `.json`
/// iteratively against `information_schema.columns`.
pub struct Migrator {
    pool: AnyPool,
}

impl Migrator {
    /// Initializes a new Migrator against the provided `sqlx` Database Pool.
    pub fn new(pool: AnyPool) -> Self {
        Self { pool }
    }

    /// Migrate a single table using the Structural Fingerprinting Engine.
    pub async fn migrate_table(
        &self,
        table_name: &str,
        history: &[SnapshotModel],
        target: Option<i32>,
    ) -> Result<bool, String> {
        let live_model: Option<SnapshotModel> = self
            .introspect_table(table_name)
            .await
            .map_err(|e| format!("Introspection failed: {}", e))?;

        let max_idx = match target {
            Some(t) => {
                if t < 0 || t as usize >= history.len() {
                    return Err(format!("Target version v{} is out of bounds", t));
                }
                t as usize
            }
            None => history.len() - 1,
        };

        if live_model.is_none() {
            // Table doesn't exist, execute all from v0 to the target.
            println!(
                "Table {} does not exist. Creating and migrating to v{}.",
                table_name, max_idx
            );
            let upcoming_history = &history[0..=max_idx];
            self.apply_transitions(None, upcoming_history).await?;
            return Ok(true);
        }

        let live_model = live_model.unwrap();

        // Fingerprinting Algorithm: Scan backwards
        let mut current_index = None;
        for (i, snapshot) in history.iter().enumerate().rev() {
            if self.is_structural_match(&live_model, snapshot) {
                current_index = Some(i);
                break;
            }
        }

        if let Some(idx) = current_index {
            if target.is_some() && idx > max_idx {
                return Err(format!("Migrate target v{} is older than your current version v{}.\nDid you mean `floz db rollback --to {}`?", max_idx, idx, max_idx));
            }
            if idx == max_idx {
                // Return false because it skipped execution and gracefully sat idle
                return Ok(false);
            }
            // Transition up through history sequentially
            // E.g., if we're at idx 0, and max_idx is 2, upcoming is history[1..=2]
            let upcoming_history = &history[idx + 1..=max_idx];
            self.apply_transitions(Some(&history[idx]), upcoming_history)
                .await?;
            return Ok(true);
        } else {
            return Err("Error: Database structure does not match any known historical state. Tampering detected.".to_string());
        }
    }

    /// Rollback a single table iteratively.
    pub async fn rollback_table(
        &self,
        table_name: &str,
        history: &[SnapshotModel],
        target: Option<i32>,
    ) -> Result<bool, String> {
        let live_model: Option<SnapshotModel> = self
            .introspect_table(table_name)
            .await
            .map_err(|e| format!("Introspection failed: {}", e))?;

        if live_model.is_none() {
            return Err(format!(
                "Table {} does not exist, cannot rollback.",
                table_name
            ));
        }

        let live_model = live_model.unwrap();

        let mut current_index = None;
        for (i, snapshot) in history.iter().enumerate().rev() {
            if self.is_structural_match(&live_model, snapshot) {
                current_index = Some(i);
                break;
            }
        }

        if let Some(idx) = current_index {
            if let Some(t) = target {
                if t < 0 {
                    return Err(format!("Target version v{} is invalid.", t));
                }
                let t_usize = t as usize;

                if t_usize > idx {
                    return Err(format!("Rollback target v{} is newer than your current version v{}.\nDid you mean `floz db migrate --to {}`?", t, idx, t));
                }
                if t_usize == idx {
                    // Return false because it skipped execution and gracefully sat idle
                    return Ok(false);
                }
            }

            let target_idx = match target {
                Some(t) => t as usize,
                None => {
                    if idx == 0 {
                        // Return false because it skipped rollback execution to preserve data safety at baseline
                        return Ok(false);
                    }
                    idx - 1
                }
            };

            // Transition downwards chronologically step-by-step
            self.apply_rollback_transitions(idx, target_idx, history)
                .await?;
            return Ok(true);
        } else {
            return Err("Error: Database structure does not match any known historical state. Tampering detected.".to_string());
        }
    }

    async fn introspect_table(&self, table_name: &str) -> sqlx::Result<Option<SnapshotModel>> {
        // Query postgres information_schema
        let rows = sqlx::query(
            "SELECT CAST(column_name AS TEXT) as column_name, 
                    CAST(data_type AS TEXT) as data_type, 
                    CAST(is_nullable AS TEXT) as is_nullable, 
                    character_maximum_length, 
                    CAST(column_default AS TEXT) as column_default 
             FROM information_schema.columns 
             WHERE table_name = $1 AND table_schema = 'public'",
        )
        .bind(table_name)
        .fetch_all(&self.pool)
        .await?;

        if rows.is_empty() {
            return Ok(None);
        }

        let mut db_columns = Vec::new();
        for row in rows {
            let col_name: String = row.get("column_name");
            let data_type: String = row.get("data_type");
            // let is_nullable: String = row.get("is_nullable"); // YES / NO

            db_columns.push(SnapshotField {
                rust_name: col_name.clone(),
                column_name: col_name,
                type_info: data_type, // Postgres data type
                modifiers: Vec::new(),
                renamed_from: None,
            });
        }

        Ok(Some(SnapshotModel {
            name: table_name.to_string(), // Dummy
            table_name: table_name.to_string(),
            db_columns,
            relationships: Vec::new(),
            constraints: Vec::new(),
        }))
    }

    fn is_structural_match(&self, live: &SnapshotModel, snapshot: &SnapshotModel) -> bool {
        // Simple heuristic: just check if column names match exactly.
        // We can add data_type mapping later for robust type-change diffing.
        if live.db_columns.len() != snapshot.db_columns.len() {
            return false;
        }

        for live_col in &live.db_columns {
            if !snapshot
                .db_columns
                .iter()
                .any(|c| c.column_name == live_col.column_name)
            {
                return false; // Live has a column snapshot doesn't
            }
        }
        true
    }

    async fn apply_transitions(
        &self,
        current: Option<&SnapshotModel>,
        upcoming: &[SnapshotModel],
    ) -> Result<(), String> {
        let mut current_state = current;
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;

        for next_state in upcoming {
            let sqls = self.diff_snapshots(current_state, next_state);
            for sql in sqls {
                println!("INFO: Executing: {}", sql);
                sqlx::query(&sql)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| format!("Migration failed: {}\nSQL: {}", e, sql))?;
            }
            current_state = Some(next_state);
        }

        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn apply_rollback_transitions(
        &self,
        mut current_idx: usize,
        target_idx: usize,
        history: &[SnapshotModel],
    ) -> Result<(), String> {
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;

        while current_idx > target_idx {
            let current_state = &history[current_idx];
            let next_state = &history[current_idx - 1]; // "next" chronologically backward step

            let sqls = self.diff_rollback_snapshots(current_state, next_state);
            for sql in sqls {
                println!("INFO: Executing reverse: {}", sql);
                sqlx::query(&sql)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| format!("Rollback failed: {}\nSQL: {}", e, sql))?;
            }
            current_idx -= 1;
        }

        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Analytically computes exact directional `ALTER TABLE` / `CREATE TABLE` translations
    /// between two structural states using the AST Snapshot models.
    pub fn diff_snapshots(&self, a: Option<&SnapshotModel>, b: &SnapshotModel) -> Vec<String> {
        let mut queries = Vec::new();
        let table = &b.table_name;

        if let Some(old) = a {
            // Renames
            for new_col in &b.db_columns {
                if let Some(ref old_name) = new_col.renamed_from {
                    queries.push(format!(
                        "ALTER TABLE {} RENAME COLUMN {} TO {};",
                        table, old_name, new_col.column_name
                    ));
                }
            }

            // Drops
            for old_col in &old.db_columns {
                if b.db_columns
                    .iter()
                    .any(|c| c.renamed_from.as_ref() == Some(&old_col.column_name))
                {
                    continue;
                }
                if !b
                    .db_columns
                    .iter()
                    .any(|c| c.column_name == old_col.column_name)
                {
                    queries.push(format!(
                        "ALTER TABLE {} DROP COLUMN {};",
                        table, old_col.column_name
                    ));
                }
            }

            // Adds
            for new_col in &b.db_columns {
                if new_col.renamed_from.is_some() {
                    continue;
                }
                if !old
                    .db_columns
                    .iter()
                    .any(|c| c.column_name == new_col.column_name)
                {
                    let pg_type = self.map_type_to_pg(&new_col.type_info);
                    let mut def = format!(
                        "ALTER TABLE {} ADD COLUMN {} {}",
                        table, new_col.column_name, pg_type
                    );
                    if new_col.modifiers.contains(&"Primary".to_string()) {
                        def.push_str(" PRIMARY KEY");
                    }
                    if new_col.modifiers.contains(&"Unique".to_string()) {
                        def.push_str(" UNIQUE");
                    }
                    if !new_col.modifiers.contains(&"Nullable".to_string()) {
                        def.push_str(" NOT NULL");
                    }
                    queries.push(def);
                }
            }
        } else {
            // Create Table
            let mut defs = Vec::new();
            for col in &b.db_columns {
                let pg_type = self.map_type_to_pg(&col.type_info);
                let mut def = format!("{} {}", col.column_name, pg_type);

                if col.modifiers.contains(&"Primary".to_string()) {
                    def.push_str(" PRIMARY KEY");
                }
                if col.modifiers.contains(&"AutoIncrement".to_string()) {
                    def = def
                        .replace("INTEGER", "SERIAL")
                        .replace("BIGINT", "BIGSERIAL");
                }
                if col.modifiers.contains(&"Unique".to_string()) {
                    def.push_str(" UNIQUE");
                }
                if !col.modifiers.contains(&"Nullable".to_string()) {
                    def.push_str(" NOT NULL");
                }
                defs.push(def);
            }
            queries.push(format!(
                "CREATE TABLE {} (\n  {}\n);",
                table,
                defs.join(",\n  ")
            ));
        }

        queries
    }

    /// Asymmetrically diffs structural snapshots iteratively BACKWARDS by looking natively into the
    /// tracking metadata embedded within the new/current snapshot and dropping down to the older schema.
    pub fn diff_rollback_snapshots(
        &self,
        current: &SnapshotModel,
        target: &SnapshotModel,
    ) -> Vec<String> {
        let mut queries = Vec::new();
        let table = &target.table_name;

        // Renames: The *current* model knows what this was renamed from!
        for current_col in &current.db_columns {
            if let Some(ref old_name) = current_col.renamed_from {
                queries.push(format!(
                    "ALTER TABLE {} RENAME COLUMN {} TO {};",
                    table, current_col.column_name, old_name
                ));
            }
        }

        // Drops: we must drop columns that were added (present in current, missing in target)
        for cur_col in &current.db_columns {
            if cur_col.renamed_from.is_some() {
                continue;
            } // renaming handled
            if !target
                .db_columns
                .iter()
                .any(|c| c.column_name == cur_col.column_name)
            {
                // Was added going forward, so we drop it going backwards
                queries.push(format!(
                    "ALTER TABLE {} DROP COLUMN {};",
                    table, cur_col.column_name
                ));
            }
        }

        // Adds: we must recreate columns that were dropped (missing in current, present in target)
        for target_col in &target.db_columns {
            // Check if current renamed this field -> if so, it exists under a diff name now
            if current
                .db_columns
                .iter()
                .any(|c| c.renamed_from.as_ref() == Some(&target_col.column_name))
            {
                continue;
            }

            if !current
                .db_columns
                .iter()
                .any(|c| c.column_name == target_col.column_name)
            {
                // Was dropped going forward, so we must resurrect it
                let pg_type = self.map_type_to_pg(&target_col.type_info);
                let mut def = format!(
                    "ALTER TABLE {} ADD COLUMN {} {}",
                    table, target_col.column_name, pg_type
                );
                if target_col.modifiers.contains(&"Primary".to_string()) {
                    def.push_str(" PRIMARY KEY");
                }
                if target_col.modifiers.contains(&"Unique".to_string()) {
                    def.push_str(" UNIQUE");
                }
                if !target_col.modifiers.contains(&"Nullable".to_string()) {
                    def.push_str(" NOT NULL");
                }
                queries.push(def);
            }
        }

        queries
    }

    /// Fallbacks Rust AST macro-string definitions securely into Native PostgreSQL string syntaxes.
    pub fn map_type_to_pg(&self, ti: &str) -> String {
        if ti.starts_with("Varchar") || ti.starts_with("Decimal") {
            ti.to_uppercase()
        } else {
            match ti {
                "Integer" => "INTEGER".to_string(),
                "BigInt" => "BIGINT".to_string(),
                "Text" => "TEXT".to_string(),
                "DateTime" => "TIMESTAMPTZ".to_string(),
                "Uuid" => "UUID".to_string(),
                "Bool" => "BOOLEAN".to_string(),
                _ => "TEXT".to_string(),
            }
        }
    }
}
