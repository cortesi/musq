//! End-to-end slow-query and full-table scan telemetry tests.

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fmt,
        mem::take,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use log::LevelFilter;
    use musq::{Connection, Musq, query, query_scalar};
    use tracing::{
        Event, Level, Metadata, Subscriber,
        field::{Field, Visit},
        span::{Attributes, Id, Record},
        subscriber::set_global_default,
    };

    /// Captured tracing event on the `query` target.
    #[derive(Clone, Debug)]
    struct CapturedEvent {
        /// Emitted tracing level.
        level: Level,
        /// Event target.
        target: String,
        /// Recorded field values keyed by field name.
        fields: HashMap<String, String>,
    }

    /// Global subscriber capturing `target = "query"` events from worker
    /// threads.
    #[derive(Clone, Default)]
    struct QueryCapturingSubscriber {
        /// Captured events in emission order.
        events: Arc<Mutex<Vec<CapturedEvent>>>,
    }

    impl QueryCapturingSubscriber {
        /// Return and clear captured `query` events.
        fn take_events(&self) -> Vec<CapturedEvent> {
            let mut guard = self.events.lock().unwrap();
            take(&mut *guard)
        }
    }

    /// Visitor recording event fields into a string map.
    struct FieldVisitor<'a> {
        /// Destination map.
        fields: &'a mut HashMap<String, String>,
    }

    impl Visit for FieldVisitor<'_> {
        fn record_u64(&mut self, field: &Field, value: u64) {
            self.fields
                .insert(field.name().to_owned(), value.to_string());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.fields
                .insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    impl Subscriber for QueryCapturingSubscriber {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() == "query"
        }

        fn new_span(&self, _attrs: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            if event.metadata().target() != "query" {
                return;
            }
            let mut fields = HashMap::new();
            let mut visitor = FieldVisitor {
                fields: &mut fields,
            };
            event.record(&mut visitor);
            self.events.lock().unwrap().push(CapturedEvent {
                level: *event.metadata().level(),
                target: event.metadata().target().to_owned(),
                fields,
            });
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    #[tokio::test]
    async fn fullscan_warns_with_statement_stats_while_indexed_lookup_is_silent()
    -> anyhow::Result<()> {
        let subscriber = QueryCapturingSubscriber::default();
        set_global_default(subscriber.clone()).expect("install query capturing subscriber");

        let mut conn = Connection::connect_with(
            &Musq::new()
                .log_statements(LevelFilter::Off)
                .log_slow_statements(LevelFilter::Warn, Duration::from_secs(60))
                .log_slow_fullscans(Some(500)),
        )
        .await?;

        query("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
            .execute(&conn)
            .await?;
        let tx = conn.begin().await?;
        for i in 0..800_i64 {
            query("INSERT INTO items (id, label) VALUES (?, ?)")
                .bind(i)
                .bind(format!("row-{i}"))
                .execute(&tx)
                .await?;
        }
        tx.commit().await?;
        drop(subscriber.take_events());

        // Fast indexed primary-key lookup must not trigger a WARN event.
        let found: String = query_scalar("SELECT label FROM items WHERE id = ?")
            .bind(42_i64)
            .fetch_one(&conn)
            .await?;
        assert_eq!(found, "row-42");
        // Barrier on the FIFO worker so the preceding QueryLogger has dropped.
        assert!(conn.is_autocommit().await?);
        assert!(
            subscriber.take_events().is_empty(),
            "indexed lookup should not emit slow/fullscan warnings"
        );

        // Unindexed full-table scan exceeds the 500-step threshold and emits a
        // WARN event containing db.statement and StatementStats counters.
        let sql = "SELECT COUNT(*) FROM items WHERE label = 'row-799' ORDER BY 1";
        let count: i64 = query_scalar(sql).fetch_one(&conn).await?;
        assert_eq!(count, 1);
        // Barrier on the FIFO worker so QueryLogger::drop has emitted its
        // event.
        assert!(conn.is_autocommit().await?);

        let events = subscriber.take_events();
        assert_eq!(
            events.len(),
            1,
            "expected one fullscan WARN event: {events:?}"
        );
        let event = &events[0];
        assert_eq!(event.target, "query");
        assert_eq!(event.level, Level::WARN);
        assert!(
            event
                .fields
                .get("db.statement")
                .is_some_and(|stmt| stmt.contains(sql)),
            "expected db.statement to contain SQL, got {:?}",
            event.fields
        );
        let fullscan_steps: u64 = event
            .fields
            .get("fullscan_steps")
            .expect("fullscan_steps field")
            .parse()?;
        let vm_steps: u64 = event
            .fields
            .get("vm_steps")
            .expect("vm_steps field")
            .parse()?;
        assert!(
            fullscan_steps >= 500,
            "expected fullscan_steps >= 500, got {fullscan_steps}"
        );
        assert!(vm_steps > 0, "expected vm_steps > 0, got {vm_steps}");
        assert!(event.fields.contains_key("autoindex_rows"));
        assert!(event.fields.contains_key("sorts"));

        conn.close().await?;
        assert_slow_commit_and_wal_checkpoint_warn(&subscriber).await?;
        Ok(())
    }

    async fn assert_slow_commit_and_wal_checkpoint_warn(
        subscriber: &QueryCapturingSubscriber,
    ) -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let wal_pool = Musq::new()
            .create_if_missing(true)
            .journal_mode(musq::JournalMode::Wal)
            .max_connections(1)
            .log_statements(LevelFilter::Off)
            .log_slow_statements(LevelFilter::Warn, Duration::ZERO)
            .open(wal_dir.path().join("slow-commit.sqlite"))
            .await?;
        query("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            .execute(&wal_pool)
            .await?;
        drop(subscriber.take_events());

        let mut wal_conn = wal_pool.acquire().await?;
        let tx = wal_conn.begin().await?;
        query("INSERT INTO t VALUES (1)").execute(&tx).await?;
        tx.commit().await?;
        wal_conn
            .wal_checkpoint(Some("main"), musq::WalCheckpointMode::Truncate)
            .await?;
        drop(wal_conn);
        let commit_events = subscriber.take_events();
        assert!(
            commit_events.iter().any(|ev| {
                ev.level == Level::WARN
                    && ev
                        .fields
                        .get("summary")
                        .is_some_and(|stmt| stmt.contains("COMMIT"))
            }),
            "expected slow COMMIT WARN event, got {commit_events:?}"
        );
        assert!(
            commit_events.iter().any(|ev| {
                ev.level == Level::WARN
                    && ev
                        .fields
                        .get("summary")
                        .is_some_and(|stmt| stmt.contains("PRAGMA wal_checkpoint(TRUNCATE)"))
            }),
            "expected slow wal_checkpoint WARN event, got {commit_events:?}"
        );
        wal_pool.close().await;
        Ok(())
    }
}
