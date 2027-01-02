// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Reschedule orchestration: the full pass ([`reschedule`]) and the cascade pass
//! ([`reschedule_incremental`]).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};

use crate::domain::enums::TaskStatus;
use crate::domain::models::{AppConfig, Chunk, Task};
use crate::error::AppError;
use crate::scheduler::slot_finder::{
    align_slots_to_grid, expand_schedule_windows, subtract_intervals, OccupiedInterval,
};
use crate::services::recurring::{auto_cancel_overdue, reconcile};
use crate::services::task::sync_task_pinned;
use crate::traits::scheduling::{
    remaining_minutes, scheduling_order, AvailableSlot, ScheduleInput, ScheduleResult,
    ScheduleWarning, Scheduler, WarningKind,
};
use crate::traits::storage::Store;

/// Stale fixed-chunk lock age: see `release_stale_fixed_locks`.
const STALE_FIXED_LOCK_HOURS: i64 = 4;

/// Release stale fixed-chunk locks before a reschedule pass.
///
/// Any fixed+Scheduled chunk whose `end_time` is more than
/// `STALE_FIXED_LOCK_HOURS` hours before `now` is unlocked (`is_fixed = false`)
/// so the scheduler can reclaim that slot and re-place the owning task.
/// Each task that owns an unlocked chunk is synced with `sync_task_pinned` in the same
/// transaction.
///
/// Completed chunks are never touched: a completed chunk represents finished
/// work and must not be reverted.
/// A storage failure returns `AppError::Database`.
pub(crate) fn release_stale_fixed_locks(
    store: &dyn Store,
    now: DateTime<Utc>,
) -> Result<(), AppError> {
    let cutoff = now - Duration::hours(STALE_FIXED_LOCK_HOURS);
    store.with_tx(&mut |tx| {
        let mut affected: HashSet<String> = HashSet::new();
        for mut chunk in tx.get_fixed_scheduled_chunks()? {
            if chunk.end_time < cutoff {
                affected.insert(chunk.task_id.clone());
                chunk.is_fixed = false;
                chunk.updated_at = now;
                tx.update_chunk(&chunk)?;
            }
        }
        for task_id in &affected {
            sync_task_pinned(tx, task_id, now)?;
        }
        Ok(())
    })
}

#[derive(Debug, Clone)]
pub enum DiffOp {
    Keep {
        chunk_id: String,
    },
    Update {
        chunk_id: String,
        new_start: DateTime<Utc>,
        new_end: DateTime<Utc>,
        google_event_id: Option<String>,
    },
    Delete {
        chunk_id: String,
    },
    Create {
        chunk: Chunk,
    },
}

/// Groups the chunks by `task_id`, keeping their input order inside each group.
fn group_by_task(chunks: &[Chunk]) -> HashMap<&str, Vec<&Chunk>> {
    let mut groups: HashMap<&str, Vec<&Chunk>> = HashMap::new();
    for chunk in chunks {
        groups
            .entry(chunk.task_id.as_str())
            .or_default()
            .push(chunk);
    }
    groups
}

