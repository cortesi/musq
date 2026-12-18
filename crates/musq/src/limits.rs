//! SQLite limits for sandbox connections.

use crate::{Error, Result, SqliteLimit};

/// Maximum bytes in one value or row.
pub const VALUE_BYTES: u32 = 16 * 1024 * 1024;
/// Maximum bytes in one caller statement.
pub const SQL_BYTES: u32 = 64 * 1024;
/// Maximum depth of an expression tree.
pub const EXPR_DEPTH: u32 = 64;
/// Maximum terms in a compound SELECT.
pub const COMPOUND_TERMS: u32 = 16;

/// SQLite limits for every connection of a [`crate::ReadOnlySandbox`].
///
/// The host selects these limits before discovery. All fields must be
/// positive. The connection fails to open if SQLite cannot apply a value.
/// [`Self::default`] accommodates application databases. Use
/// [`Self::ordinary_file`] for a file with no known application schema.
///
/// Both profiles forbid attachments. They allow 16 MiB per value or row,
/// 64 expression levels and 16 compound SELECT terms. Trusted setup can
/// submit 512 KiB of SQL in one batch to create or restore TEMP views.
/// Each caller statement is limited to 64 KiB. [`crate::SandboxQueryOptions`]
/// can lower the caller's limits.
///
/// SQLite counts loaded objects in each schema separately. SQLite 3.55
/// skips persistent triggers when it reads a read-only file. The trigger
/// limit applies where SQLite parses trigger definitions, including TEMP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxLimits {
    /// Objects per schema, including SQLite's catalog and implicit indexes.
    /// Default is 1024.
    pub schema_objects: u32,
    /// Statements in one trigger body. Default is 8.
    pub trigger_steps: u32,
    /// Columns in a table, index, view or result. Default is 256.
    pub columns: u32,
    /// SQLite parser stack depth. Default is 256.
    pub parser_depth: u32,
    /// SQLite's CTE expansion limit, which counts cursors during preparation.
    /// Default is 64.
    pub ctes: u32,
    /// Highest parameter index. Default is 256.
    pub variables: u32,
    /// Arguments per function call. Default is 64.
    pub function_args: u32,
    /// Bytes in a LIKE or GLOB pattern. Default is 4096.
    pub like_pattern_bytes: u32,
    /// Compiled virtual machine instructions per statement. Default is 32768.
    pub vdbe_ops: u32,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self::APPLICATION
    }
}

impl SandboxLimits {
    /// Limits for known application schemas.
    const APPLICATION: Self = Self {
        schema_objects: 1024,
        trigger_steps: 8,
        columns: 256,
        parser_depth: 256,
        ctes: 64,
        variables: 256,
        function_args: 64,
        like_pattern_bytes: 4096,
        vdbe_ops: 32_768,
    };

    /// Limit each schema to 512 objects and each trigger to four steps.
    /// Keep the application profile's other limits.
    #[must_use]
    pub const fn ordinary_file() -> Self {
        Self {
            schema_objects: 512,
            trigger_steps: 4,
            ..Self::APPLICATION
        }
    }

