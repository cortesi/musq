use std::{
    fmt::Debug,
    time::{Duration, Instant},
};

use log::LevelFilter;
use tracing::Level;

use crate::StatementStats;

/// Default full-table scan step count that promotes a query to the slow
/// statement log level even when wall-clock time is below the duration
/// threshold.
pub const DEFAULT_SLOW_FULLSCAN_STEPS: u64 = 50_000;

#[derive(Clone, Copy, Debug)]
/// Logging configuration for queries.
pub struct LogSettings {
    /// Log level for statements.
    pub statements_level: LevelFilter,
    /// Log level for slow statements.
    pub slow_statements_level: LevelFilter,
    /// Threshold for slow statements.
    pub slow_statements_duration: Duration,
    /// Optional `SQLITE_STMTSTATUS_FULLSCAN_STEP` threshold that also promotes
    /// a statement to `slow_statements_level`.
    pub slow_statements_fullscan_steps: Option<u64>,
}

impl Default for LogSettings {
    fn default() -> Self {
        Self {
            statements_level: LevelFilter::Debug,
            slow_statements_level: LevelFilter::Warn,
            slow_statements_duration: Duration::from_secs(1),
            slow_statements_fullscan_steps: Some(DEFAULT_SLOW_FULLSCAN_STEPS),
        }
    }
}

impl LogSettings {
    /// Configure statement logging level.
    pub fn log_statements(&mut self, level: LevelFilter) {
        self.statements_level = level;
    }

    /// Configure slow statement logging level and threshold.
    pub fn log_slow_statements(&mut self, level: LevelFilter, duration: Duration) {
        self.slow_statements_level = level;
        self.slow_statements_duration = duration;
    }

    /// Configure the full-table scan step threshold for slow statement logging.
    /// Pass `None` to disable full-scan promotion.
    pub fn log_slow_fullscans(&mut self, steps: Option<u64>) {
        self.slow_statements_fullscan_steps = steps;
    }

    /// Returns `true` if any logging level is enabled.
    pub fn is_enabled(&self) -> bool {
        self.statements_level != LevelFilter::Off || self.slow_statements_level != LevelFilter::Off
    }
}

/// Map a `log` level filter to matching `log` and `tracing` levels.
fn private_level_filter_to_levels(filter: LevelFilter) -> Option<(Level, log::Level)> {
    let tracing_level = match filter {
        LevelFilter::Error => Some(Level::ERROR),
        LevelFilter::Warn => Some(Level::WARN),
        LevelFilter::Info => Some(Level::INFO),
        LevelFilter::Debug => Some(Level::DEBUG),
        LevelFilter::Trace => Some(Level::TRACE),
        LevelFilter::Off => None,
    };

    tracing_level.zip(filter.to_level())
}

/// Check whether tracing is enabled for the query target at the provided level.
fn tracing_enabled_for(level: Level) -> bool {
    match level {
        Level::ERROR => tracing::enabled!(target: "query", Level::ERROR),
        Level::WARN => tracing::enabled!(target: "query", Level::WARN),
        Level::INFO => tracing::enabled!(target: "query", Level::INFO),
        Level::DEBUG => tracing::enabled!(target: "query", Level::DEBUG),
        Level::TRACE => tracing::enabled!(target: "query", Level::TRACE),
    }
}

/// Structured payload for one emitted `query` tracing event.
struct QueryEvent<'a> {
    /// Short SQL summary line.
    summary: &'a str,
    /// Raw SQL payload when truncated in `summary`.
    sql: &'a str,
    /// Rows modified by the statement.
    rows_affected: u64,
    /// Rows yielded by the statement.
    rows_returned: u64,
    /// Wall-clock duration of the statement.
    elapsed: Duration,
    /// Accumulated SQLite statement counters.
    stats: StatementStats,
}

/// Emit a tracing event. `tracing::event!` needs a constant level.
macro_rules! emit_at {
    ($lvl:expr, $event:expr) => {
        tracing::event!(
            target: "query",
            $lvl,
            summary = $event.summary,
            db.statement = $event.sql,
            rows_affected = $event.rows_affected,
            rows_returned = $event.rows_returned,
            elapsed = ?$event.elapsed,
            fullscan_steps = $event.stats.fullscan_steps,
            vm_steps = $event.stats.vm_steps,
            autoindex_rows = $event.stats.autoindex_rows,
            sorts = $event.stats.sorts,
        )
    };
}

