//! Payload-free terminal Job throughput aggregates.
//!
//! This is intentionally derived from the durable Job projection rather than
//! process-local counters. A Console reconnect or daemon restart must not make
//! an operator-facing historical chart appear empty.

use rusqlite::{Connection, params};
use serde::Serialize;

use super::{Store, StoreError, now_ms};

/// One contiguous terminal-Job time bucket. It deliberately contains no Job
/// identifier, App identity, provider identity, error, or payload metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TelemetryBucket {
    pub started_at_ms: i64,
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub expired: u64,
}

/// Bounded, durable terminal-Job history for an operator presentation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TelemetryWindow {
    pub window_started_at_ms: i64,
    pub window_ends_at_ms: i64,
    pub bucket_width_ms: i64,
    pub buckets: Vec<TelemetryBucket>,
    pub reliability: Option<ReliabilityWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReliabilityWindow {
    pub window_started_at_ms: i64,
    pub window_ends_at_ms: i64,
    pub terminal: TerminalJobCounts,
    pub success_latency: SuccessLatency,
    pub reservations: ReservationBacklog,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TerminalJobCounts {
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub expired: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SuccessLatency {
    pub samples: u64,
    pub p95_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReservationBacklog {
    pub outstanding: u64,
    pub oldest_age_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct OperatorBudgetSummary {
    pub totals: BudgetUsageTotals,
    pub usage_by_app_provider: Vec<BudgetUsageGroup>,
    pub active_reservations: u64,
    pub reserved_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BudgetUsageGroup {
    pub app_id: String,
    pub provider: String,
    #[serde(flatten)]
    pub totals: BudgetUsageTotals,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BudgetUsageTotals {
    pub entries: u64,
    pub estimated_entries: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub amount_usd: f64,
}

impl Store {
    /// Returns fixed-width terminal-Job aggregates ending at the current
    /// wall-clock instant. `window_ms` and `bucket_width_ms` are bounded by
    /// the control-plane caller; zero or inverted values are rejected here as
    /// a second line of defense against accidental unbounded SQL work.
    pub fn telemetry_window(
        &self,
        window_ms: i64,
        bucket_width_ms: i64,
    ) -> Result<TelemetryWindow, StoreError> {
        telemetry_window_at(self, now_ms(), window_ms, bucket_width_ms)
    }

    /// Console usage cards need aggregate counts and cost, independent of the
    /// full ledger returned by the on-demand budget command.
    pub fn operator_budget_summary(&self) -> Result<OperatorBudgetSummary, StoreError> {
        let mut connection = self.observation_connection()?;
        let transaction = connection.transaction()?;
        let usage_by_app_provider = {
            let mut statement = transaction.prepare(
                "SELECT app_id, provider, COUNT(*), COUNT(CASE WHEN estimated != 0 THEN 1 END),
                        COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0),
                        COALESCE(SUM(total_tokens), 0), SUM(amount_usd)
                 FROM usage_ledger GROUP BY app_id, provider ORDER BY app_id, provider",
            )?;
            statement
                .query_map([], |row| {
                    let count = |index| row.get::<_, i64>(index).map(|value| value.max(0) as u64);
                    Ok(BudgetUsageGroup {
                        app_id: row.get(0)?,
                        provider: row.get(1)?,
                        totals: BudgetUsageTotals {
                            entries: count(2)?,
                            estimated_entries: count(3)?,
                            input_tokens: count(4)?,
                            output_tokens: count(5)?,
                            total_tokens: count(6)?,
                            amount_usd: row.get(7)?,
                        },
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut totals = BudgetUsageTotals::default();
        for group in &usage_by_app_provider {
            totals.entries += group.totals.entries;
            totals.estimated_entries += group.totals.estimated_entries;
            totals.input_tokens = totals
                .input_tokens
                .saturating_add(group.totals.input_tokens);
            totals.output_tokens = totals
                .output_tokens
                .saturating_add(group.totals.output_tokens);
            totals.total_tokens = totals
                .total_tokens
                .saturating_add(group.totals.total_tokens);
            totals.amount_usd += group.totals.amount_usd;
        }
        let (active_reservations, _, reserved_usd) = reservation_totals(&transaction)?;
        transaction.commit()?;
        Ok(OperatorBudgetSummary {
            totals,
            usage_by_app_provider,
            active_reservations,
            reserved_usd,
        })
    }
}

fn reservation_totals(connection: &Connection) -> Result<(u64, Option<i64>, f64), StoreError> {
    Ok(connection.query_row(
        "SELECT COUNT(*), MIN(created_at_ms), COALESCE(SUM(amount_usd), 0)
         FROM reservations WHERE state = 'reserved'",
        [],
        |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?, row.get(2)?)),
    )?)
}

const TERMINAL_BUCKET_SQL: &str =
    "SELECT ((updated_at_ms - ?1) / ?2) AS bucket_index, state, COUNT(*),
            COUNT(CASE WHEN state = 'succeeded' AND created_at_ms BETWEEN 0 AND updated_at_ms
                       THEN 1 END)
     FROM jobs
     WHERE updated_at_ms >= ?1
       AND updated_at_ms < ?3
       AND state IN ('succeeded', 'failed', 'cancelled', 'expired')
     GROUP BY bucket_index, state";

const LATENCY_PERCENTILE_SQL: &str = "SELECT updated_at_ms - created_at_ms AS latency_ms
     FROM jobs
     WHERE state = 'succeeded' AND updated_at_ms >= ?1 AND updated_at_ms < ?2
       AND created_at_ms BETWEEN 0 AND updated_at_ms
     ORDER BY latency_ms LIMIT 1 OFFSET ?3";

fn telemetry_window_at(
    store: &Store,
    ends_at_ms: i64,
    window_ms: i64,
    bucket_width_ms: i64,
) -> Result<TelemetryWindow, StoreError> {
    if window_ms <= 0 || bucket_width_ms <= 0 || window_ms % bucket_width_ms != 0 {
        return Err(StoreError::InvalidTelemetryWindow);
    }
    let bucket_count = window_ms / bucket_width_ms;
    if !(1..=1_024).contains(&bucket_count) {
        return Err(StoreError::InvalidTelemetryWindow);
    }
    let window_started_at_ms = ends_at_ms.saturating_sub(window_ms);
    let mut buckets = (0..bucket_count)
        .map(|index| TelemetryBucket {
            started_at_ms: window_started_at_ms + index * bucket_width_ms,
            succeeded: 0,
            failed: 0,
            cancelled: 0,
            expired: 0,
        })
        .collect::<Vec<_>>();

    let mut connection = store.observation_connection()?;
    let transaction = connection.transaction()?;
    let mut terminal = TerminalJobCounts::default();
    let mut samples = 0_i64;
    {
        let mut statement = transaction.prepare(TERMINAL_BUCKET_SQL)?;
        let rows = statement.query_map(
            params![window_started_at_ms, bucket_width_ms, ends_at_ms],
            |row| {
                Ok((
                    row.get::<_, i64>(0)? as usize,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? as u64,
                    row.get::<_, i64>(3)?,
                ))
            },
        )?;
        for row in rows {
            let (index, state, count, sample_count) = row?;
            let bucket = &mut buckets[index];
            let (bucket_count, terminal_count) = match state.as_str() {
                "succeeded" => (&mut bucket.succeeded, &mut terminal.succeeded),
                "failed" => (&mut bucket.failed, &mut terminal.failed),
                "cancelled" => (&mut bucket.cancelled, &mut terminal.cancelled),
                "expired" => (&mut bucket.expired, &mut terminal.expired),
                _ => unreachable!("SQL state filter limits terminal states"),
            };
            *bucket_count = count;
            *terminal_count += count;
            samples += sample_count;
        }
    }
    let p95_ms = if samples == 0 {
        None
    } else {
        // Zero-based offset for ceil(0.95 * n), using integer arithmetic.
        let offset = samples - samples / 20 - 1;
        Some(transaction.query_row(
            LATENCY_PERCENTILE_SQL,
            params![window_started_at_ms, ends_at_ms, offset],
            |row| row.get(0),
        )?)
    };
    let (outstanding, oldest, _) = reservation_totals(&transaction)?;
    transaction.commit()?;
    let reliability = ReliabilityWindow {
        window_started_at_ms,
        window_ends_at_ms: ends_at_ms,
        terminal,
        success_latency: SuccessLatency {
            samples: samples as u64,
            p95_ms,
        },
        reservations: ReservationBacklog {
            outstanding,
            oldest_age_ms: oldest.map(|created| ends_at_ms.saturating_sub(created).max(0)),
        },
    };

    Ok(TelemetryWindow {
        window_started_at_ms,
        window_ends_at_ms: ends_at_ms,
        bucket_width_ms,
        buckets,
        reliability: Some(reliability),
    })
}

#[cfg(test)]
mod tests {
    use infer_core::{AttemptOutcome, JobState};

    use super::*;
    use crate::{AttemptReservation, ConfigSnapshot, UsageLedgerEntry, tests::job};

    fn persist_at(store: &Store, id: &str, state: JobState, created: i64, updated: i64) {
        let mut snapshot = job(state, AttemptOutcome::Succeeded);
        snapshot.id = id.into();
        store.persist_job(&snapshot).unwrap();
        store
            .connection()
            .unwrap()
            .execute(
                "UPDATE jobs SET created_at_ms = ?2, updated_at_ms = ?3 WHERE id = ?1",
                params![id, created, updated],
            )
            .unwrap();
    }

    fn reserve(store: &Store, job_id: &str, amount_usd: f64) {
        store
            .reserve_attempt(&AttemptReservation {
                job_id: job_id.into(),
                attempt_number: 1,
                app_id: "test-app".into(),
                provider: "cloud".into(),
                deployment: "deepseek_flash".into(),
                amount_usd,
                estimated_tokens: 0,
            })
            .unwrap();
    }

    #[test]
    fn history_is_durable_and_zero_fills_missing_buckets() {
        let store = Store::open_in_memory(
            ConfigSnapshot::from_serializable(&serde_json::json!({})).unwrap(),
        )
        .unwrap();
        store
            .persist_job(&job(JobState::Succeeded, AttemptOutcome::Succeeded))
            .unwrap();
        {
            let connection = store.connection().unwrap();
            connection
                .execute(
                    "UPDATE jobs SET updated_at_ms = 1_500 WHERE id = 'resp_test'",
                    [],
                )
                .unwrap();
        }
        let history = telemetry_window_at(&store, 4_000, 4_000, 1_000).unwrap();
        assert_eq!(history.buckets.len(), 4);
        assert_eq!(history.buckets[1].succeeded, 1);
        assert!(
            history
                .buckets
                .iter()
                .enumerate()
                .all(|(index, bucket)| index == 1 || bucket.succeeded == 0)
        );
    }

    #[test]
    fn rejects_unbounded_or_misaligned_windows() {
        let store = Store::open_in_memory(
            ConfigSnapshot::from_serializable(&serde_json::json!({})).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            telemetry_window_at(&store, 10, 0, 1),
            Err(StoreError::InvalidTelemetryWindow)
        ));
        assert!(matches!(
            telemetry_window_at(&store, 10, 10, 3),
            Err(StoreError::InvalidTelemetryWindow)
        ));
        assert!(matches!(
            telemetry_window_at(&store, 2_000, 2_000, 1),
            Err(StoreError::InvalidTelemetryWindow)
        ));
    }

    #[test]
    fn window_counts_terminal_states_and_measures_success_latency_and_open_reservations() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(
            directory.path().join("fixture.sqlite3"),
            ConfigSnapshot::from_serializable(&serde_json::json!({})).unwrap(),
        )
        .unwrap();
        assert!(store.observation_connection.is_some());
        for rank in 1..=20 {
            let end = if rank == 20 { 90_000 } else { 99_999 };
            persist_at(
                &store,
                &format!("success-{rank}"),
                JobState::Succeeded,
                end - rank * 100,
                end,
            );
        }
        for (id, state, created, updated) in [
            ("invalid-latency", JobState::Succeeded, 95_010, 95_000),
            ("before", JobState::Succeeded, 88_000, 89_999),
            ("at-end", JobState::Succeeded, 99_000, 100_000),
            ("failure", JobState::Failed, 95_000, 96_000),
            ("cancel", JobState::Cancelled, 95_000, 96_000),
            ("expire", JobState::Expired, 95_000, 96_000),
            ("running", JobState::Running, 20_000, 21_000),
        ] {
            persist_at(&store, id, state, created, updated);
        }
        reserve(&store, "running", 0.0);
        store
            .connection()
            .unwrap()
            .execute(
                "UPDATE reservations SET created_at_ms = 20_000 WHERE job_id = 'running'",
                [],
            )
            .unwrap();

        let window = telemetry_window_at(&store, 100_000, 10_000, 1_000).unwrap();
        assert_eq!(window.buckets[0].succeeded, 1);
        let summary = window.reliability.unwrap();
        assert_eq!(
            summary.terminal,
            TerminalJobCounts {
                succeeded: 21,
                failed: 1,
                cancelled: 1,
                expired: 1,
            }
        );
        assert_eq!(
            summary.success_latency,
            SuccessLatency {
                samples: 20,
                p95_ms: Some(1_900)
            }
        );
        assert_eq!(
            summary.reservations,
            ReservationBacklog {
                outstanding: 1,
                oldest_age_ms: Some(80_000)
            }
        );
        assert_eq!(store.active_reservations().unwrap().len(), 1);

        let empty = telemetry_window_at(&store, 120_000, 10_000, 1_000)
            .unwrap()
            .reliability
            .unwrap();
        assert_eq!(empty.terminal, TerminalJobCounts::default());
        assert_eq!(
            empty.success_latency,
            SuccessLatency {
                samples: 0,
                p95_ms: None
            }
        );
        assert_eq!(empty.reservations.oldest_age_ms, Some(100_000));
    }

    #[test]
    fn budget_summary_reads_normalized_ledger_columns_and_keeps_zero_cost_reservations() {
        let store = Store::open_in_memory(
            ConfigSnapshot::from_serializable(&serde_json::json!({})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            store.operator_budget_summary().unwrap(),
            OperatorBudgetSummary::default()
        );
        for (number, app, total, estimated) in [
            (1, "a", Some(25), false),
            (2, "a", None, true),
            (3, "b", Some(12), false),
        ] {
            let mut snapshot = job(JobState::Succeeded, AttemptOutcome::Succeeded);
            snapshot.id = format!("settled-{number}");
            snapshot.app_id = app.into();
            store.persist_job(&snapshot).unwrap();
            reserve(&store, &snapshot.id, 0.25);
            store
                .persist_job_and_settle(
                    &snapshot,
                    UsageLedgerEntry {
                        job_id: snapshot.id.clone(),
                        attempt_number: 1,
                        app_id: app.into(),
                        provider: "cloud".into(),
                        deployment: "deepseek_flash".into(),
                        execution_origin: None,
                        outcome: "succeeded".into(),
                        amount_usd: 0.25,
                        estimated,
                        input_tokens: total.map(|value| value - 2),
                        output_tokens: total.map(|_| 2),
                        total_tokens: total,
                    },
                )
                .unwrap();
        }
        persist_at(&store, "open", JobState::Running, 10_000, 11_000);
        reserve(&store, "open", 0.0);
        store
            .connection()
            .unwrap()
            .execute("UPDATE usage_ledger SET entry_json = 'unused'", [])
            .unwrap();
        let summary = store.operator_budget_summary().unwrap();
        assert_eq!(
            summary.totals,
            BudgetUsageTotals {
                entries: 3,
                estimated_entries: 1,
                input_tokens: 33,
                output_tokens: 4,
                total_tokens: 37,
                amount_usd: 0.75,
            }
        );
        assert_eq!(summary.usage_by_app_provider.len(), 2);
        assert_eq!(summary.usage_by_app_provider[0].app_id, "a");
        assert_eq!(summary.usage_by_app_provider[0].totals.entries, 2);
        assert_eq!(summary.active_reservations, 1);
        assert_eq!(summary.reserved_usd, 0.0);
    }

    #[test]
    fn terminal_queries_read_indexed_ranges() {
        let store = Store::open_in_memory(
            ConfigSnapshot::from_serializable(&serde_json::json!({})).unwrap(),
        )
        .unwrap();
        let connection = store.connection().unwrap();
        for query in [TERMINAL_BUCKET_SQL, LATENCY_PERCENTILE_SQL] {
            let mut statement = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
                .unwrap();
            let nodes = statement
                .query_map([0, 1_000, 20_000], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                nodes.iter().any(|node| node
                    .contains("SEARCH jobs USING COVERING INDEX jobs_state_updated_created")),
                "{nodes:?}"
            );
        }
    }
}
