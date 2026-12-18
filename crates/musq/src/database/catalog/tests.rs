use super::{
    table::{ColumnKind, Kind, Origin, Value},
    *,
};
use crate::{JournalMode, SqliteLimit, database::CREATE_MODULES_TABLE_SQL};

const DDL: &str = "
CREATE TABLE a_parent(
  a INTEGER NOT NULL, b TEXT, PRIMARY KEY(a, b)
) WITHOUT ROWID, STRICT;
CREATE TABLE a_child(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  x INTEGER CHECK (x > 0), y TEXT DEFAULT '/*literal*/',
  z INTEGER AS (x + 1), w INTEGER AS (x - 1) STORED,
  UNIQUE(x,y), FOREIGN KEY (x,y) REFERENCES a_parent(a,b)
);
CREATE UNIQUE INDEX a_positive ON a_child(lower(y) COLLATE NOCASE DESC, x) WHERE x > 1;
CREATE VIEW v_a_summary AS SELECT count(*) FROM a_child;
CREATE TRIGGER a_log AFTER INSERT ON a_child BEGIN
  UPDATE a_child SET y = 'a;b' WHERE id = new.id;
END;";
const MODULE: DdlScope<'_> = DdlScope::Module {
    id: "alpha",
    table_prefix: "a_",
};

async fn read(ddl: &str) -> Result<SchemaCatalog> {
    let mut conn =
        Connection::connect_with(&Musq::new().sandbox_limits(SandboxLimits::default())).await?;
    query(ddl).execute(&conn).await?;
    let mut tx = conn.begin_with(TransactionBehavior::Deferred).await?;
    SchemaCatalog::read(&mut tx).await
}

async fn composed(extra: &str) -> Result<SchemaCatalog> {
    read(&format!(
        "{CREATE_MODULES_TABLE_SQL};
        INSERT INTO _musq_modules (module_id,table_prefix,schema_version,installed_at)
        VALUES ('alpha','A_',1,''), ('beta','b_',2,'');
        CREATE TABLE b_table(i);
        {DDL}
        {extra}"
    ))
    .await
}

#[tokio::test]
async fn records_keys_and_column_kinds_without_trusting_stored_views() -> Result<()> {
    let cat = read(&format!(
        "{DDL}
        CREATE VIEW unavailable AS SELECT * FROM missing;
        CREATE TABLE pragma_table_list(ignored);
        CREATE TABLE pragma_table_xinfo(ignored);
        CREATE TABLE \"quote\"\"s\"(x);
        CREATE VIRTUAL TABLE docs USING fts5(content);"
    ))
    .await?;
    let parent = &cat.tables["a_parent"];
    assert!(parent.strict && parent.without_rowid);
    assert_eq!(parent.columns[1].primary_key, 2);
    assert_eq!(parent.columns[1].declared_type.as_deref(), Some("TEXT"));
    assert!(parent.columns[1].not_null);
    assert!(
        parent
            .indexes
            .values()
            .any(|i| i.origin == Origin::PrimaryKey)
    );
    let child = &cat.tables["a_child"];
    assert_eq!(child.columns[3].kind, ColumnKind::Virtual);
    assert_eq!(child.columns[4].kind, ColumnKind::Stored);
    let pairs = &child.foreign_keys[&0];
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].from, "x");
    assert_eq!(pairs[1].to.as_deref(), Some("b"));
    assert!(child.indexes.values().any(|i| i.origin == Origin::Unique));
    let index = &child.indexes["a_positive"];
    assert!(index.unique && index.partial);
    assert!(index.terms[0].key && index.terms[0].descending);
    assert_eq!(index.terms[0].value, Value::Expression);
    assert_eq!(index.terms[0].collation.as_deref(), Some("NOCASE"));
    assert_eq!(index.terms[2].value, Value::RowId);
    assert!(!index.terms[2].key);
    assert_eq!(cat.tables["quote\"s"].columns[0].name, "x");
    assert_eq!(cat.tables["unavailable"].kind, Kind::View);
    assert!(cat.tables["unavailable"].columns.is_empty());
    assert_eq!(cat.tables["docs"].kind, Kind::Fts5);
    assert_eq!(cat.tables["docs"].columns[1].kind, ColumnKind::Hidden);
    assert_eq!(cat.tables["docs_data"].kind, Kind::Shadow);
    Ok(())
}

