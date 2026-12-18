//! Query logging behavior tests.

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

use log::LevelFilter;
use tracing::{
    Event, Level, Metadata, Subscriber, dispatcher,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};

use super::{DEFAULT_SLOW_FULLSCAN_STEPS, LogSettings, QueryLogger};
use crate::StatementStats;

#[derive(Clone, Default)]
struct CapturingSubscriber {
    events: Arc<Mutex<Vec<CapturedEvent>>>,
}

#[derive(Clone, Debug)]
struct CapturedEvent {
    level: Level,
    fields: HashMap<String, String>,
}

impl CapturingSubscriber {
    fn events(&self) -> Vec<CapturedEvent> {
        self.events.lock().unwrap().clone()
    }
}

struct FieldVisitor<'a> {
    fields: &'a mut HashMap<String, String>,
}

impl<'a> Visit for FieldVisitor<'a> {
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.fields
            .insert(field.name().to_string(), format!("{value:?}"));
    }
}

impl Subscriber for CapturingSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _attrs: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = HashMap::new();
        let mut visitor = FieldVisitor {
            fields: &mut fields,
        };
        event.record(&mut visitor);
        self.events.lock().unwrap().push(CapturedEvent {
            level: *event.metadata().level(),
            fields,
        });
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

#[test]
fn logs_at_statements_level() {
    let subscriber = CapturingSubscriber::default();
    let dispatch = dispatcher::Dispatch::new(subscriber.clone());
    let _guard = dispatcher::set_default(&dispatch);

    let mut settings = LogSettings::default();
    settings.log_statements(LevelFilter::Info);
    settings.log_slow_statements(LevelFilter::Warn, Duration::from_secs(60));

    let mut logger = QueryLogger::new("SELECT 1", settings);
    logger.inc_rows_returned();
    logger.inc_rows_affected(2);
    drop(logger);
    drop(_guard);

    let events = subscriber.events();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.level, Level::INFO);
    assert_eq!(event.fields.get("rows_returned").unwrap(), "1");
    assert_eq!(event.fields.get("rows_affected").unwrap(), "2");
}

#[test]
fn logs_at_slow_level() {
    let subscriber = CapturingSubscriber::default();
    let dispatch = dispatcher::Dispatch::new(subscriber.clone());
    let _guard = dispatcher::set_default(&dispatch);

    let mut settings = LogSettings::default();
    settings.log_statements(LevelFilter::Info);
    settings.log_slow_statements(LevelFilter::Warn, Duration::from_millis(0));

    let mut logger = QueryLogger::new("UPDATE foo", settings);
    logger.inc_rows_affected(5);
    drop(logger);
    drop(_guard);

    let events = subscriber.events();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.level, Level::WARN);
    assert_eq!(event.fields.get("rows_affected").unwrap(), "5");
}

#[test]
fn logs_raw_sql_when_summary_is_truncated() {
    let subscriber = CapturingSubscriber::default();
    let dispatch = dispatcher::Dispatch::new(subscriber.clone());
    let _guard = dispatcher::set_default(&dispatch);

    let mut settings = LogSettings::default();
    settings.log_statements(LevelFilter::Info);
    settings.log_slow_statements(LevelFilter::Warn, Duration::from_secs(60));

    let sql = "SELECT a, b, c, d FROM items WHERE a = 1";
    drop(QueryLogger::new(sql, settings));
    drop(_guard);

    let events = subscriber.events();
    assert_eq!(events.len(), 1);
    let statement = events[0].fields.get("db.statement").unwrap();
    assert!(
        statement.contains(sql),
        "expected raw SQL in db.statement, got {statement}"
    );
}

#[test]
fn logs_statement_stats_on_slow_and_normal_events() {
    let subscriber = CapturingSubscriber::default();
    let dispatch = dispatcher::Dispatch::new(subscriber.clone());
    let _guard = dispatcher::set_default(&dispatch);

    let mut settings = LogSettings::default();
    settings.log_statements(LevelFilter::Info);
    settings.log_slow_statements(LevelFilter::Warn, Duration::from_secs(60));

    let mut logger = QueryLogger::new("SELECT a, b, c, d FROM items WHERE a = 1", settings);
    logger.inc_rows_returned();
    logger.add_stats(StatementStats {
        vm_steps: 420,
        fullscan_steps: 12,
        sorts: 2,
        autoindex_rows: 7,
        reprepares: 0,
        memory_bytes: 1024,
    });
    drop(logger);
    drop(_guard);

    let events = subscriber.events();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.level, Level::INFO);
    assert_eq!(event.fields.get("fullscan_steps").unwrap(), "12");
    assert_eq!(event.fields.get("vm_steps").unwrap(), "420");
    assert_eq!(event.fields.get("autoindex_rows").unwrap(), "7");
    assert_eq!(event.fields.get("sorts").unwrap(), "2");
}