/// Emit a tracing event with a dynamically chosen log level.
fn emit_query_event(tracing_level: Level, event: &QueryEvent<'_>) {
    match tracing_level {
        Level::ERROR => emit_error(event),
        Level::WARN => emit_warn(event),
        Level::INFO => emit_info(event),
        Level::DEBUG => emit_debug(event),
        Level::TRACE => emit_trace(event),
    }
}

/// Emit an error-level query event.
fn emit_error(event: &QueryEvent<'_>) {
    emit_at!(Level::ERROR, event);
}

/// Emit a warn-level query event.
fn emit_warn(event: &QueryEvent<'_>) {
    emit_at!(Level::WARN, event);
}

/// Emit an info-level query event.
fn emit_info(event: &QueryEvent<'_>) {
    emit_at!(Level::INFO, event);
}

/// Emit a debug-level query event.
fn emit_debug(event: &QueryEvent<'_>) {
    emit_at!(Level::DEBUG, event);
}

/// Emit a trace-level query event.
fn emit_trace(event: &QueryEvent<'_>) {
    emit_at!(Level::TRACE, event);
}

/// Logger that tracks query execution statistics.
pub struct QueryLogger<'q> {
    /// SQL being executed.
    sql: &'q str,
    /// Count of rows returned.
    rows_returned: u64,
    /// Count of rows affected.
    rows_affected: u64,
    /// Accumulated SQLite statement counters.
    stats: StatementStats,
    /// Start time for the query.
    start: Instant,
    /// Logging settings in effect.
    settings: LogSettings,
}

impl<'q> QueryLogger<'q> {
    /// Create a new query logger.
    pub fn new(sql: &'q str, settings: LogSettings) -> Self {
        Self {
            sql,
            rows_returned: 0,
            rows_affected: 0,
            stats: StatementStats::default(),
            start: Instant::now(),
            settings,
        }
    }

    /// Increment the rows-returned counter.
    pub fn inc_rows_returned(&mut self) {
        self.rows_returned += 1;
    }

    /// Increment the rows-returned counter by `n`.
    pub fn inc_rows_returned_by(&mut self, n: u64) {
        self.rows_returned += n;
    }

    /// Increment the rows-affected counter.
    pub fn inc_rows_affected(&mut self, n: u64) {
        self.rows_affected += n;
    }

    /// Accumulate SQLite statement counters for this query.
    pub fn add_stats(&mut self, stats: StatementStats) {
        self.stats += stats;
    }

    /// Emit a log event for the completed query.
    fn finish(&self) {
        let elapsed = self.start.elapsed();
        let lvl = self.level_for_query(elapsed);

        let Some((tracing_level, log_level)) = private_level_filter_to_levels(lvl) else {
            return;
        };

        if !log_is_enabled(tracing_level, log_level) {
            return;
        }

        let (summary, sql) = self.build_log_payload();
        let event = QueryEvent {
            summary: summary.as_str(),
            sql: sql.as_str(),
            rows_affected: self.rows_affected,
            rows_returned: self.rows_returned,
            elapsed,
            stats: self.stats,
        };
        emit_query_event(tracing_level, &event);
    }

    /// Choose the logging level based on elapsed execution time and full-table
    /// scan steps.
    fn level_for_query(&self, elapsed: Duration) -> LevelFilter {
        let slow_duration = elapsed >= self.settings.slow_statements_duration;
        let slow_fullscan = self
            .settings
            .slow_statements_fullscan_steps
            .is_some_and(|threshold| self.stats.fullscan_steps >= threshold);
        if slow_duration || slow_fullscan {
            self.settings.slow_statements_level
        } else {
            self.settings.statements_level
        }
    }

    /// Build the summary line and optional raw SQL payload.
    fn build_log_payload(&self) -> (String, String) {
        let mut summary = parse_query_summary(self.sql);
        if summary != self.sql {
            summary.push_str(" …");
            (
                summary,
                format!(
                    "

{}
",
                    self.sql
                ),
            )
        } else {
            (summary, String::new())
        }
    }
}

impl Drop for QueryLogger<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Check if either the log or tracing subscriber is enabled at the given level.
fn log_is_enabled(tracing_level: Level, log_level: log::Level) -> bool {
    // The enabled level could be set from either tracing world or log world,
    // so check both to see if logging should be enabled for our level.
    log::log_enabled!(target: "query", log_level) || tracing_enabled_for(tracing_level)
}

/// Produce a short summary of a SQL statement for logging.
fn parse_query_summary(sql: &str) -> String {
    sql.split_whitespace()
        .take(4)
        .collect::<Vec<&str>>()
        .join(" ")
}

#[cfg(test)]
mod tests;
