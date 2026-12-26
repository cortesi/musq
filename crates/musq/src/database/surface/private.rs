//! Temporary, indexed host data for private view dependencies.

use std::{
    mem::size_of,
    sync::{Arc, Mutex, PoisonError},
};

use blake3::Hasher;
use futures_core::future::BoxFuture;

use super::invalid;
use crate::{
    ActionCode, AuthResult, Connection, Result, SandboxWork, Value, WorkReservation,
    quote_identifier, sql_tokens, sqlite::connection::worker::WorkerSession,
};

/// A declaration owns the loader. A fresh reader owns the rows.
#[derive(Clone)]
pub(in crate::database) struct PrivateTable {
    /// Name reported by SQLite.
    pub name: String,
    /// Original DDL for setup and selection identity.
    pub ddl: String,
    /// Required input types, in insertion order.
    columns: Vec<Column>,
    /// Supply rows while the pinned snapshot is active.
    pub load: Loader,
}

/// A host reads storage and supplies rows without issuing writes.
pub(super) type Loader = Arc<
    dyn for<'a> Fn(
            &'a Connection,
            &'a SandboxWork,
            &'a mut PrivateRows,
        ) -> BoxFuture<'a, Result<()>>
        + Send
        + Sync,
>;

/// Data class allowed in one private column.
#[derive(Clone, PartialEq, Eq)]
struct Column {
    /// Uppercase SQLite type.
    ty: String,
    /// A primary key must always have an explicit value.
    required: bool,
}

/// Parser for the small subset of SQLite DDL that defines private indexes.
/// SQLite also validates the complete statement, column types and constraints.
struct Ddl<'a> {
    /// Token text with whitespace and comments removed.
    tokens: &'a [&'a str],
}

impl Ddl<'_> {
    /// Consume the next keyword or punctuation.
    fn take(&mut self, expected: &str) -> bool {
        if self
            .tokens
            .first()
            .is_some_and(|t| t.eq_ignore_ascii_case(expected))
        {
            self.tokens = &self.tokens[1..];
            return true;
        }
        false
    }

    /// Require a specific token.
    fn expect(&mut self, expected: &str) -> Result<()> {
        self.take(expected).then_some(()).ok_or_else(invalid)
    }

    /// SQLite checks that this token is a valid identifier.
    fn name(&mut self) -> Result<()> {
        let (_, rest) = self.tokens.split_first().ok_or_else(invalid)?;
        self.tokens = rest;
        Ok(())
    }

    /// A primary or unique constraint.
    fn key(&mut self) -> Result<bool> {
        if self.take("PRIMARY") {
            self.expect("KEY")?;
            Ok(true)
        } else {
            Ok(self.take("UNIQUE"))
        }
    }

    /// A column definition or a table-wide key.
    fn term(&mut self) -> Result<()> {
        if self.key()? {
            self.expect("(")?;
            self.name()?;
            while self.take(",") {
                self.name()?;
            }
            return self.expect(")");
        }
        self.name()?;
        if !["TEXT", "INTEGER", "INT", "REAL", "BLOB"]
            .iter()
            .any(|ty| self.take(ty))
        {
            return Err(invalid());
        }
        loop {
            if self.take("NOT") {
                self.expect("NULL")?;
            } else if !self.key()? {
                return Ok(());
            }
        }
    }

    /// Only direct table declarations. Even EXPLAIN or IF NOT EXISTS could
    /// otherwise hide an unsuccessful creation.
    fn check(&mut self) -> Result<()> {
        self.expect("CREATE")?;
        if !self.take("TEMP") {
            self.expect("TEMPORARY")?;
        }
        self.expect("TABLE")?;
        self.name()?;
        self.expect("(")?;
        self.term()?;
        while self.take(",") {
            self.term()?;
        }
        self.expect(")")?;
        loop {
            if self.take("WITHOUT") {
                self.expect("ROWID")?;
            } else if !self.take("STRICT") {
                break;
            }
            if !self.take(",") {
                break;
            }
        }
        self.take(";");
        self.tokens.is_empty().then_some(()).ok_or_else(invalid)
    }
}

