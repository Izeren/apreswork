// Copyright 2026 Aleksandr Iushmanov (@izeren)
// SPDX-License-Identifier: Apache-2.0

//! Default scheduling engine — priority-sorted greedy placement.
//!
//! Implements [`Scheduler`] using a greedy algorithm that:
//! 1. Computes remaining duration per task (total minus logged and fixed chunks).
//! 2. Sorts tasks by `(priority DESC, deadline ASC, remaining ASC, title ASC)`.
//! 3. Subtracts fixed/completed chunks from available slots.
//! 4. Places each task greedily into free slots, respecting `no_split`,
//!    `min_chunk_minutes`, and break-enforcement constraints.
//! 5. Emits [`ScheduleWarning`]s for deadline violations and unschedulable tasks.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, Utc};

use crate::domain::enums::ChunkStatus;
use crate::domain::models::{Chunk, Task};
use crate::error::AppError;
use crate::scheduler::slot_finder::{subtract_intervals, OccupiedInterval};
use crate::traits::scheduling::{
    remaining_minutes, scheduling_order, AvailableSlot, ScheduleInput, ScheduleResult,
    ScheduleWarning, Scheduler, WarningKind,
};

/// Stateless default scheduler implementing the greedy placement algorithm.
pub struct DefaultScheduler;

impl Scheduler for DefaultScheduler {
    fn schedule(&self, input: ScheduleInput) -> Result<ScheduleResult, AppError> {
        Ok(schedule_impl(input))
    }
}

/// Whether a task should be deferred because it cannot start within the planning
/// horizon. With `start_date > horizon_end` no slot is eligible (`is_eligible`
/// requires `slot.start >= start_date`), but that is not an "unschedulable"
/// failure — the task simply belongs to a later window, so the caller skips it without a
/// warning when it has remaining minutes. A deadline that itself falls within the horizon is the exception: the
/// task is due before it can start, a genuine conflict that must surface normally.
fn deferred_beyond_horizon(task: &Task, horizon_end: DateTime<Utc>) -> bool {
    task.start_date.is_some_and(|start| {
        start > horizon_end && task.deadline.is_none_or(|deadline| deadline > horizon_end)
    })
}

/// Adds a `DeadlineViolation` warning when the latest fixed chunk of `task` ends after its
/// deadline, so it surfaces in the Status view. The caller uses it only for a task with no
/// remaining minutes.
fn warn_if_fixed_past_deadline(
    task: &Task,
    fixed_by_task: &HashMap<&str, Vec<&Chunk>>,
    warnings: &mut Vec<ScheduleWarning>,
) {
    let fixed = fixed_by_task.get(task.id.as_str()).into_iter().flatten();
    warn_if_latest_end_past_deadline(task, fixed.copied(), warnings);
}

/// Adds a `DeadlineViolation` warning for `task` when the latest end of `chunks` is after its
/// deadline. Nothing is added when the task has no deadline, and nothing is added when `chunks`
/// is empty.
fn warn_if_latest_end_past_deadline<'a>(
    task: &Task,
    chunks: impl IntoIterator<Item = &'a Chunk>,
    warnings: &mut Vec<ScheduleWarning>,
) {
    if let Some(deadline) = task.deadline {
        if let Some(latest_end) = chunks.into_iter().map(|c| c.end_time).max() {
            push_deadline_violation(warnings, task, deadline, latest_end);
        }
    }
}

fn push_warning(warnings: &mut Vec<ScheduleWarning>, task: &Task, kind: WarningKind) {
    warnings.push(ScheduleWarning {
        task_id: task.id.clone(),
        task_title: task.title.clone(),
        kind,
    });
}

/// Adds a `DeadlineViolation` warning for `task` when `earliest_completion` is after `deadline`.
/// A completion at the deadline adds nothing.
fn push_deadline_violation(
    warnings: &mut Vec<ScheduleWarning>,
    task: &Task,
    deadline: DateTime<Utc>,
    earliest_completion: DateTime<Utc>,
) {
    if earliest_completion > deadline {
        push_warning(
            warnings,
            task,
            WarningKind::DeadlineViolation {
                deadline,
                earliest_completion,
            },
        );
    }
}

