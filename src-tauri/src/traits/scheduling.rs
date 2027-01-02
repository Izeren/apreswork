// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Scheduling trait interface.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::models::{Chunk, EntityId, Task};
use crate::error::AppError;

/// A concrete time slot available for scheduling, expanded from schedule windows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvailableSlot {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub schedule_id: EntityId,
}

/// The result of a scheduling run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleResult {
    pub placed_chunks: Vec<Chunk>,
    pub warnings: Vec<ScheduleWarning>,
}

/// A warning produced during scheduling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleWarning {
    pub task_id: EntityId,
    pub task_title: String,
    pub kind: WarningKind,
}

/// Classification of scheduling warnings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WarningKind {
    /// The task cannot be completed before its deadline given available slots.
    DeadlineViolation {
        deadline: DateTime<Utc>,
        earliest_completion: DateTime<Utc>,
    },
    /// The task cannot be placed at all (e.g. no slots, chunk too large to split).
    Unschedulable { reason: String },
}

/// Input struct wrapping all data required for a scheduling run.
///
/// Designed to be enriched over time (new fields added) without breaking the
/// [`Scheduler`] trait signature.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleInput {
    pub tasks: Vec<Task>,
    pub existing_fixed_chunks: Vec<Chunk>,
    pub available_slots: Vec<AvailableSlot>,
    pub horizon_end: DateTime<Utc>,
    /// Wall-clock time at the moment scheduling was requested; used for
    /// `created_at`/`updated_at` timestamps on newly placed chunks.
    pub now: DateTime<Utc>,
    /// Max back-to-back scheduled time (minutes) before a break is required.
    /// Sourced from [`crate::domain::models::AppConfig::max_continuous_minutes`].
    pub max_continuous_minutes: i64,
    /// Minimum break duration (minutes) between continuous blocks.
    /// Sourced from [`crate::domain::models::AppConfig::min_break_minutes`].
    pub min_break_minutes: i64,
}

/// Pure scheduling algorithm contract.
///
/// Implementations must be stateless with respect to scheduling decisions, and must be
/// `Send + Sync` so they can be held in Tauri shared state.
///
/// Soft failures (deadline violations, unschedulable tasks) are reported as
/// [`ScheduleWarning`]s in the result, not as errors.
pub trait Scheduler: Send + Sync {
    /// # Errors
    ///
    /// Returns [`AppError::Internal`] on irrecoverable algorithmic failure.
    fn schedule(&self, input: ScheduleInput) -> Result<ScheduleResult, AppError>;
}

/// Unscheduled minutes of `task`: duration − logged − `fixed_minutes`, floored at 0.
#[must_use]
pub(crate) fn remaining_minutes(task: &Task, fixed_minutes: i64) -> i64 {
    (task.duration_minutes - task.time_logged_minutes - fixed_minutes).max(0)
}

/// The ONE task ordering used by every scheduling pipeline: priority
/// descending, then earlier deadline first (`None` last), then shorter
/// remaining duration, then title.
///
/// Both the full-run engine sort and the incremental cascade sort MUST call
/// this function — the cascade's convergence argument depends on the two
/// sorts agreeing (a processed task can only displace unprocessed tasks).
///
/// `remaining` maps a task id to its remaining unscheduled minutes, as
/// computed by `remaining_minutes` from the pipeline's own view of the fixed
/// chunks.
#[must_use]
pub fn scheduling_order(a: &Task, b: &Task, remaining: impl Fn(&str) -> i64) -> std::cmp::Ordering {
    b.priority
        .cmp(&a.priority)
        .then_with(|| cmp_deadline_option(a.deadline, b.deadline))
        .then_with(|| remaining(&a.id).cmp(&remaining(&b.id)))
        .then_with(|| a.title.cmp(&b.title))
}