/// Compute the diff between old auto-chunks and new placed chunks.
///
/// Groups by `task_id` and pairs each new chunk with the closest unpaired old chunk by start
/// time (greedy). A pair is KEEP when start and end are equal, and UPDATE otherwise.
/// An unpaired old chunk is DELETE, and an unpaired new chunk is CREATE.
/// An UPDATE op keeps the old `google_event_id`. A KEEP op carries only `chunk_id`, so the stored
/// chunk keeps its `google_event_id` unchanged.
#[must_use]
// TODO(too-many-lines): split; task 019f9907-ed75-7552-8051-5fe4ffd2e01b
#[allow(clippy::too_many_lines)]
pub fn diff_chunks(old_chunks: &[Chunk], new_chunks: &[Chunk]) -> Vec<DiffOp> {
    let old_by_task = group_by_task(old_chunks);
    let new_by_task = group_by_task(new_chunks);

    let mut all_task_ids: Vec<&str> = old_by_task
        .keys()
        .chain(new_by_task.keys())
        .copied()
        .collect::<HashSet<&str>>()
        .into_iter()
        .collect();
    all_task_ids.sort_unstable();

    let mut ops: Vec<DiffOp> = Vec::new();

    for task_id in all_task_ids {
        let empty: Vec<&Chunk> = Vec::new();
        let mut old: Vec<&Chunk> = old_by_task.get(task_id).unwrap_or(&empty).clone();
        let mut new: Vec<&Chunk> = new_by_task.get(task_id).unwrap_or(&empty).clone();
        old.sort_unstable_by_key(|c| c.start_time);
        new.sort_unstable_by_key(|c| c.start_time);

        let mut paired_old: HashSet<usize> = HashSet::new();
        let mut paired_new: HashSet<usize> = HashSet::new();

        for (ni, new_chunk) in new.iter().enumerate() {
            let mut best_match: Option<usize> = None;
            let mut best_dist = i64::MAX;

            for (oj, old_chunk) in old.iter().enumerate() {
                if paired_old.contains(&oj) {
                    continue;
                }
                let dist = (new_chunk.start_time - old_chunk.start_time)
                    .num_seconds()
                    .abs();
                if dist < best_dist {
                    best_dist = dist;
                    best_match = Some(oj);
                } else if dist > best_dist {
                    // Sorted → distance only increases from here.
                    break;
                }
            }

            if let Some(oj) = best_match {
                paired_old.insert(oj);
                paired_new.insert(ni);

                let old_chunk = old[oj];
                if old_chunk.start_time == new_chunk.start_time
                    && old_chunk.end_time == new_chunk.end_time
                {
                    ops.push(DiffOp::Keep {
                        chunk_id: old_chunk.id.clone(),
                    });
                } else {
                    ops.push(DiffOp::Update {
                        chunk_id: old_chunk.id.clone(),
                        new_start: new_chunk.start_time,
                        new_end: new_chunk.end_time,
                        google_event_id: old_chunk.google_event_id.clone(),
                    });
                }
            }
        }

        for (oi, old_chunk) in old.iter().enumerate() {
            if !paired_old.contains(&oi) {
                ops.push(DiffOp::Delete {
                    chunk_id: old_chunk.id.clone(),
                });
            }
        }

        for (ni, new_chunk) in new.iter().enumerate() {
            if !paired_new.contains(&ni) {
                ops.push(DiffOp::Create {
                    chunk: (*new_chunk).clone(),
                });
            }
        }
    }

    ops
}

/// Apply a list of [`DiffOp`]s to the store, in order.
/// An `Update` for a chunk that the store does not have is skipped.
/// A store error stops the loop and returns its `AppError`.
fn apply_diff_ops(store: &dyn Store, ops: &[DiffOp], now: DateTime<Utc>) -> Result<(), AppError> {
    for op in ops {
        match op {
            DiffOp::Keep { .. } => {}
            DiffOp::Update {
                chunk_id,
                new_start,
                new_end,
                google_event_id,
            } => {
                if let Some(mut chunk) = store.get_chunk(chunk_id)? {
                    chunk.start_time = *new_start;
                    chunk.end_time = *new_end;
                    chunk.google_event_id.clone_from(google_event_id);
                    chunk.updated_at = now;
                    store.update_chunk(&chunk)?;
                }
            }
            DiffOp::Delete { chunk_id } => {
                store.delete_chunk(chunk_id)?;
            }
            DiffOp::Create { chunk } => {
                store.create_chunk(chunk)?;
            }
        }
    }
    Ok(())
}