    /// SQLite interprets zero as unlimited for some categories.
    pub(crate) fn settings(self) -> Result<[(SqliteLimit, i32); 14]> {
        let settings = [
            (SqliteLimit::Schema, self.schema_objects),
            (SqliteLimit::TriggerSteps, self.trigger_steps),
            (SqliteLimit::Column, self.columns),
            (SqliteLimit::ParserDepth, self.parser_depth),
            (SqliteLimit::Ctes, self.ctes),
            (SqliteLimit::VariableNumber, self.variables),
            (SqliteLimit::FunctionArg, self.function_args),
            (SqliteLimit::LikePatternLength, self.like_pattern_bytes),
            (SqliteLimit::VdbeOp, self.vdbe_ops),
            (SqliteLimit::Length, VALUE_BYTES),
            (SqliteLimit::SqlLength, 512 * 1024),
            (SqliteLimit::ExprDepth, EXPR_DEPTH),
            (SqliteLimit::CompoundSelect, COMPOUND_TERMS),
            (SqliteLimit::Attached, 0),
        ];
        for (kind, value) in &settings {
            if *kind != SqliteLimit::Attached && (*value == 0 || *value > i32::MAX as u32) {
                return Err(Error::Configuration(format!(
                    "sandbox limit {kind:?} must be a positive i32, got {value}"
                )));
            }
        }
        Ok(settings.map(|(kind, value)| (kind, value as i32)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Connection, Musq, query, query_scalar};

    #[tokio::test]
    async fn sandbox_applies_and_checks_every_limit() -> anyhow::Result<()> {
        for limits in [SandboxLimits::default(), SandboxLimits::ordinary_file()] {
            let conn = Connection::connect_with(&Musq::new().sandbox_limits(limits)).await?;
            for (kind, expected) in limits.settings()? {
                assert_eq!(
                    conn.limit(kind).await?,
                    u32::try_from(expected)?,
                    "{kind:?}"
                );
            }
            conn.close().await?;
        }
        for limits in [
            SandboxLimits {
                ctes: 0,
                ..SandboxLimits::default()
            },
            SandboxLimits {
                schema_objects: u32::MAX,
                ..SandboxLimits::default()
            },
            SandboxLimits {
                columns: 100_000,
                ..SandboxLimits::default()
            },
        ] {
            let result = Connection::connect_with(&Musq::new().sandbox_limits(limits)).await;
            assert!(
                matches!(result, Err(Error::Configuration(_))),
                "{limits:?}: {result:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn sandbox_disables_stored_views_triggers_and_extension_loading() -> anyhow::Result<()> {
        let conn =
            Connection::connect_with(&Musq::new().sandbox_limits(SandboxLimits::default())).await?;
        query("CREATE TABLE events (n INTEGER);
               CREATE TABLE log (n INTEGER);
               CREATE VIEW stored AS SELECT 0 AS n;
               CREATE TEMP VIEW stored AS SELECT n FROM main.events;
               CREATE TRIGGER stored_trigger AFTER INSERT ON events BEGIN INSERT INTO log VALUES (1); END;
               CREATE TEMP TRIGGER local_trigger AFTER INSERT ON events BEGIN INSERT INTO log VALUES (2); END;
               INSERT INTO events VALUES (42);").execute(&conn).await?;
        let total: i64 = query_scalar("SELECT sum(n) FROM log")
            .fetch_one(&conn)
            .await?;
        assert_eq!(total, 2);
        assert!(
            query("SELECT * FROM main.stored")
                .fetch_one(&conn)
                .await
                .is_err()
        );
        let value: i64 = query_scalar("SELECT n FROM stored")
            .fetch_one(&conn)
            .await?;
        assert_eq!(value, 42);
        let err = query("SELECT load_extension('missing')")
            .fetch_one(&conn)
            .await
            .err()
            .expect("loader must be disabled");
        assert!(err.to_string().contains("not authorized"), "{err}");
        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn trigger_step_cap_applies_when_sqlite_loads_trigger_definitions() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("triggers.db");
        let opts = Musq::new().filename(&path).create_if_missing(true);
        let writer = Connection::connect_with(&opts).await?;
        query(
            "CREATE TABLE entries (n INTEGER);
               CREATE TRIGGER on_insert AFTER INSERT ON entries BEGIN SELECT 1; SELECT 2; END;",
        )
        .execute(&writer)
        .await?;
        writer.close().await?;
        // Read-only connections skip persistent triggers. Use a writable
        // scratch connection to check the boundary during schema load.
        for steps in [2, 1] {
            let limits = SandboxLimits {
                trigger_steps: steps,
                ..SandboxLimits::default()
            };
            let result = async {
                let conn = Connection::connect_with(&opts.clone().sandbox_limits(limits)).await?;
                query("SELECT * FROM entries").execute(&conn).await?;
                conn.close().await
            }
            .await;
            if steps == 2 {
                result?;
            } else {
                let err = result.unwrap_err();
                assert!(err.to_string().contains("too many steps"), "{err}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn trusted_setup_accepts_a_batch_larger_than_caller_sql() -> anyhow::Result<()> {
        let conn =
            Connection::connect_with(&Musq::new().sandbox_limits(SandboxLimits::default())).await?;
        let mut batch = String::new();
        let padding = " ".repeat(1024);
        for i in 0..100 {
            batch.push_str(&format!("CREATE TEMP VIEW v{i} AS SELECT {padding} {i};"));
        }
        query(&batch).execute(&conn).await?;
        let value: i64 = query_scalar("SELECT * FROM temp.v99")
            .fetch_one(&conn)
            .await?;
        assert_eq!(value, 99);
        conn.close().await?;
        Ok(())
    }
}