/// Places the tasks into the slots left after the fixed chunks. Tasks are placed in
/// `scheduling_order`, so higher priority takes slots first. A task with no remaining minutes is
/// skipped, and it adds a `DeadlineViolation` warning when its fixed chunks end after its
/// deadline. A task with remaining minutes that `deferred_beyond_horizon` selects is skipped
/// without a warning. Returns the placed chunks and the warnings.
// TODO(too-many-lines): split; task 019f9907-ed75-7552-8051-5fe4ffd2e01b
#[allow(clippy::too_many_lines)]
fn schedule_impl(input: ScheduleInput) -> ScheduleResult {
    let ScheduleInput {
        tasks,
        existing_fixed_chunks,
        available_slots,
        horizon_end,
        now,
        max_continuous_minutes,
        min_break_minutes,
    } = input;

    let fixed_by_task = group_fixed_by_task(&existing_fixed_chunks);
    let remaining_by_task: HashMap<String, i64> = tasks
        .iter()
        .map(|task| {
            let fixed_minutes: i64 = fixed_by_task.get(task.id.as_str()).map_or(0, |chunks| {
                chunks
                    .iter()
                    .map(|c| (c.end_time - c.start_time).num_minutes())
                    .sum()
            });
            (task.id.clone(), remaining_minutes(task, fixed_minutes))
        })
        .collect();

    let mut tasks = tasks;
    tasks.sort_by(|a, b| {
        scheduling_order(a, b, |id| remaining_by_task.get(id).copied().unwrap_or(0))
    });

    let occupied: Vec<OccupiedInterval> = existing_fixed_chunks
        .iter()
        .map(|c| OccupiedInterval {
            start: c.start_time,
            end: c.end_time,
        })
        .collect();
    let mut free_slots = subtract_intervals(&available_slots, &occupied);

    let mut placed: Vec<Chunk> = Vec::new();
    let mut warnings: Vec<ScheduleWarning> = Vec::new();

    // Key = chunk end time, value = cumulative continuous minutes up to that end.
    let mut timeline: BTreeMap<DateTime<Utc>, i64> = BTreeMap::new();

    for task in &tasks {
        let remaining = remaining_by_task.get(&task.id).copied().unwrap_or(0);

        if remaining <= 0 {
            warn_if_fixed_past_deadline(task, &fixed_by_task, &mut warnings);
            continue;
        }

        if deferred_beyond_horizon(task, horizon_end) {
            continue;
        }

        let task_placed_before = placed.len();
        let mut state = PlacementState {
            free_slots: &mut free_slots,
            placed: &mut placed,
            warnings: &mut warnings,
            timeline: &mut timeline,
            max_cont: max_continuous_minutes,
            min_break: min_break_minutes,
            now,
        };
        if task.no_split {
            place_no_split(task, remaining, &mut state);
        } else {
            place_splittable(task, remaining, &mut state);
        }

        // TODO(M1): for partially-covered tasks (remaining > 0 with fixed chunks),
        // this check has two gaps: (a) if a fixed chunk ends after the deadline but
        // the latest *placed* chunk does not, no warning fires at all; (b) if no
        // chunk is placed (Unschedulable) but fixed chunks extend past the deadline,
        // the deadline check is skipped entirely.
        warn_if_latest_end_past_deadline(task, &placed[task_placed_before..], &mut warnings);
    }

    ScheduleResult {
        placed_chunks: placed,
        warnings,
    }
}

/// Compute the effective start time for a chunk, inserting a break gap if the
/// cumulative continuous work at `slot_start` has reached `max_cont`.
///
/// Returns `slot_start` unchanged when there is a natural gap before the slot,
/// or when the cumulative budget has not yet been exhausted.
/// Returns `slot_start + min_break` when the preceding block is adjacent and
/// has accumulated at least `max_cont` minutes of continuous work (`update_timeline` caps the
/// stored value at `max_cont`).
fn apply_break(
    slot_start: DateTime<Utc>,
    timeline: &BTreeMap<DateTime<Utc>, i64>,
    max_cont: i64,
    min_break: i64,
) -> DateTime<Utc> {
    if timeline
        .get(&slot_start)
        .is_some_and(|&cumulative| cumulative >= max_cont)
    {
        return slot_start + Duration::minutes(min_break);
    }
    slot_start
}