/// Preparation state loaded identically by both scheduling pipelines: config
/// and horizon, the immovable chunks, and the free-slot pool (see `load` for
/// the subtraction).
struct ReschedulePrep {
    config: AppConfig,
    horizon_end: DateTime<Utc>,
    /// Fixed/completed (immovable) chunks.
    fixed: Vec<Chunk>,
    free_slots: Vec<AvailableSlot>,
    /// Task ids owning at least one fixed or completed chunk (status sync needs this).
    fixed_task_ids: HashSet<String>,
}

impl ReschedulePrep {
    /// Load the shared prep state. Call AFTER any step that mutates tasks or
    /// chunks (recurring reconcile, overdue auto-cancel, duration fixes) so
    /// the snapshot reflects those changes.
    /// A failed storage read or slot calculation returns its `AppError`.
    fn load(store: &dyn Store, now: DateTime<Utc>) -> Result<Self, AppError> {
        let config = store.get_config()?;
        let horizon_end = planning_horizon_end(&config, now);

        let fixed = store.get_fixed_or_completed_chunks()?;

        let all_schedules = store.list_schedules()?;
        let raw_slots =
            expand_schedule_windows(&all_schedules, &config.timezone, now, horizon_end)?;

        // Transparent and declined events carry busy=false and never subtract from slots.
        let external_events = store.get_external_events_in_range(now, horizon_end)?;
        let mut all_occupied: Vec<OccupiedInterval> = external_events
            .iter()
            .filter(|ev| ev.busy)
            .map(|ev| OccupiedInterval {
                start: ev.start_time,
                end: ev.end_time,
            })
            .collect();
        all_occupied.extend(chunks_to_occupied(&fixed));
        // Minute-grid alignment keeps every generated chunk minute-precise
        // (see `SLOT_GRID_MINUTES`); ragged edges come from the `now` clip
        // and from busy-interval boundaries.
        let free_slots = align_slots_to_grid(subtract_intervals(&raw_slots, &all_occupied))?;

        let fixed_task_ids = task_ids_with_chunks(&fixed);

        Ok(Self {
            config,
            horizon_end,
            fixed,
            free_slots,
            fixed_task_ids,
        })
    }
}

/// Sync one task's status with its chunk placement: `Pending` with chunks
/// becomes `Scheduled`; `Scheduled` without chunks reverts to `Pending`.
///
/// Fetches the task fresh from the store so the write is based on the current
/// row; a task deleted since the pipeline started is skipped.
/// A storage failure returns its `AppError`.
fn sync_task_status(
    store: &dyn Store,
    task_id: &str,
    has_chunks: bool,
    now: DateTime<Utc>,
) -> Result<(), AppError> {
    let Some(task) = store.get_task(task_id)? else {
        return Ok(());
    };
    let target = match (task.status, has_chunks) {
        (TaskStatus::Pending, true) => TaskStatus::Scheduled,
        (TaskStatus::Scheduled, false) => TaskStatus::Pending,
        _ => return Ok(()),
    };
    let mut updated = task;
    updated.status = target;
    updated.updated_at = now;
    store.update_task(&updated)
}

fn task_ids_with_chunks<'a>(chunks: impl IntoIterator<Item = &'a Chunk>) -> HashSet<String> {
    chunks.into_iter().map(|c| c.task_id.clone()).collect()
}

/// Builds the scheduler input, with the continuous and break limits from `config`.
fn build_schedule_input(
    config: &AppConfig,
    tasks: Vec<Task>,
    existing_fixed_chunks: Vec<Chunk>,
    available_slots: Vec<AvailableSlot>,
    horizon_end: DateTime<Utc>,
    now: DateTime<Utc>,
) -> ScheduleInput {
    ScheduleInput {
        tasks,
        existing_fixed_chunks,
        available_slots,
        horizon_end,
        now,
        max_continuous_minutes: config.max_continuous_minutes,
        min_break_minutes: config.min_break_minutes,
    }
}