#[tokio::test]
async fn verifies_the_owned_inventory_and_all_attached_objects() -> Result<()> {
    let cat = composed("").await?;
    assert_eq!(cat.owner("A_child"), Some("alpha"));
    assert_eq!(cat.modules["alpha"].schema_version, 1);
    cat.verify_ddl(MODULE, DDL).await?;
    assert!(cat.verify_ddl(DdlScope::Database, DDL).await.is_err());
    let other = DdlScope::Module {
        id: "beta",
        table_prefix: "a_",
    };
    assert!(cat.verify_ddl(other, DDL).await.is_err());
    for extra in [
        "CREATE TABLE A_extra(i);",
        "CREATE VIEW v_A_extra AS SELECT 1;",
        "CREATE TRIGGER b_extra AFTER UPDATE ON a_child BEGIN SELECT 1; END;",
        "CREATE TRIGGER b_view INSTEAD OF DELETE ON v_a_summary BEGIN SELECT 1; END;",
        "CREATE INDEX b_extra ON a_child(y);",
        "CREATE INDEX a_extra ON b_table(i);",
        "DROP INDEX a_positive;",
    ] {
        let actual = composed(extra).await?;
        assert!(actual.verify_ddl(MODULE, DDL).await.is_err(), "{extra}");
    }
    assert!(
        composed("UPDATE _musq_modules SET table_prefix='a_nested' WHERE module_id='beta'")
            .await
            .is_err()
    );
    assert!(
        composed("UPDATE _musq_modules SET table_prefix='v_a_' WHERE module_id='beta'")
            .await
            .is_err()
    );
    assert!(
        composed("UPDATE _musq_modules SET schema_version='abc'")
            .await
            .is_err()
    );
    assert!(read("CREATE VIEW _musq_modules AS SELECT 1").await.is_err());
    Ok(())
}

#[tokio::test]
async fn only_documentation_can_differ() -> Result<()> {
    let cat = read(DDL).await?;
    read("CREATE TABLE t(x DOUBLE PRECISION)")
        .await?
        .verify_ddl(
            DdlScope::Database,
            "CREATE TABLE t(x DOUBLE /*unit*/ PRECISION)",
        )
        .await?;
    let comments = DDL.replace("x > 0", "x/* revised */ > -- old\n 0");
    cat.verify_ddl(DdlScope::Database, &comments).await?;
    for changed in [
        DDL.replace("x > 0", "x > 2"),
        DDL.replace("x > 1", "x > 3"),
        DDL.replace("'a;b'", "'a;c'"),
        DDL.replace("/*literal*/", "/*edited*/"),
        DDL.replace("UNIQUE(x,y)", "UNIQUE(y,x)"),
        DDL.replace("REFERENCES a_parent(a,b)", "REFERENCES a_parent(b,a)"),
        DDL.replace("x INTEGER", "\"x\" INTEGER"),
        DDL.replace("x + 1", "x - 1"),
    ] {
        assert!(
            cat.verify_ddl(DdlScope::Database, &changed).await.is_err(),
            "{changed}"
        );
    }
    assert!(!equal_sql(Some("a b"), Some("ab"))?);
    assert!(!equal_sql(Some("X '41'"), Some("X'41'"))?);
    Ok(())
}