/// Record a placed chunk's contribution to the cumulative continuous work
/// timeline.
///
/// If the chunk is adjacent to an existing timeline entry (i.e. a previous
/// chunk ended exactly at `chunk_start`), the cumulative value is carried
/// forward. The old entry is preserved as-is; only the new end-time key is
/// inserted (or updated if it already exists, which can happen when two tasks
/// produce chunks ending at the same time).
/// The stored cumulative value is capped at `max_cont`.
fn update_timeline(
    timeline: &mut BTreeMap<DateTime<Utc>, i64>,
    chunk_start: DateTime<Utc>,
    chunk_end: DateTime<Utc>,
    chunk_duration: i64,
    max_cont: i64,
) {
    let carried = timeline.get(&chunk_start).copied().unwrap_or(0);

    // The cap avoids unbounded growth. See place_no_split for tasks over the budget.
    let cumulative = (carried + chunk_duration).min(max_cont);

    timeline.insert(chunk_end, cumulative);
}

/// Bundled into one struct so `place_no_split` and `place_splittable` share a single parameter
/// instead of passing each of these values as a separate argument.
struct PlacementState<'a> {
    free_slots: &'a mut Vec<AvailableSlot>,
    placed: &'a mut Vec<Chunk>,
    warnings: &'a mut Vec<ScheduleWarning>,
    timeline: &'a mut BTreeMap<DateTime<Utc>, i64>,
    max_cont: i64,
    min_break: i64,
    now: DateTime<Utc>,
}

/// Place a `no_split` task as a single chunk into the first eligible slot that
/// can accommodate the entire remaining duration.
/// If a chunk that ends at the slot start has reached the continuous work cap, the chunk starts
/// `min_break` after the slot start, and the fit check uses that start.
///
/// Per spec §5.3 exception: a `no_split` task longer than `max_cont` is placed
/// as a single block (violating the continuous cap), but `update_timeline` is
/// called so that a break is enforced after it for subsequent tasks.
/// If no slot fits, an `Unschedulable` warning is added and the task is not placed.
fn place_no_split(task: &Task, remaining: i64, state: &mut PlacementState) {
    for slot_idx in 0..state.free_slots.len() {
        let slot = &state.free_slots[slot_idx];
        if !is_eligible(slot, task) {
            continue;
        }

        let eff_start = apply_break(slot.start, state.timeline, state.max_cont, state.min_break);
        let available = (slot.end - eff_start).num_minutes();
        if available < remaining {
            continue;
        }

        commit_chunk(task, slot_idx, eff_start, remaining, state);
        return;
    }

    push_warning(
        state.warnings,
        task,
        WarningKind::Unschedulable {
            reason: format!("no single slot large enough for {remaining} minutes (no_split=true)"),
        },
    );
}

/// Place a splittable task greedily across multiple slots, respecting
/// `min_chunk_minutes`, break-enforcement, and the continuous work cap.
/// A remainder at or below `min_chunk_minutes` needs a slot at least that wide, and the continuous
/// work cap can cut it into shorter chunks. Minutes that no slot can hold add an `Unschedulable`
/// warning.
// TODO(too-many-lines): see schedule_impl
#[allow(clippy::too_many_lines)]
fn place_splittable(task: &Task, remaining: i64, state: &mut PlacementState) {
    let mut remaining = remaining;
    let mut slot_idx = 0usize;

    while remaining > 0 && slot_idx < state.free_slots.len() {
        let slot = &state.free_slots[slot_idx];

        if !is_eligible(slot, task) {
            slot_idx += 1;
            continue;
        }

        let eff_start = apply_break(slot.start, state.timeline, state.max_cont, state.min_break);

        if eff_start >= slot.end {
            slot_idx += 1;
            continue;
        }

        let available_in_slot = (slot.end - eff_start).num_minutes();

        let mut chunk_dur = remaining.min(available_in_slot);

        let cont_budget = state.max_cont - state.timeline.get(&eff_start).copied().unwrap_or(0);
        chunk_dur = chunk_dur.min(cont_budget);

        if chunk_dur < task.min_chunk_minutes {
            if remaining <= task.min_chunk_minutes {
                // Without the budget guard a `min_break = 0` config produces zero-length
                // chunks and an infinite loop because `consume_slot` leaves the slot
                // unchanged.
                if available_in_slot < task.min_chunk_minutes || chunk_dur <= 0 {
                    slot_idx += 1;
                    continue;
                }
            } else {
                slot_idx += 1;
                continue;
            }
        }

        commit_chunk(task, slot_idx, eff_start, chunk_dur, state);
        remaining -= chunk_dur;
        // Do NOT increment slot_idx — consume_slot may have left a remainder
        // fragment at the same index.
    }

    if remaining > 0 {
        push_warning(
            state.warnings,
            task,
            WarningKind::Unschedulable {
                reason: format!(
                    "{remaining} minutes could not be scheduled (insufficient slot capacity)"
                ),
            },
        );
    }
}