/// Syncs the status of each task in `task_ids` with its chunk placement.
/// A task has chunks when it is in `tasks_with_auto` or in `fixed_task_ids`.
/// A storage failure returns its `AppError`.
fn sync_task_statuses<'a>(
    store: &dyn Store,
    task_ids: impl IntoIterator<Item = &'a str>,
    tasks_with_auto: &HashSet<String>,
    fixed_task_ids: &HashSet<String>,
    now: DateTime<Utc>,
) -> Result<(), AppError> {
    for task_id in task_ids {
        let has_chunks = tasks_with_auto.contains(task_id) || fixed_task_ids.contains(task_id);
        sync_task_status(store, task_id, has_chunks, now)?;
    }
    Ok(())
}

fn planning_horizon_end(config: &AppConfig, now: DateTime<Utc>) -> DateTime<Utc> {
    now + Duration::days(config.planning_horizon_days)
}

fn chunk_minutes(chunk: &Chunk) -> i64 {
    (chunk.end_time - chunk.start_time).num_minutes()
}

/// Horizon-aware warning filter (DESIGN.md § "Warning semantics").
///
/// The engine reports every placement shortfall; this keeps only warnings that
/// are actionable inside the active horizon:
/// - `DeadlineViolation` is kept only when the violated deadline is on or
///   before `horizon_end` (an in-horizon deadline that cannot be met).
/// - `Unschedulable` is kept only when the task has a deadline on or before
///   `horizon_end` — without one, unplaced work is normal backlog that may
///   become schedulable in a later horizon and stays silently `Pending`.
fn retain_horizon_warnings(
    warnings: &mut Vec<ScheduleWarning>,
    tasks: &[Task],
    horizon_end: DateTime<Utc>,
) {
    let deadline_map: HashMap<&str, DateTime<Utc>> = tasks
        .iter()
        .filter_map(|t| t.deadline.map(|d| (t.id.as_str(), d)))
        .collect();
    warnings.retain(|w| match &w.kind {
        WarningKind::DeadlineViolation { deadline, .. } => *deadline <= horizon_end,
        WarningKind::Unschedulable { .. } => deadline_map
            .get(w.task_id.as_str())
            .is_some_and(|&d| d <= horizon_end),
    });
}

/// Orchestrate a full reschedule of all pending/scheduled tasks.
/// Also reconciles recurring instances, auto-cancels overdue tasks, releases stale
/// fixed locks, and sets `last_reschedule` and `last_mutation`.
/// It writes the new chunk placement and syncs task statuses.
/// The returned warnings keep only those actionable inside the planning horizon.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if the configured timezone is invalid.
/// Returns [`AppError::Database`] on any storage failure.
/// Returns [`AppError::Internal`] if the scheduling algorithm fails.
pub fn reschedule(
    store: &dyn Store,
    scheduler: &dyn Scheduler,
    now: DateTime<Utc>,
) -> Result<ScheduleResult, AppError> {
    // This read only feeds reconcile's horizon and timezone.
    let pre_config = store.get_config()?;
    let pre_horizon_end = planning_horizon_end(&pre_config, now);
    let tz = pre_config.timezone_tz()?;

    // Repositions existing instances in place. Conflicts a moved deadline may
    // introduce are resolved by the scheduler pass below.
    let templates = store.list_templates()?;
    for template in &templates {
        reconcile(store, template, now, pre_horizon_end, &tz)?;
    }

    auto_cancel_overdue(store, now)?;

    release_stale_fixed_locks(store, now)?;

    let ReschedulePrep {
        mut config,
        horizon_end,
        fixed,
        free_slots,
        fixed_task_ids,
    } = ReschedulePrep::load(store, now)?;

    let tasks = store.get_schedulable_tasks()?;

    let old_auto = store.get_auto_chunks()?;

    let mut result = scheduler.schedule(build_schedule_input(
        &config,
        tasks.clone(),
        fixed,
        free_slots,
        horizon_end,
        now,
    ))?;
    retain_horizon_warnings(&mut result.warnings, &tasks, horizon_end);

    let ops = diff_chunks(&old_auto, &result.placed_chunks);

    let tasks_with_auto_chunks = task_ids_with_chunks(&result.placed_chunks);

    config.last_reschedule = Some(now);
    config.last_mutation = Some(now);

    // Steps 9–11 (ARCHITECTURE.md §6) run in a single transaction so concurrent
    // readers see either the old or new state, never a partial update.
    store.with_tx(&mut |tx| {
        apply_diff_ops(tx, &ops, now)?;

        sync_task_statuses(
            tx,
            tasks.iter().map(|t| t.id.as_str()),
            &tasks_with_auto_chunks,
            &fixed_task_ids,
            now,
        )?;

        tx.update_config(&config)
    })?;

    Ok(result)
}