/// Restrict the statement to TEMP table creation and its implicit indexes.
fn create(session: &mut WorkerSession, sql: &str) -> Result<(String, Vec<Column>)> {
    let tokens = sql_tokens(sql)
        .map(|t| t.map(|t| t.text))
        .collect::<Result<Vec<_>>>()?;
    Ddl { tokens: &tokens }.check()?;
    let table = Arc::new(Mutex::new(None::<String>));
    let capture = Arc::clone(&table);
    session.set_authorizer_sync(Box::new(move |action, name, _, db, _| {
        if db != Some("temp") {
            return AuthResult::Deny;
        }
        let mut created = capture.lock().unwrap_or_else(PoisonError::into_inner);
        match action {
            ActionCode::CreateTempTable if created.is_none() => *created = name.map(str::to_owned),
            ActionCode::CreateTempIndex => (),
            ActionCode::Read if created.as_deref() == name => (),
            ActionCode::Insert | ActionCode::Update | ActionCode::Read
                if name == Some("sqlite_temp_master") => {}
            _ => return AuthResult::Deny,
        }
        AuthResult::Ok
    }))?;
    let result = session.exec_sync(sql);
    session.clear_authorizer_sync()?;
    result?;
    let name = table
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .ok_or_else(invalid)?;
    let mut columns = vec![];
    session.query_oneshot_sync(
        &format!("PRAGMA temp.table_info({})", quote_identifier(&name)),
        |stmt| {
            while stmt.step()? {
                columns.push(Column {
                    ty: stmt.column_str(2)?.to_ascii_uppercase(),
                    required: stmt.column_int64(3) != 0 || stmt.column_int64(5) != 0,
                });
            }
            Ok(())
        },
    )?;
    if columns.is_empty() {
        return Err(invalid());
    }
    Ok((name, columns))
}

impl PrivateTable {
    /// Probe the exact DDL before opening any file.
    pub(super) fn new(ddl: String, load: Loader) -> Result<Self> {
        let (name, columns) = create(&mut WorkerSession::temporary()?, &ddl)?;
        Ok(Self {
            name,
            ddl,
            columns,
            load,
        })
    }

    /// Allocate a fresh buffer for a single session.
    pub(in crate::database) fn rows(&self, work: &SandboxWork) -> PrivateRows {
        let mut digest = Hasher::new();
        field(&mut digest, self.name.as_bytes());
        field(&mut digest, self.ddl.as_bytes());
        PrivateRows {
            columns: self.columns.clone(),
            work: work.clone(),
            data: vec![],
            digest,
            invalid: false,
        }
    }

    /// Insert the validated values with one prepared statement. Drop every
    /// reserved row as soon as SQLite has consumed it.
    pub(in crate::database) fn install(
        &self,
        session: &mut WorkerSession,
        rows: PrivateRows,
    ) -> Result<[u8; 32]> {
        if rows.invalid || create(session, &self.ddl)? != (self.name.clone(), self.columns.clone())
        {
            return Err(invalid());
        }
        let sql = format!(
            "INSERT INTO temp.{} VALUES ({})",
            quote_identifier(&self.name),
            vec!["?"; self.columns.len()].join(",")
        );
        session.query_oneshot_sync(&sql, |stmt| {
            for (row, _memory) in rows.data {
                rows.work.check()?;
                for (index, value) in row.iter().enumerate() {
                    value.bind(stmt, index + 1)?;
                }
                stmt.step()?;
                stmt.reset()?;
            }
            Ok(())
        })?;
        Ok(*rows.digest.finalize().as_bytes())
    }
}

/// A budgeted input buffer for one session's private table. Submit rows in
/// stable order so identical snapshots have identical selection identities.
pub struct PrivateRows {
    /// Columns from the trusted declaration.
    columns: Vec<Column>,
    /// Shared session budget.
    work: SandboxWork,
    /// Values retained only until setup finishes.
    data: Vec<(Vec<Value>, WorkReservation)>,
    /// Private content identity, including SQLite storage class.
    digest: Hasher,
    /// Do not allow a caller to swallow a rejected row and install partial
    /// data.
    invalid: bool,
}

/// Unambiguous length-prefixed encoding.
fn field(digest: &mut Hasher, bytes: &[u8]) {
    digest.update(&(bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
}

impl PrivateRows {
    /// Append a row in declared column order. Nulls require nullable columns.
    /// No SQLite coercion or automatic assignment of integer keys is allowed.
    pub fn push(&mut self, row: Vec<Value>) -> Result<()> {
        if self.invalid {
            return Err(invalid());
        }
        self.invalid = true;
        self.work.check()?;
        if row.len() != self.columns.len() {
            return Err(invalid());
        }
        let mut bytes = 0;
        for (column, value) in self.columns.iter().zip(&row) {
            let bits;
            let (class, payload): (u8, &[u8]) = match (column.ty.as_str(), value) {
                (_, Value::Null { .. }) if !column.required => (0, &[]),
                ("INT" | "INTEGER", Value::Integer { value, .. }) => {
                    bits = value.to_le_bytes();
                    (1, &bits)
                }
                ("REAL", Value::Double { value, .. }) if !value.is_nan() => {
                    bits = value.to_le_bytes();
                    (2, &bits)
                }
                ("TEXT", Value::Text { value, .. }) => (3, value.as_bytes()),
                ("BLOB", Value::Blob { value, .. }) => (4, value.as_ref()),
                _ => return Err(invalid()),
            };
            self.digest.update(&[class]);
            field(&mut self.digest, payload);
            bytes += payload.len();
        }
        self.work.charge_input(bytes as u64)?;
        let reserved = self.work.reserve(
            (bytes
                + row.capacity() * size_of::<Value>()
                + size_of::<(Vec<Value>, WorkReservation)>()) as u64,
        )?;
        self.data.push((row, reserved));
        self.invalid = false;
        Ok(())
    }
}