#[test]
fn promotes_fullscan_above_threshold_to_slow_level() {
    let subscriber = CapturingSubscriber::default();
    let dispatch = dispatcher::Dispatch::new(subscriber.clone());
    let _guard = dispatcher::set_default(&dispatch);

    let mut settings = LogSettings::default();
    assert_eq!(
        settings.slow_statements_fullscan_steps,
        Some(DEFAULT_SLOW_FULLSCAN_STEPS)
    );
    settings.log_statements(LevelFilter::Off);
    settings.log_slow_statements(LevelFilter::Warn, Duration::from_secs(60));

    let sql = "SELECT id, body, kind, state FROM events WHERE body LIKE '%needle%'";
    let mut logger = QueryLogger::new(sql, settings);
    logger.inc_rows_returned();
    logger.add_stats(StatementStats {
        vm_steps: 250_000,
        fullscan_steps: DEFAULT_SLOW_FULLSCAN_STEPS,
        sorts: 1,
        autoindex_rows: 300,
        reprepares: 0,
        memory_bytes: 4096,
    });
    drop(logger);
    drop(_guard);

    let events = subscriber.events();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.level, Level::WARN);
    assert_eq!(
        event.fields.get("fullscan_steps").unwrap(),
        &DEFAULT_SLOW_FULLSCAN_STEPS.to_string()
    );
    assert_eq!(event.fields.get("vm_steps").unwrap(), "250000");
    assert_eq!(event.fields.get("autoindex_rows").unwrap(), "300");
    assert_eq!(event.fields.get("sorts").unwrap(), "1");
    assert!(event.fields.get("db.statement").unwrap().contains(sql));
}

#[test]
fn fast_indexed_query_below_fullscan_threshold_does_not_warn() {
    let subscriber = CapturingSubscriber::default();
    let dispatch = dispatcher::Dispatch::new(subscriber.clone());
    let _guard = dispatcher::set_default(&dispatch);

    let mut settings = LogSettings::default();
    settings.log_statements(LevelFilter::Off);
    settings.log_slow_statements(LevelFilter::Warn, Duration::from_secs(60));

    let mut logger = QueryLogger::new("SELECT id FROM items WHERE id = ?", settings);
    logger.inc_rows_returned();
    logger.add_stats(StatementStats {
        vm_steps: 24,
        fullscan_steps: 0,
        sorts: 0,
        autoindex_rows: 0,
        reprepares: 0,
        memory_bytes: 512,
    });
    drop(logger);

    let mut below = QueryLogger::new("SELECT id FROM small_items", settings);
    below.add_stats(StatementStats {
        vm_steps: 100_000,
        fullscan_steps: DEFAULT_SLOW_FULLSCAN_STEPS - 1,
        sorts: 0,
        autoindex_rows: 0,
        reprepares: 0,
        memory_bytes: 512,
    });
    drop(below);
    drop(_guard);

    assert!(subscriber.events().is_empty());
}

#[test]
fn fullscan_promotion_can_be_disabled() {
    let subscriber = CapturingSubscriber::default();
    let dispatch = dispatcher::Dispatch::new(subscriber.clone());
    let _guard = dispatcher::set_default(&dispatch);

    let mut settings = LogSettings::default();
    settings.log_statements(LevelFilter::Off);
    settings.log_slow_statements(LevelFilter::Warn, Duration::from_secs(60));
    settings.log_slow_fullscans(None);

    let mut logger = QueryLogger::new("SELECT * FROM huge_table", settings);
    logger.add_stats(StatementStats {
        vm_steps: 1_000_000,
        fullscan_steps: DEFAULT_SLOW_FULLSCAN_STEPS * 10,
        sorts: 0,
        autoindex_rows: 0,
        reprepares: 0,
        memory_bytes: 0,
    });
    drop(logger);
    drop(_guard);

    assert!(subscriber.events().is_empty());
}