fn chunks_to_occupied<'a>(chunks: impl IntoIterator<Item = &'a Chunk>) -> Vec<OccupiedInterval> {
    chunks
        .into_iter()
        .map(|c| OccupiedInterval {
            start: c.start_time,
            end: c.end_time,
        })
        .collect()
}

/// Orchestrate an incremental reschedule for a set of initially-affected tasks.
///
/// Unlike [`reschedule`], this function skips recurring-instance generation,
/// overdue cancellation, and the `last_reschedule` timestamp update. It targets
/// only the cascade of tasks whose auto-chunks may be displaced by the changed
/// initial tasks.
/// Before scheduling, it raises `duration_minutes` of each initial task to its committed time
/// when that time is larger. An initial task id with no task row is skipped.
/// It also releases stale fixed locks, sets `last_mutation`, and syncs task statuses.
/// The chunk changes, the status sync, and the config update run in one transaction.
/// `placed_chunks` covers every affected task, including the cascade.
/// `warnings` keep only those actionable inside the planning horizon.
/// An empty `initial_task_ids` returns an empty result without any write, when the configured
/// timezone is valid.
///
/// # Errors
///
/// Returns [`AppError::Validation`] if the configured timezone is invalid.
/// Returns [`AppError::Database`] on any storage failure.
/// Returns [`AppError::Internal`] if the scheduling algorithm fails.
// The function implements a sequential multi-step pipeline whose steps share
// intermediate state (config, fixed chunks, slot pool, affected set). Splitting
// it into smaller functions would require threading this shared state through
// multiple function signatures, adding more complexity than the current flat
// layout. The length is intentional and well-commented.
#[allow(clippy::too_many_lines)]
pub fn reschedule_incremental(
    store: &dyn Store,
    scheduler: &dyn Scheduler,
    initial_task_ids: &[String],
    now: DateTime<Utc>,
) -> Result<ScheduleResult, AppError> {
    // Timezone parse is validation only — fail fast even when there is nothing to do.
    store.get_config()?.timezone_tz()?;

    if initial_task_ids.is_empty() {
        return Ok(ScheduleResult {
            placed_chunks: Vec::new(),
            warnings: Vec::new(),
        });
    }

    release_stale_fixed_locks(store, now)?;

    for task_id in initial_task_ids {
        // task may have been deleted between trigger and execution — skip.
        let Some(task) = store.get_task(task_id)? else {
            continue;
        };
        let all_chunks = store.get_chunks_for_task(task_id)?;
        let fixed_duration: i64 = all_chunks
            .iter()
            .filter(|c| c.is_fixed)
            .map(chunk_minutes)
            .sum();
        let total_committed = task.time_logged_minutes + fixed_duration;
        if total_committed > task.duration_minutes {
            let mut updated = task;
            updated.duration_minutes = total_committed;
            updated.updated_at = now;
            store.update_task(&updated)?;
        }
    }

    let ReschedulePrep {
        mut config,
        horizon_end,
        fixed,
        free_slots: initial_free_slots,
        fixed_task_ids,
    } = ReschedulePrep::load(store, now)?;

    let fixed_or_completed_minutes_by_task: HashMap<&str, i64> = {
        let mut m: HashMap<&str, i64> = HashMap::new();
        for c in &fixed {
            *m.entry(c.task_id.as_str()).or_default() += chunk_minutes(c);
        }
        m
    };

    let mut all_tasks = store.get_schedulable_tasks()?;
    let remaining_by_task: HashMap<String, i64> = all_tasks
        .iter()
        .map(|task| {
            let fixed_minutes = fixed_or_completed_minutes_by_task
                .get(task.id.as_str())
                .copied()
                .unwrap_or(0);
            (task.id.clone(), remaining_minutes(task, fixed_minutes))
        })
        .collect();
    all_tasks.sort_by(|a, b| {
        scheduling_order(a, b, |id| remaining_by_task.get(id).copied().unwrap_or(0))
    });

    let all_auto_chunks = store.get_auto_chunks()?;
    let existing_auto = group_by_task(&all_auto_chunks);

    let mut affected: HashSet<String> = initial_task_ids.iter().cloned().collect();
    let mut old_auto_by_task: HashMap<String, Vec<Chunk>> = HashMap::new();
    let mut new_auto_by_task: HashMap<String, Vec<Chunk>> = HashMap::new();
    let mut processed: HashSet<String> = HashSet::new();
    let mut free_slots = initial_free_slots;
    let mut all_warnings: Vec<ScheduleWarning> = Vec::new();

    for task in &all_tasks {
        if affected.contains(&task.id) {
            old_auto_by_task.entry(task.id.clone()).or_insert_with(|| {
                existing_auto
                    .get(task.id.as_str())
                    .map(|chunks| chunks.iter().map(|&c| c.clone()).collect())
                    .unwrap_or_default()
            });

            let result = scheduler.schedule(build_schedule_input(
                &config,
                vec![task.clone()],
                fixed.clone(),
                free_slots.clone(),
                horizon_end,
                now,
            ))?;

            all_warnings.extend(result.warnings);
            let placed_chunks = result.placed_chunks;

            // Check whether any of the newly placed chunks overlap existing
            // auto-chunks of tasks that have not yet been processed.
            for placed in &placed_chunks {
                for (other_id, other_chunks) in &existing_auto {
                    if processed.contains(*other_id) || *other_id == task.id {
                        continue;
                    }
                    let overlaps = other_chunks.iter().any(|oc| {
                        placed.start_time < oc.end_time && oc.start_time < placed.end_time
                    });
                    if overlaps {
                        affected.insert((*other_id).to_owned());
                    }
                }
            }

            free_slots = subtract_intervals(&free_slots, &chunks_to_occupied(&placed_chunks));
            new_auto_by_task.insert(task.id.clone(), placed_chunks);
        } else if let Some(chunks) = existing_auto.get(task.id.as_str()) {
            free_slots =
                subtract_intervals(&free_slots, &chunks_to_occupied(chunks.iter().copied()));
        }

        processed.insert(task.id.clone());
    }

    let empty_chunks: Vec<Chunk> = Vec::new();
    let all_placed: Vec<Chunk> = new_auto_by_task.values().flatten().cloned().collect();
    let tasks_with_new_auto = task_ids_with_chunks(&all_placed);

    config.last_mutation = Some(now);

    store.with_tx(&mut |tx| {
        for task_id in &affected {
            let old = old_auto_by_task.get(task_id).unwrap_or(&empty_chunks);
            let new = new_auto_by_task.get(task_id).unwrap_or(&empty_chunks);
            let ops = diff_chunks(old, new);
            apply_diff_ops(tx, &ops, now)?;
        }

        sync_task_statuses(
            tx,
            affected.iter().map(String::as_str),
            &tasks_with_new_auto,
            &fixed_task_ids,
            now,
        )?;

        tx.update_config(&config)
    })?;

    retain_horizon_warnings(&mut all_warnings, &all_tasks, horizon_end);
    Ok(ScheduleResult {
        placed_chunks: all_placed,
        warnings: all_warnings,
    })
}

#[cfg(test)]
mod tests;