/// Compare two optional deadlines: `Some(earlier)` < `Some(later)`, `None`
/// sorts last (greatest), and two `None` values compare equal.
fn cmp_deadline_option(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(da), Some(db)) => da.cmp(&db),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;
    use std::collections::HashMap;

    use chrono::{DateTime, Utc};
    use test_case::test_case;

    use super::scheduling_order;
    use crate::domain::enums::Priority;
    use crate::domain::models::Task;

    const FLAT_REMAINING_MIN: i64 = 60;
    const SHORT_REMAINING_MIN: i64 = 30;
    const LONG_REMAINING_MIN: i64 = 120;
    const LOGGED_REMAINING_MIN: i64 = 30;
    const SHORTEST_REMAINING_MIN: i64 = 15;
    const JANUARY_DEADLINE_RFC3339: &str = "2026-01-01T00:00:00Z";
    const MARCH_DEADLINE_RFC3339: &str = "2026-03-01T00:00:00Z";
    const APRIL_DEADLINE_RFC3339: &str = "2026-04-01T00:00:00Z";
    const JUNE_DEADLINE_RFC3339: &str = "2026-06-01T00:00:00Z";
    const AUGUST_DEADLINE_RFC3339: &str = "2026-08-01T00:00:00Z";
    const FAR_DEADLINE_RFC3339: &str = "2030-01-01T00:00:00Z";

    /// Builds a test task with the given id, priority, deadline, and title.
    /// `deadline` is an RFC 3339 string or `None`; text that does not parse panics.
    fn task(id: &str, priority: Priority, deadline: Option<&str>, title: &str) -> Task {
        let mut t = Task::test_default().with_id(id);
        t.priority = priority;
        t.deadline = deadline.map(|d| d.parse::<DateTime<Utc>>().expect("parse deadline"));
        t.title = title.to_owned();
        t
    }

    fn flat_remaining(_: &str) -> i64 {
        FLAT_REMAINING_MIN
    }

    #[test]
    fn priority_dominates_all_other_keys() {
        // Priority must still win when the lower-order keys favor the other task.
        let a = task("a", Priority::Critical, Some(FAR_DEADLINE_RFC3339), "zz");
        let b = task("b", Priority::Low, Some(JANUARY_DEADLINE_RFC3339), "aa");
        assert_eq!(scheduling_order(&a, &b, flat_remaining), Ordering::Less);
        assert_eq!(scheduling_order(&b, &a, flat_remaining), Ordering::Greater);
    }

    #[test_case(
        Some(JANUARY_DEADLINE_RFC3339), Some(JUNE_DEADLINE_RFC3339), Ordering::Less;
        "earlier_deadline_first"
    )]
    #[test_case(
        Some(FAR_DEADLINE_RFC3339), None, Ordering::Less;
        "some_deadline_before_none"
    )]
    #[test_case(
        None, Some(JANUARY_DEADLINE_RFC3339), Ordering::Greater;
        "none_deadline_sorts_last"
    )]
    fn deadline_breaks_priority_ties(
        deadline_a: Option<&str>,
        deadline_b: Option<&str>,
        expected: Ordering,
    ) {
        let a = task("a", Priority::Medium, deadline_a, "same");
        let b = task("b", Priority::Medium, deadline_b, "same");
        assert_eq!(scheduling_order(&a, &b, flat_remaining), expected);
    }

    #[test]
    fn shorter_remaining_breaks_deadline_ties() {
        let a = task("a", Priority::Medium, None, "same");
        let b = task("b", Priority::Medium, None, "same");
        let remaining = |id: &str| {
            if id == "a" {
                SHORT_REMAINING_MIN
            } else {
                LONG_REMAINING_MIN
            }
        };
        assert_eq!(scheduling_order(&a, &b, remaining), Ordering::Less);
        assert_eq!(scheduling_order(&b, &a, remaining), Ordering::Greater);
    }

    #[test]
    fn title_is_the_final_tiebreak() {
        let a = task("a", Priority::Medium, None, "alpha");
        let b = task("b", Priority::Medium, None, "beta");
        assert_eq!(scheduling_order(&a, &b, flat_remaining), Ordering::Less);
    }

    #[test]
    fn identical_keys_compare_equal() {
        let a = task("a", Priority::Medium, Some(AUGUST_DEADLINE_RFC3339), "same");
        let b = task("b", Priority::Medium, Some(AUGUST_DEADLINE_RFC3339), "same");
        assert_eq!(scheduling_order(&a, &b, flat_remaining), Ordering::Equal);
    }

    /// Shuffled fixture exercising every key level at once — pins the full
    /// policy so any change to the ordering breaks a test here, next to the
    /// single definition both pipelines share.
    #[test]
    fn shuffled_fixture_sorts_to_canonical_order() {
        let mut tasks = [
            task("t4", Priority::High, None, "beta"),
            task("t6", Priority::Low, Some(JANUARY_DEADLINE_RFC3339), "gamma"),
            task("t2", Priority::High, Some(MARCH_DEADLINE_RFC3339), "any"),
            task("t5", Priority::High, None, "alpha"),
            task("t1", Priority::Critical, None, "zeta"),
            task("t3", Priority::High, Some(APRIL_DEADLINE_RFC3339), "any"),
        ];
        let remaining_by_task: HashMap<&str, i64> = HashMap::from([
            ("t4", LOGGED_REMAINING_MIN),
            ("t5", LOGGED_REMAINING_MIN),
            ("t6", SHORTEST_REMAINING_MIN),
        ]);
        tasks.sort_by(|a, b| {
            scheduling_order(a, b, |id| {
                remaining_by_task
                    .get(id)
                    .copied()
                    .unwrap_or(FLAT_REMAINING_MIN)
            })
        });
        let order: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
        // t6 sorts last despite the earliest deadline and smallest remaining:
        // priority wins over every later key.
        assert_eq!(order, vec!["t1", "t2", "t3", "t5", "t4", "t6"]);
    }
}