#[tokio::test]
async fn refuses_unknown_modules_and_oversized_declarations() -> Result<()> {
    let unknown = malformed(
        "CREATE VIRTUAL TABLE docs USING fts5(x);
        PRAGMA writable_schema = ON;
        UPDATE sqlite_schema SET sql = replace(sql,'fts5','unknown') WHERE name='docs';
        PRAGMA writable_schema = OFF;",
    )
    .await;
    assert!(matches!(
        unknown,
        Err(Error::Sandbox(SandboxError::Rejected(_)))
    ));
    let template = "CREATE TABLE t0 (x/**/)";
    let exact = template.replace(
        "/**/",
        &format!(
            "/*{}*/",
            "a".repeat(DECLARATION_BYTES - template.len() - "table".len() - 2 * "t0".len())
        ),
    );
    read(&exact).await?;
    assert!(matches!(
        read(&exact.replace("/*", "/*a")).await,
        Err(Error::Sandbox(SandboxError::LimitExceeded(_)))
    ));
    let total = (0..8)
        .map(|i| exact.replace("t0", &format!("t{i}")))
        .collect::<Vec<_>>()
        .join(";");
    read(&total).await?;
    let mut conn =
        Connection::connect_with(&Musq::new().sandbox_limits(SandboxLimits::default())).await?;
    query(&total).execute(&conn).await?;
    query("CREATE TABLE extra(x)").execute(&conn).await?;
    let mut tx = conn.begin_with(TransactionBehavior::Deferred).await?;
    assert!(matches!(
        SchemaCatalog::read(&mut tx).await,
        Err(Error::Sandbox(SandboxError::LimitExceeded(_)))
    ));
    Ok(())
}

#[tokio::test]
async fn deferred_transaction_pins_the_schema_until_rollback() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let pool = Musq::new()
        .create_if_missing(true)
        .journal_mode(JournalMode::Wal)
        .open(dir.path().join("catalog.db"))
        .await?;
    let writer = pool.acquire().await?;
    let mut reader = SchemaCatalog::open_reader(
        dir.path().join("catalog.db"),
        SandboxLimits::ordinary_file(),
    )
    .await?;
    let mut tx = reader.begin().await?;
    let first = SchemaCatalog::read(&mut tx).await?;
    assert!(first.tables.is_empty());
    query("CREATE TABLE late(x)").execute(&*writer).await?;
    assert!(SchemaCatalog::read(&mut tx).await?.tables.is_empty());
    tx.rollback().await?;
    let mut tx = reader.begin_with(TransactionBehavior::Deferred).await?;
    assert!(
        SchemaCatalog::read(&mut tx)
            .await?
            .tables
            .contains_key("late")
    );
    tx.rollback().await?;
    drop((reader, writer));
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn cold_fts_inventory_with_an_unresolved_stored_view() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let options = Musq::new().filename(dir.path().join("search.db"));
    let writer = Connection::connect_with(&options.clone().create_if_missing(true)).await?;
    query(
        "CREATE VIRTUAL TABLE docs USING fts5(body);
           CREATE VIEW broken AS SELECT * FROM missing;",
    )
    .execute(&writer)
    .await?;
    writer.close().await?;
    let mut reader =
        SchemaCatalog::open_reader(&options.filename, SandboxLimits::default()).await?;
    let mut tx = reader.begin_with(TransactionBehavior::Deferred).await?;
    let catalog = SchemaCatalog::read(&mut tx).await?;
    assert_eq!(catalog.tables["docs_data"].kind, Kind::Shadow);
    assert_eq!(catalog.tables["docs"].columns.len(), 3);
    Ok(())
}

