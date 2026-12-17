//! Documentation snippets used by the README.

#![allow(
    dead_code,
    unused_variables,
    reason = "the README shows types and bindings that the snippets do not use"
)]

/// Demonstrate opening a database with options.
async fn open() -> musq::Result<()> {
    // snips-start: open
    use musq::{JournalMode, Musq};

    let pool = Musq::new()
        .max_connections(10)
        .create_if_missing(true)
        .journal_mode(JournalMode::Wal)
        .open("app.db")
        .await?;
    // snips-end
    Ok(())
}

/// Demonstrate SQL query macros.
async fn sql() -> musq::Result<()> {
    use musq::Musq;
    let pool = Musq::new().open_in_memory().await?;
    setup_users(&pool).await?;

    {
        // snips-start: sql_basic
        use musq::{FromRow, sql, sql_as};

        #[derive(FromRow, Debug)]
        struct User {
            id: i32,
            name: String,
        }

        let id = 1;
        let name = "Bob";

        sql!("INSERT INTO users (id, name) VALUES ({id}, {name})")?
            .execute(&pool)
            .await?;

        let user: User = sql_as!("SELECT id, name FROM users WHERE id = {id}")?
            .fetch_one(&pool)
            .await?;
        // snips-end

        // snips-start: sql_in
        let table_name = "users";
        let user_ids = vec![1, 2, 3];
        let columns = ["id", "name"];

        let users: Vec<User> = sql_as!(
            "SELECT {idents:columns} FROM {ident:table_name} WHERE id IN ({values:user_ids})"
        )?
        .fetch_all(&pool)
        .await?;
        // snips-end
    }

    Ok(())
}

/// Demonstrate value helpers and macros.
async fn values() -> musq::Result<()> {
    use musq::{FromRow, Musq, sql, values};
    // snips-start: values-null
    async fn add_user(pool: &musq::Pool, name: &str, phone: Option<String>) -> musq::Result<()> {
        let user_data = values! {
            "name": name,
            "phone": phone,      // Option: None encodes as NULL
            "email": musq::Null, // untyped NULL literal
        }?;
        sql!("INSERT INTO users {insert:user_data}")?
            .execute(pool)
            .await?;
        Ok(())
    }
    // snips-end
    let pool = Musq::new().open_in_memory().await?;
    setup_users(&pool).await?;
    musq::query("CREATE TABLE events (id INTEGER PRIMARY KEY, updated_at TEXT, payload BLOB)")
        .execute(&pool)
        .await?;

    {
        // snips-start: values-expr
        use musq::expr;
        let changes = values! {
            "updated_at": expr::now_rfc3339_utc(),
            "payload": expr::jsonb(r#"{"event":"hello"}"#),
        }?;

        sql!("UPDATE events SET {set:changes} WHERE id = 1")?
            .execute(&pool)
            .await?;
        // snips-end
    }

    {
        #[derive(FromRow, Debug)]
        struct User {
            id: i32,
            name: String,
        }

        // snips-start: values
        use musq::{QueryBuilder, Values, sql, sql_as, values};

        let user_data = values! { "id": 1, "name": "Alice", "status": "active" }?;

        sql!("INSERT INTO users {insert:user_data}")?
            .execute(&pool)
            .await?;

        let changes = Values::new()
            .val("name", "Alicia")?
            .val("status", "inactive")?;

        sql!("UPDATE users SET {set:changes} WHERE id = 1")?
            .execute(&pool)
            .await?;

        let filters = values! { "status": "inactive" }?;
        let user: User = sql_as!("SELECT id, name FROM users WHERE {where:filters}")?
            .fetch_one(&pool)
            .await?;

        let upsert = values! { "id": 1, "name": "Alicia", "status": "active" }?;
        sql!(
            "INSERT INTO users {insert:upsert} ON CONFLICT(id) DO UPDATE SET {upsert:upsert, exclude: id}"
        )?
        .execute(&pool)
        .await?;

        let runtime_values = Values::new()
            .val("id", 1)?
            .val("name", "Alice")?
            .val("status", "active")?;
        let mut builder = QueryBuilder::new();
        builder.push_sql("INSERT INTO users ");
        builder.push_insert(&runtime_values)?;
        builder.push_sql(" ON CONFLICT(id) DO UPDATE SET ");
        builder.push_upsert(&runtime_values, &["id"])?;
        builder.build().execute(&pool).await?;
        // snips-end
    }

    add_user(&pool, "Carol", Some("555-0100".to_string())).await?;

    Ok(())
}

/// Demonstrate transactions.
async fn transactions() -> musq::Result<()> {
    use musq::{Musq, sql};
    let pool = Musq::new().open_in_memory().await?;
    setup_users(&pool).await?;

    let id = 1;
    let name = "Alice";

    // snips-start: transaction
    let tx = pool.begin().await?;
    sql!("INSERT INTO users (id, name) VALUES ({id}, {name})")?
        .execute(&tx)
        .await?;
    tx.commit().await?;
    // snips-end

    // Reset so the closure snippet can reuse id 1.
    musq::query("DELETE FROM users").execute(&pool).await?;

    let name = "Alice";
    // snips-start: transaction_closure
    pool.transaction(async |tx| {
        sql!("INSERT INTO users (id, name) VALUES (1, {name})")?
            .execute(&*tx)
            .await?;
        Ok::<_, musq::Error>(())
    })
    .await?;
    // snips-end

    Ok(())
}

/// Demonstrate derive macros for types.
fn derives() {
    use musq::FromRow;

    // snips-start: text_enum
    #[derive(musq::Codec, Debug, PartialEq)]
    enum Status {
        Open,
        Closed,
    }
    // snips-end

    // snips-start: num_enum
    #[derive(musq::Codec, Debug, PartialEq)]
    #[musq(repr = "i32")]
    enum Priority {
        Low = 1,
        Medium = 2,
        High = 3,
    }
    // snips-end

    // snips-start: newtype
    #[derive(musq::Codec, Debug, PartialEq)]
    struct UserId(i32);
    // snips-end

    // snips-start: checked_newtype
    #[derive(musq::Codec, Debug, PartialEq)]
    #[musq(try_from = "String")]
    struct CheckedUserId(String);

    impl TryFrom<String> for CheckedUserId {
        type Error = &'static str;

        fn try_from(value: String) -> Result<Self, Self::Error> {
            value
                .starts_with("user-")
                .then_some(Self(value))
                .ok_or("invalid user ID")
        }
    }
    // snips-end

    #[cfg(feature = "json")]
    // snips-start: json
    #[derive(musq::Json, serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    struct Metadata {
        tags: Vec<String>,
        version: i32,
    }
    // snips-end

    // snips-start: flatten
    #[derive(FromRow)]
    struct Address {
        street: String,
        city: String,
    }

    #[derive(FromRow)]
    struct User {
        id: i32,
        // Reads the `street` and `city` columns.
        #[musq(flatten)]
        address: Address,
        // Reads `billing_street` and `billing_city`; None iff both are NULL.
        #[musq(flatten, prefix = "billing_")]
        billing: Option<Address>,
    }
    // snips-end
}

/// Create the `users` table assumed by the README snippets.
async fn setup_users(pool: &musq::Pool) -> musq::Result<()> {
    musq::query(
        "CREATE TABLE users (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            phone TEXT,
            email TEXT,
            status TEXT
        )",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Main entry point for running snippet examples locally.
#[tokio::main(flavor = "current_thread")]
async fn main() -> musq::Result<()> {
    sql().await?;
    values().await?;
    transactions().await?;
    derives();
    println!("README snippets executed successfully.");
    Ok(())
}