fn commit_chunk(
    task: &Task,
    slot_idx: usize,
    start: DateTime<Utc>,
    duration_minutes: i64,
    state: &mut PlacementState,
) {
    let chunk = make_chunk(task, start, duration_minutes, state.now);
    let end = chunk.end_time;
    consume_slot(state.free_slots, slot_idx, start, end);
    update_timeline(state.timeline, start, end, duration_minutes, state.max_cont);
    state.placed.push(chunk);
}

/// Remove the slot at `slot_idx` and insert up to two fragments for the
/// portions of the slot that fall before and after `[chunk_start, chunk_end)`.
/// Fragments are inserted in sorted order at `slot_idx`.
/// Panics when `slot_idx` is not less than `free_slots.len()`.
fn consume_slot(
    free_slots: &mut Vec<AvailableSlot>,
    slot_idx: usize,
    chunk_start: DateTime<Utc>,
    chunk_end: DateTime<Utc>,
) {
    let AvailableSlot {
        start: slot_start,
        end: slot_end,
        schedule_id,
    } = free_slots.remove(slot_idx);

    let mut insert_pos = slot_idx;
    if slot_start < chunk_start {
        free_slots.insert(
            insert_pos,
            AvailableSlot {
                start: slot_start,
                end: chunk_start,
                schedule_id: schedule_id.clone(),
            },
        );
        insert_pos += 1;
    }

    if chunk_end < slot_end {
        free_slots.insert(
            insert_pos,
            AvailableSlot {
                start: chunk_end,
                end: slot_end,
                schedule_id,
            },
        );
    }
}

/// A slot is eligible for a task if:
/// 1. Their `schedule_id`s match (schedule affinity), and
/// 2. The slot starts on or after the task's `start_date` (if set).
#[inline]
fn is_eligible(slot: &AvailableSlot, task: &Task) -> bool {
    slot.schedule_id == task.schedule_id
        && task
            .start_date
            .is_none_or(|start_date| slot.start >= start_date)
}

/// Builds a new `Scheduled` chunk of `task`, starting at `start` and lasting `duration_minutes`.
/// The id is a new `UUIDv7` stamped with `now`; a `now` before the Unix epoch gives the id no
/// whole seconds and keeps its fraction.
/// `created_at` and `updated_at` are both `now`. The chunk is not fixed and has no logged minutes.
fn make_chunk(
    task: &Task,
    start: DateTime<Utc>,
    duration_minutes: i64,
    now: DateTime<Utc>,
) -> Chunk {
    let stamp = uuid::Timestamp::from_unix(
        uuid::NoContext,
        u64::try_from(now.timestamp()).unwrap_or_default(),
        now.timestamp_subsec_nanos(),
    );
    Chunk {
        id: uuid::Uuid::new_v7(stamp).to_string(),
        task_id: task.id.clone(),
        start_time: start,
        end_time: start + Duration::minutes(duration_minutes),
        status: ChunkStatus::Scheduled,
        is_fixed: false,
        logged_minutes: None,
        completed_at: None,
        google_event_id: None,
        created_at: now,
        updated_at: now,
    }
}

/// Groups the chunks by `task_id`, keeping their input order inside each group.
fn group_fixed_by_task(chunks: &[Chunk]) -> HashMap<&str, Vec<&Chunk>> {
    let mut map: HashMap<&str, Vec<&Chunk>> = HashMap::new();
    for chunk in chunks {
        map.entry(chunk.task_id.as_str()).or_default().push(chunk);
    }
    map
}

#[cfg(test)]
mod tests;