/// SQLite skips trigger compilation on read-only files. The physical
/// declarations still count toward the schema limit and must compare.
#[tokio::test]
async fn read_only_trigger_inventory_includes_keys_without_schema_rows() -> anyhow::Result<()> {
    use std::fmt::Write as _;

    let dir = tempfile::tempdir()?;
    let options = Musq::new().filename(dir.path().join("events.db"));
    let writer = Connection::connect_with(&options.clone().create_if_missing(true)).await?;
    let mut ddl = String::from("CREATE TABLE events(id INTEGER PRIMARY KEY) WITHOUT ROWID;");
    // sqlite_schema, events and its primary key consume three slots.
    for i in 0..5 {
        write!(
            ddl,
            "CREATE TRIGGER t{i} AFTER INSERT ON events BEGIN SELECT 1; END;"
        )?;
    }
    query(&ddl).execute(&writer).await?;
    let mut reader = SchemaCatalog::open_reader(
        &options.filename,
        SandboxLimits {
            schema_objects: 8,
            ..SandboxLimits::default()
        },
    )
    .await?;
    let mut tx = reader.begin_with(TransactionBehavior::Deferred).await?;
    let catalog = SchemaCatalog::read(&mut tx).await?;
    catalog.verify_ddl(DdlScope::Database, &ddl).await?;
    let changed = ddl.replacen("SELECT 1", "SELECT 2", 1);
    assert!(
        catalog
            .verify_ddl(DdlScope::Database, &changed)
            .await
            .is_err()
    );
    tx.rollback().await?;

    query("CREATE TRIGGER extra AFTER INSERT ON events BEGIN SELECT 1; END;")
        .execute(&writer)
        .await?;
    let mut tx = reader.begin_with(TransactionBehavior::Deferred).await?;
    assert!(matches!(
        SchemaCatalog::read(&mut tx).await,
        Err(Error::Sandbox(SandboxError::LimitExceeded(_)))
    ));
    Ok(())
}

/// Install malformed metadata with a separate writer. Never enable writable
/// schema on the hardened reader.
async fn malformed(script: &str) -> Result<SchemaCatalog> {
    let dir = tempfile::tempdir()?;
    let options = Musq::new().filename(dir.path().join("malformed.db"));
    let writer = Connection::connect_with(&options.clone().create_if_missing(true)).await?;
    query(script).execute(&writer).await?;
    writer.close().await?;
    let mut reader = Connection::connect_with(
        &options
            .read_only(true)
            .sandbox_limits(SandboxLimits::default()),
    )
    .await?;
    let mut tx = reader.begin_with(TransactionBehavior::Deferred).await?;
    SchemaCatalog::read(&mut tx).await
}

#[tokio::test]
async fn limits_include_non_sql_fields_and_orphan_autoindexes_are_refused() {
    let big_name = malformed(
        "CREATE TABLE t(x UNIQUE);
         PRAGMA writable_schema = ON;
         UPDATE sqlite_schema SET tbl_name=hex(zeroblob(40000)) WHERE type='index';",
    )
    .await;
    assert!(matches!(
        big_name,
        Err(Error::Sandbox(SandboxError::LimitExceeded(_)))
    ));
    let orphan = malformed(
        "CREATE TABLE t(x UNIQUE);
         PRAGMA writable_schema = ON;
         UPDATE sqlite_schema SET tbl_name='other' WHERE type='index';",
    )
    .await;
    assert!(matches!(
        orphan,
        Err(Error::Sandbox(SandboxError::Rejected(_)))
    ));
}

#[tokio::test]
async fn refuses_wrong_object_kind_before_connecting_virtual_tables() {
    let script = "CREATE VIRTUAL TABLE shapes USING rtree(id, lo, hi);
         PRAGMA writable_schema = ON;
         UPDATE sqlite_schema SET type='view' WHERE name='shapes';";
    // The bundled SQLite rejects inconsistent view metadata during open.
    assert!(malformed(script).await.is_err());
    // It skips trigger rows entirely on read-only files. The inventory must
    // still check the declaration before inspecting any virtual table.
    let wrong_kind = malformed(&script.replace("'view'", "'trigger'")).await;
    assert!(matches!(
        wrong_kind,
        Err(Error::Sandbox(SandboxError::Rejected(
            SandboxRejection::Surface
        )))
    ));
}

#[tokio::test]
async fn requires_hardened_setup_and_unchanged_trust() -> Result<()> {
    let mut plain = Connection::connect_with(&Musq::new()).await?;
    let mut tx = plain.begin_with(TransactionBehavior::Deferred).await?;
    assert!(SchemaCatalog::read(&mut tx).await.is_err());
    let mut hardened =
        Connection::connect_with(&Musq::new().sandbox_limits(SandboxLimits::default())).await?;
    query("PRAGMA trusted_schema=ON").execute(&hardened).await?;
    let mut tx = hardened.begin_with(TransactionBehavior::Deferred).await?;
    assert!(SchemaCatalog::read(&mut tx).await.is_err());
    Ok(())
}

#[tokio::test]
async fn verifies_with_source_trigger_step_limit() -> Result<()> {
    let limits = SandboxLimits {
        trigger_steps: 9,
        ..SandboxLimits::default()
    };
    let mut scratch = Connection::connect_with(&Musq::new().sandbox_limits(limits)).await?;
    let ddl = format!(
        "CREATE TABLE t(x); CREATE TRIGGER log AFTER INSERT ON t BEGIN {} END;",
        "SELECT 1;".repeat(9)
    );
    query(&ddl).execute(&scratch).await?;
    let mut tx = scratch.begin_with(TransactionBehavior::Deferred).await?;
    let catalog = SchemaCatalog::read(&mut tx).await?;
    catalog.verify_ddl(DdlScope::Database, &ddl).await?;
    tx.set_limit(SqliteLimit::Attached, 1).await?;
    assert!(SchemaCatalog::read(&mut tx).await.is_err());
    Ok(())
}

#[tokio::test]
async fn default_surface_excludes_storage_and_reserved_names() -> Result<()> {
    let catalog = read(&format!(
        "{CREATE_MODULES_TABLE_SQL};
         CREATE TABLE items(id INTEGER PRIMARY KEY AUTOINCREMENT, n INTEGER, doubled AS (n*2));
         CREATE VIEW saved AS SELECT * FROM items;
         CREATE VIRTUAL TABLE docs USING fts5(body);
         CREATE TABLE JSON_Each(value);
         ANALYZE;"
    ))
    .await?;
    let surface = catalog.default_surface()?;
    assert_eq!(surface.allowed_views, ["items"]);
    for hidden in [
        "_musq_modules",
        "sqlite_stat1",
        "sqlite_sequence",
        "saved",
        "docs",
        "docs_data",
        "JSON_Each",
    ] {
        assert!(surface.select(&[hidden]).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn immutable_catalog_preserves_a_standalone_wal_file() -> anyhow::Result<()> {
    use std::fs;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.db");
    let writer = Connection::connect_with(
        &Musq::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(JournalMode::Wal),
    )
    .await?;
    query("CREATE TABLE evidence(id INTEGER PRIMARY KEY)")
        .execute(&writer)
        .await?;
    writer.close().await?;
    let before = fs::read(&path)?;
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    let limits = SandboxLimits::ordinary_file();
    let mut reader = SchemaCatalog::open_immutable_reader(&path, limits).await?;
    let mut tx = reader.begin().await?;
    let catalog = SchemaCatalog::read(&mut tx).await?;
    assert!(catalog.tables.contains_key("evidence"));
    assert_eq!(catalog.limits, limits);
    assert!(query("DROP TABLE evidence").execute(&*tx).await.is_err());
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    tx.rollback().await?;
    reader.close().await?;
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    assert_eq!(fs::read(&path)?, before);
    Ok(())
}

#[tokio::test]
async fn immutable_catalog_refuses_either_sidecar_before_open() -> anyhow::Result<()> {
    use std::fs;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.db");
    fs::write(&path, [])?;
    for name in ["archive.db-wal", "archive.db-shm"] {
        let sidecar = dir.path().join(name);
        fs::write(&sidecar, b"untouched")?;
        let result = SchemaCatalog::open_immutable_reader(&path, SandboxLimits::default()).await;
        assert!(matches!(result, Err(Error::Configuration(_))));
        assert_eq!(fs::read(&sidecar)?, b"untouched");
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        fs::remove_file(sidecar)?;
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn immutable_catalog_checks_the_target_of_a_symbolic_link() -> anyhow::Result<()> {
    use std::{fs, os::unix::fs::symlink};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.db");
    let alias = dir.path().join("link.db");
    fs::write(&path, [])?;
    fs::write(dir.path().join("archive.db-wal"), [])?;
    symlink(&path, &alias)?;
    let result = SchemaCatalog::open_immutable_reader(&alias, SandboxLimits::default()).await;
    assert!(matches!(result, Err(Error::Configuration(_))));
    Ok(())
}
