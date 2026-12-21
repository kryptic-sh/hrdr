//! `cron_create` / `cron_cancel` / `cron_list` — recurring reminders that nudge
//! the model at a set schedule.
//!
//! The model creates a cron with a 5-field cron expression plus the reminder
//! content; a per-cron scheduler task sleeps until each next fire and delivers
//! the reminder into the conversation as a finished [`BackgroundTask`] — the
//! same spawn-return-deliver contract background `shell` commands use, so a fire mid-turn is
//! drained at the next request and a fire while idle wakes the model. The cron
//! persists with the session and its scheduler is re-armed on resume.
//!
//! The nudge message each fire delivers ends by telling the model it can
//! cancel the cron if the goal behind it is already achieved — the model's
//! own escape hatch, so a reminder whose purpose is done stops firing.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use jiff::{
    SignedDuration, ZonedDateTime,
    tz::{AmbiguousOffset, TimeZone},
};
use serde_json::json;

use crate::{BackgroundKind, BackgroundTask, CronItem, Tool, ToolContext};

/// How far ahead `next_fire` scans before declaring a schedule unreachable. A
/// cron like `0 0 29 2 *` (Feb 29) legitimately needs four years; anything
/// rarer than that is a mistake worth refusing at create time rather than a
/// scheduler that never fires.
const NEXT_FIRE_HORIZON_DAYS: i64 = 4 * 366;

// ---- cron_create / cron_cancel / cron_list ----
//
// Three tools instead of one `op`-enum `cron`: each verb has its own exact
// schema, so no call carries fields meaningless to it.
//
// All three are `read_only` in the registry's sense — *does not mutate the
// working tree*: they read or change a `Vec<CronItem>` behind a mutex in the
// agent's own [`ToolContext`], and the scheduler a create spawns only ever
// pushes a `BackgroundTask` — no file, no process, nothing outside this
// agent's memory.

pub struct CronCreateTool;

#[async_trait]
impl Tool for CronCreateTool {
    fn name(&self) -> &'static str {
        "cron_create"
    }
    fn description(&self) -> &'static str {
        "Create a recurring reminder: the harness delivers `content` to you each time the \
         schedule fires, waking you between turns. `schedule` is a 5-field cron expression \
         (`minute hour day-of-month month day-of-week`; `*`, `*/n`, `a-b`, `a,b` supported; \
         day-of-week 0-7, both 0 and 7 are Sunday). Returns the cron's `#N` id. When a \
         reminder's goal is already met, stop it with `cron_cancel` rather than letting it \
         keep firing; see every cron with `cron_list`."
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "schedule": {
                    "type": "string",
                    "description": "5-field cron expression, e.g. `*/30 * * * *` (every 30 \
                                    minutes) or `0 9 * * 1-5` (9am weekdays)."
                },
                "content": {
                    "type": "string",
                    "description": "The reminder delivered to you at each fire."
                }
            },
            "required": ["schedule", "content"]
        })
    }
    /// See the note above [`CronCreateTool`].
    fn read_only(&self) -> bool {
        true
    }
    /// …but opt back out of concurrency, which `read_only` would otherwise
    /// imply: `cron_create` and `cron_cancel` change the same shared list, so
    /// two of them in one batch are order-sensitive — sequential keeps "the
    /// last call the model made is the list it gets".
    fn concurrent(&self) -> bool {
        false
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let a: CreateArgs = crate::tool_args("cron_create", args)?;
        let schedule = a
            .schedule
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("`cron_create` needs a non-empty `schedule`"))?;
        let content = a
            .content
            .map(|content| crate::normalize_cron_goal_content(&content))
            .filter(|content| !content.is_empty())
            .ok_or_else(|| anyhow!("`cron_create` needs a non-empty `content`"))?;
        // Validate before minting: a schedule that never fires within the
        // horizon is a mistake the model should hear about now, not a scheduler
        // that silently does nothing.
        parse_schedule(&schedule).map_err(|e| anyhow!("invalid schedule `{schedule}`: {e}"))?;
        if next_fire(&schedule, ZonedDateTime::now()).is_none() {
            bail!(
                "schedule `{schedule}` never fires within the next {} days — \
                 is that what you meant?",
                NEXT_FIRE_HORIZON_DAYS
            );
        }
        let mut crons = ctx
            .crons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = ctx.ids.next();
        crons.push(CronItem {
            id,
            schedule: schedule.trim().to_string(),
            content,
        });
        // Spawn the scheduler AFTER the entry exists, so the task's first lock
        // finds itself addressable.
        arm_cron(ctx, id);
        Ok(format!(
            "cron #{id} set: `{}` — you'll be reminded every time it fires.\n\n\
             Reminder content: {}\n\n\
             Cancel it with `cron_cancel` (`id: {id}`) when its goal is achieved or no \
             longer wanted. End your turn; the reminder arrives on schedule.",
            crons.last().unwrap().schedule,
            crons.last().unwrap().content
        ))
    }
}

pub struct CronCancelTool;

#[async_trait]
impl Tool for CronCancelTool {
    fn name(&self) -> &'static str {
        "cron_cancel"
    }
    fn description(&self) -> &'static str {
        "Stop a recurring reminder by its `#N` id, from `cron_list` or the `cron_create` result: \
         one that is no longer needed — its goal achieved or abandoned. It will not fire again, \
         and a fire not yet delivered is dropped."
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "integer",
                    "description": "The cron's `#N` id, from `cron_list` or the `cron_create` \
                                    result."
                }
            },
            "required": ["id"]
        })
    }
    /// See the note above [`CronCreateTool`].
    fn read_only(&self) -> bool {
        true
    }
    /// See [`CronCreateTool::concurrent`].
    fn concurrent(&self) -> bool {
        false
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let a: CancelArgs = crate::tool_args("cron_cancel", args)?;
        let id = a.id.ok_or_else(|| anyhow!("`cron_cancel` needs an `id`"))?;
        let mut crons = ctx
            .crons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(cron) = crons.iter().find(|c| c.id == id) else {
            bail!("no cron #{id}. Ids come from `cron_list` or a `cron_create` result.");
        };
        let schedule = cron.schedule.clone();
        crons.retain(|c| c.id != id);
        // A reminder already fired but not yet delivered must not land after
        // the cancel: mark any pending delivery for this cron.
        cancel_pending_deliveries(ctx, id);
        // The scheduler may be mid-sleep until the next fire (hours or days
        // away) — clear its armed mark now so a later recreate is not blocked
        // by a task that will only notice the cancel then.
        drop(crons);
        mark_unarmed(ctx, id);
        Ok(format!(
            "cron #{id} cancelled (`{schedule}`). It will not fire again."
        ))
    }
}

pub struct CronListTool;

#[async_trait]
impl Tool for CronListTool {
    fn name(&self) -> &'static str {
        "cron_list"
    }
    fn description(&self) -> &'static str {
        "Show every recurring reminder: each cron's `#N` id, schedule and content. Read-only; \
         add one with `cron_create`, stop one with `cron_cancel`."
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }
    /// Reads the agent's own list and changes nothing, so it keeps the
    /// concurrency `read_only` implies: a batch runs a non-concurrent call as a
    /// barrier, so a `cron_list` after a `cron_create` still sees the new cron.
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(&self, _args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let crons = ctx
            .crons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if crons.is_empty() {
            return Ok("(no crons)".to_string());
        }
        let mut out = String::new();
        for c in crons.iter() {
            out.push_str(&format!("#{} `{}` — {}\n", c.id, c.schedule, c.content));
        }
        Ok(out)
    }
}

#[derive(serde::Deserialize)]
struct CreateArgs {
    #[serde(default)]
    schedule: Option<String>,
    #[serde(default)]
    content: Option<String>,
}

#[derive(serde::Deserialize)]
struct CancelArgs {
    #[serde(default, deserialize_with = "crate::de_optional_id")]
    id: Option<u64>,
}

// ---- cron expression parsing + next-fire computation ----

/// A parsed 5-field cron schedule. `*` in a field is represented by a full
/// range; the Vixie day-of-week/day-of-month OR rule is derived from which of
/// the two is a wildcard (`dom_restricted`/`dow_restricted`).
#[derive(Debug, Clone)]
struct Schedule {
    minute: Vec<u32>,
    hour: Vec<u32>,
    dom: Vec<u32>,
    month: Vec<u32>,
    dow: Vec<u32>,
    dom_restricted: bool,
    dow_restricted: bool,
}

/// Parse a 5-field cron expression. Supported in each field: `*`, `*/n`,
/// `a-b`, `a-b/n`, `a,b,c`, and single values. Day-of-week is 0-7 (0 and 7 are
/// both Sunday). Month and weekday *names* (JAN, MON, …) are deliberately not
/// accepted — the model gets one consistent spelling to learn.
fn parse_schedule(expr: &str) -> Result<Schedule> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        bail!(
            "expected 5 fields (minute hour dom month dow), got {}",
            fields.len()
        );
    }
    let minute = parse_field(fields[0], 0, 59)?;
    let hour = parse_field(fields[1], 0, 23)?;
    let dom = parse_field(fields[2], 1, 31)?;
    let month = parse_field(fields[3], 1, 12)?;
    let dow = parse_field(fields[4], 0, 7)?;
    // Vixie cron: a restricted day-of-week plus a restricted day-of-month means
    // "either may match". A `*` on one side means that side always matches, so
    // the other side alone decides.
    let dom_restricted = !is_wildcard(fields[2]);
    let dow_restricted = !is_wildcard(fields[4]);
    Ok(Schedule {
        minute,
        hour,
        dom,
        month,
        dow,
        dom_restricted,
        dow_restricted,
    })
}

fn is_wildcard(field: &str) -> bool {
    field == "*" || field.starts_with("*/")
}

/// Parse one field into the set of values it matches. `*` expands to the whole
/// range; `*/n` to every n-th value; `a-b` (optionally `/n`) to the range (or
/// every n-th of it); `a,b,c` to the union. The Vixie convention that `7`
/// means Sunday is normalized to 0.
fn parse_field(field: &str, lo: u32, hi: u32) -> Result<Vec<u32>> {
    let mut out = Vec::new();
    for part in field.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, s.parse::<u32>().map_err(|_| anyhow!("bad step `{s}`"))?),
            None => (part, 1),
        };
        if step == 0 {
            bail!("step cannot be 0");
        }
        let (start, end) = match range {
            "*" => (lo, hi),
            r if r.contains('-') => {
                let (a, b) = r
                    .split_once('-')
                    .ok_or_else(|| anyhow!("bad range `{r}`"))?;
                (a.parse::<u32>()?, b.parse::<u32>()?)
            }
            single => {
                let v = single.parse::<u32>()?;
                (v, v)
            }
        };
        if start < lo || end > hi || start > end {
            bail!("values in `{part}` must lie in {lo}..={hi}");
        }
        for v in (start..=end).step_by(step as usize) {
            // Normalize 7 → 0 (Sunday) for day-of-week only.
            let v = if hi == 7 && v == 7 { 0 } else { v };
            if !out.contains(&v) {
                out.push(v);
            }
        }
    }
    if out.is_empty() {
        bail!("field `{field}` matches nothing");
    }
    out.sort_unstable();
    Ok(out)
}

/// Whether `t`'s day satisfies the Vixie day rule: with both day-of-month and
/// day-of-week restricted, either may match; with either side a wildcard, only
/// the restricted side decides.
fn day_hit(sched: &Schedule, t: &ZonedDateTime) -> bool {
    let dom_hit = sched.dom.contains(&(t.day() as u32));
    let dow_hit = sched
        .dow
        .contains(&(t.weekday().to_sunday_zero_offset() as u32));
    if sched.dom_restricted && sched.dow_restricted {
        dom_hit || dow_hit
    } else {
        dom_hit && dow_hit
    }
}

fn matches(sched: &Schedule, t: &ZonedDateTime) -> bool {
    sched.month.contains(&(t.month() as u32))
        && day_hit(sched, t)
        && sched.hour.contains(&(t.hour() as u32))
        && sched.minute.contains(&(t.minute() as u32))
}

/// The next fire strictly after `from`, or `None` when the schedule never
/// fires within [`NEXT_FIRE_HORIZON_DAYS`]. Fast-forwards by the coarsest
/// failing unit instead of stepping minute by minute — a failing month rules
/// out the whole month, a failing day the whole day — so a yearly schedule
/// costs ~526 K iterations of the old walk and a Feb-29 one ~2.1 M. Every jump
/// lands on an instant that could still match (a skipped hour, say a DST
/// spring-forward gap, is stepped over, not leapt near), so the earliest match
/// is identical to the minute walk; the horizon still caps the never-fires
/// case.
fn next_fire(expr: &str, from: ZonedDateTime) -> Option<ZonedDateTime> {
    let sched = parse_schedule(expr).ok()?;
    let horizon = from
        .checked_add(SignedDuration::from_hours(NEXT_FIRE_HORIZON_DAYS * 24))
        .ok()?;
    let mut cand = from.checked_add(SignedDuration::from_mins(1)).ok()?;
    loop {
        if cand > horizon {
            return None;
        }
        if matches(&sched, &cand) {
            return Some(cand);
        }
        if !sched.month.contains(&(cand.month() as u32)) {
            cand = next_month_start(&sched, &cand)?;
        } else if !day_hit(&sched, &cand) {
            cand = next_local_midnight(&cand)?;
        } else if !sched.hour.contains(&(cand.hour() as u32)) {
            match next_hour_start(&sched, &cand) {
                Some(t) => cand = t,
                None => cand = next_local_midnight(&cand)?,
            }
        } else {
            // The hour matches but the minute does not: step to the next
            // matching minute, or escalate past the hour when exhausted.
            let Some(&m) = sched.minute.iter().find(|&&m| m > cand.minute() as u32) else {
                match next_hour_start(&sched, &cand) {
                    Some(t) => cand = t,
                    None => cand = next_local_midnight(&cand)?,
                }
                continue;
            };
            // m comes from a 0..=59 field, so setting the minute cannot fail;
            // the fallback only exists to keep the loop total.
            cand = cand
                .with()
                .minute(m as i8)
                .build()
                .ok()
                .or_else(|| cand.checked_add(SignedDuration::from_mins(1)).ok())?;
        }
    }
}

/// The first day of the next month whose number is in `sched.month` (wrapping
/// into the next year), at its earliest local instant.
fn next_month_start(sched: &Schedule, from: &ZonedDateTime) -> Option<ZonedDateTime> {
    let (mut year, mut month) = (from.year(), from.month() as u32);
    loop {
        month += 1;
        if month > 12 {
            month = 1;
            year = year.checked_add(1)?;
        }
        if sched.month.contains(&month) {
            break;
        }
    }
    let date = jiff::civil::Date::new(year, month as i8, 1).ok()?;
    start_of_local_day(from.time_zone(), date)
}

/// The next matching hour after `from`'s hour on the same day, at minute 0 —
/// `None` when the hour list is exhausted (the caller moves to the next day).
/// An hour swallowed by a DST gap is stepped over, not returned as `None`.
fn next_hour_start(sched: &Schedule, from: &ZonedDateTime) -> Option<ZonedDateTime> {
    sched
        .hour
        .iter()
        .filter(|&&h| h > from.hour() as u32)
        .find_map(|&h| {
            to_local_datetime(
                from.time_zone(),
                from.year(),
                from.month(),
                from.day(),
                h as i8,
                0,
                0,
            )
        })
}

/// The earliest existing local instant on `date`: local midnight when it
/// exists, or the first instant after a midnight spring-forward gap (e.g.
/// `America/Havana`, `America/Sao_Paulo`).
fn start_of_local_day(tz: &TimeZone, date: jiff::civil::Date) -> Option<ZonedDateTime> {
    to_local_datetime(tz, date.year(), date.month(), date.day(), 0, 0, 0).or_else(|| {
        tz.to_ambiguous_zoned_datetime(date.at(0, 0, 0, 0))
            .later()
            .ok()
    })
}

/// The earliest existing local instant of the next calendar day.
fn next_local_midnight(from: &ZonedDateTime) -> Option<ZonedDateTime> {
    let next_date = from.date().tomorrow().ok()?;
    start_of_local_day(from.time_zone(), next_date)
}

/// Resolve civil wall-clock components against `tz`, choosing the earlier
/// instant when a fall-back fold makes the wall time ambiguous; `None` when
/// it does not exist (a spring-forward gap).
fn to_local_datetime(
    tz: &TimeZone,
    year: i16,
    month: i8,
    day: i8,
    hour: i8,
    minute: i8,
    second: i8,
) -> Option<ZonedDateTime> {
    let dt = jiff::civil::DateTime::new(year, month, day, hour, minute, second, 0).ok()?;
    let amb = tz.to_ambiguous_zoned_datetime(dt);
    match amb.offset() {
        AmbiguousOffset::Gap { .. } => None,
        AmbiguousOffset::Unambiguous { .. } | AmbiguousOffset::Fold { .. } => amb.earlier().ok(),
    }
}

// ---- the per-cron scheduler task ----

/// Spawn a scheduler task for every cron in `ctx.crons` that does not already
/// have one — idempotent, so it is safe to call on every resume and after each
/// `cron_create` (the create path arms just its own cron via `arm_cron`).
pub fn arm_crons(ctx: &ToolContext) {
    let ids: Vec<u64> = {
        let crons = ctx
            .crons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crons.iter().map(|c| c.id).collect()
    };
    for id in ids {
        arm_cron(ctx, id);
    }
}

/// Spawn the scheduler task for cron `id` if it is not already armed. The
/// armed-set makes create + resume + `/clear`-then-recreate all safe: a cron
/// that already has a live task is not double-spawned (two tasks would race to
/// deliver the same fire).
fn arm_cron(ctx: &ToolContext, id: u64) {
    {
        let mut armed = ctx
            .cron_armed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !armed.insert(id) {
            return; // already armed
        }
    }
    let mut poller_ctx = ctx.clone();
    poller_ctx.stream = None;
    tokio::spawn(async move {
        run_scheduler(poller_ctx, id).await;
    });
}

/// The scheduler loop: sleep until the next fire, deliver the reminder, repeat.
/// Exits when the cron is cancelled (its entry vanishes from the shared list),
/// clearing its armed mark so a later recreate re-arms cleanly.
async fn run_scheduler(ctx: ToolContext, id: u64) {
    loop {
        let schedule = {
            let crons = ctx
                .crons
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match crons.iter().find(|c| c.id == id) {
                Some(c) => c.schedule.clone(),
                None => {
                    drop(crons);
                    mark_unarmed(&ctx, id);
                    return; // cancelled (or /clear, or teardown)
                }
            }
        };
        let Some(next) = next_fire(&schedule, ZonedDateTime::now()) else {
            // Unreachable after create-time validation, but a schedule edited on
            // disk between resume and arm must not spin: stop quietly.
            mark_unarmed(&ctx, id);
            return;
        };
        let wait = Duration::try_from(next.duration_since(&ZonedDateTime::now()))
            .unwrap_or(Duration::ZERO);
        tokio::time::sleep(wait).await;
        // Deliver the fire atomically with respect to `cron_cancel`: the
        // existence check and the push share `deliver`'s crons →
        // background_tasks lock order, so a cancel that landed during the sleep
        // either left no cron to find (deliver returns false) or marks the
        // just-pushed delivery cancelled before it can be delivered.
        if !deliver(&ctx, id) {
            mark_unarmed(&ctx, id);
            return;
        }
    }
}

/// Clear a cron's armed mark — the scheduler calls this on every exit path so
/// a later recreate (same id, after `/clear` + fresh crons, or a resume racing
/// a dying task) re-arms instead of silently skipping.
fn mark_unarmed(ctx: &ToolContext, id: u64) {
    let mut armed = ctx
        .cron_armed
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    armed.remove(&id);
}

/// Deliver one fire as a finished `BackgroundTask` — `drain_background`
/// (mid-turn) or the frontend's idle wake delivers it into the conversation
/// like a finished background command. The message ends with the cancel hint — the model's
/// reminder to stop the cron once its goal is achieved.
///
/// Returns false when the cron no longer exists (cancelled or cleared while
/// the scheduler slept): nothing is pushed, and the caller clears the armed
/// mark and exits. The existence check and the push run under the crons lock
/// (then the background_tasks lock — the same order `cron_cancel` holds them),
/// so they are atomic with respect to a `cron_cancel`: one that runs before
/// leaves no cron to find, one that runs after marks this delivery cancelled.
fn deliver(ctx: &ToolContext, cron_id: u64) -> bool {
    let crons = ctx
        .crons
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(content) = crons.iter().find(|c| c.id == cron_id) else {
        return false;
    };
    let id = ctx.ids.next();
    let label = format!(
        "cron #{cron_id}: {}",
        crate::truncate(&content.content, 60).replace(['\n', '\r'], " ")
    );
    let result = format!(
        "[Cron reminder #{cron_id}] {}\n\n\
         If the goal behind this reminder is already achieved, cancel this cron with \
         `cron_cancel` (`id: {cron_id}`) — say plainly why.",
        content.content
    );
    let mut v = ctx
        .background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    v.push(BackgroundTask {
        id,
        kind: BackgroundKind::Cron,
        tool_id: None,
        label,
        log: String::new(),
        done: true,
        result: Some(result),
        delivered: false,
        cancelled: false,
        finished_at: Some(std::time::SystemTime::now()),
        ..Default::default()
    });
    true
}

/// Mark any not-yet-delivered `BackgroundKind::Cron` delivery for this cron as
/// cancelled, so a fire that landed just before `cron_cancel` is not delivered
/// after it.
fn cancel_pending_deliveries(ctx: &ToolContext, cron_id: u64) {
    let label_prefix = format!("cron #{cron_id}:");
    let mut v = ctx
        .background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for t in v.iter_mut() {
        if t.kind == BackgroundKind::Cron && t.label.starts_with(&label_prefix) {
            t.cancelled = true;
            t.done = true;
            t.finished_at = Some(std::time::SystemTime::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_dt(year: i16, month: i8, day: i8, hour: i8, minute: i8, second: i8) -> ZonedDateTime {
        to_local_datetime(&TimeZone::system(), year, month, day, hour, minute, second).unwrap()
    }

    /// Arm every cron in the shared list — the same call the agent makes on
    /// resume. Exposed for tests via the tool's own create path; here we test
    /// the pieces directly.
    #[test]
    fn parse_field_expands_star_step_range_and_list() {
        assert_eq!(
            parse_field("*", 0, 59).unwrap(),
            (0..=59).collect::<Vec<_>>()
        );
        assert_eq!(parse_field("*/15", 0, 59).unwrap(), vec![0, 15, 30, 45]);
        assert_eq!(parse_field("1-5", 0, 23).unwrap(), vec![1, 2, 3, 4, 5]);
        assert_eq!(parse_field("0-30/10", 0, 59).unwrap(), vec![0, 10, 20, 30]);
        assert_eq!(parse_field("1,2,5", 0, 59).unwrap(), vec![1, 2, 5]);
        assert_eq!(
            parse_field("7", 0, 7).unwrap(),
            vec![0],
            "7 normalizes to Sunday"
        );
    }

    #[test]
    fn parse_field_rejects_out_of_range_and_zero_step() {
        assert!(parse_field("60", 0, 59).is_err());
        assert!(parse_field("*/0", 0, 59).is_err());
        assert!(parse_field("5-2", 0, 59).is_err());
    }

    #[test]
    fn next_fire_honors_minute_hour_and_month() {
        // Every 30 minutes, starting just after :25 → the :30 mark of the same hour.
        let from = local_dt(2026, 8, 30, 10, 25, 0);
        let next = next_fire("*/30 * * * *", from.clone()).unwrap();
        assert_eq!((next.hour(), next.minute()), (10, 30), "{next}");

        // Daily 9am; from 10:25 today → tomorrow 09:00.
        let next = next_fire("0 9 * * *", from).unwrap();
        assert_eq!(
            (next.month(), next.day(), next.hour(), next.minute()),
            (8, 31, 9, 0),
            "{next}"
        );

        // Weekday 9am; from Sat 2026-08-29 10:25 → Mon 2026-08-31 09:00.
        let from_sat = local_dt(2026, 8, 29, 10, 25, 0);
        assert_eq!(from_sat.weekday().to_sunday_zero_offset(), 6, "Saturday");
        let next = next_fire("0 9 * * 1-5", from_sat).unwrap();
        assert_eq!(
            (next.weekday().to_sunday_zero_offset(), next.hour()),
            (1, 9),
            "{next}"
        );
        assert_eq!(next.day(), 31, "{next}");
    }

    #[test]
    fn next_fire_applies_the_vixie_dom_dow_or_rule() {
        // dom=13 AND dow=Mon both restricted → either matches (OR): the next
        // Monday OR the 13th, whichever comes first. From 2026-08-10 (a
        // Monday) → that same Monday 10:30, because Monday matches.
        let from = local_dt(2026, 8, 10, 10, 0, 0);
        assert_eq!(from.weekday().to_sunday_zero_offset(), 1, "Monday");
        let next = next_fire("30 10 13 * 1", from).unwrap();
        assert_eq!(next.day(), 10, "Monday wins over the 13th: {next}");

        // dom=1 with dow=* → the AND side is a wildcard, so only the 1st matters.
        let from = local_dt(2026, 8, 10, 10, 0, 0);
        let next = next_fire("30 10 1 * *", from).unwrap();
        assert_eq!((next.month(), next.day()), (9, 1), "{next}");
    }

    #[test]
    fn next_fire_finds_feb_29_within_the_horizon() {
        let from = local_dt(2026, 8, 30, 0, 0, 0);
        let next = next_fire("0 0 29 2 *", from).unwrap();
        assert_eq!((next.month(), next.day()), (2, 29), "{next}");
    }

    #[test]
    fn next_fire_returns_none_for_a_schedule_that_never_fires() {
        let from = local_dt(2026, 8, 30, 0, 0, 0);
        // Feb 30 does not exist — the horizon is 4 years, and no Feb has 30 days.
        assert!(next_fire("0 0 30 2 *", from).is_none());
    }

    /// The month-jump + day-scan fast-forward must reproduce the minute walk's
    /// earliest-match result for a far-away yearly schedule, including the
    /// year wrap.
    #[test]
    fn next_fire_fast_forwards_across_months_to_the_yearly_fire() {
        let from = local_dt(2026, 1, 3, 14, 12, 0);
        let next = next_fire("30 9 13 6 *", from).unwrap();
        assert_eq!(
            (
                next.year(),
                next.month(),
                next.day(),
                next.hour(),
                next.minute()
            ),
            (2026, 6, 13, 9, 30),
            "{next}"
        );
        // The only fire within ~a year is after the year boundary: the month
        // list wraps to January of the next year.
        let from = local_dt(2026, 11, 20, 23, 59, 0);
        let next = next_fire("0 0 1 1 *", from).unwrap();
        assert_eq!(
            (next.year(), next.month(), next.day()),
            (2027, 1, 1),
            "{next}"
        );
    }

    /// A minutes list exhausted within the current hour escalates to the next
    /// matching hour, not to the next day.
    #[test]
    fn next_fire_escalates_minutes_to_the_next_hour() {
        let from = local_dt(2026, 8, 30, 10, 50, 0);
        let next = next_fire("45 * * * *", from).unwrap();
        assert_eq!((next.hour(), next.minute()), (11, 45), "{next}");
    }

    /// DST transitions: a spring-forward gap has no local instant (stepped over
    /// rather than looping backward into the pre-gap hour), and a fall-back
    /// fold picks the earlier offset.
    #[test]
    fn next_fire_handles_dst_spring_forward_gap_and_fall_back_fold() {
        let tz = TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        // 2026-03-08 02:00..02:59 does not exist in EST5EDT.
        assert!(to_local_datetime(&tz, 2026, 3, 8, 2, 0, 0).is_none());
        let before_gap = to_local_datetime(&tz, 2026, 3, 8, 1, 30, 0).unwrap();
        let next_2am = next_fire("0 2 * * *", before_gap.clone()).unwrap();
        assert_eq!(
            (
                next_2am.month(),
                next_2am.day(),
                next_2am.hour(),
                next_2am.minute()
            ),
            (3, 9, 2, 0),
            "skipped 02:00 on spring-forward day lands on the next day: {next_2am}"
        );
        let next_3am = next_fire("0 3 * * *", before_gap).unwrap();
        assert_eq!(
            (
                next_3am.month(),
                next_3am.day(),
                next_3am.hour(),
                next_3am.minute()
            ),
            (3, 8, 3, 0),
            "hour after the gap fires the same morning: {next_3am}"
        );

        // 2026-11-01 01:30 occurs twice (EDT -04:00 then EST -05:00): earlier wins.
        let fold = to_local_datetime(&tz, 2026, 11, 1, 1, 30, 0).unwrap();
        assert_eq!(
            fold.offset(),
            jiff::tz::offset(-4),
            "earlier fold offset: {fold}"
        );

        // 2026-11-01 (25-hour fall-back Sunday) at 00:30 with !day_hit: calendar
        // stepping must advance to Monday rather than looping on 2026-11-01.
        let fall_back_morning = to_local_datetime(&tz, 2026, 11, 1, 0, 30, 0).unwrap();
        let next_mon = next_fire("0 9 * * 1", fall_back_morning).unwrap();
        assert_eq!(
            (
                next_mon.year(),
                next_mon.month(),
                next_mon.day(),
                next_mon.hour(),
                next_mon.minute()
            ),
            (2026, 11, 2, 9, 0),
            "fall-back morning steps to next calendar day: {next_mon}"
        );

        // 2026-03-07 23:30 (night before 23-hour spring-forward day): calendar
        // stepping must land on 2026-03-08 rather than skipping past it to 2026-03-09.
        let before_spring_day = to_local_datetime(&tz, 2026, 3, 7, 23, 30, 0).unwrap();
        let next_mar8 = next_fire("0 9 8 3 *", before_spring_day).unwrap();
        assert_eq!(
            (
                next_mar8.year(),
                next_mar8.month(),
                next_mar8.day(),
                next_mar8.hour(),
                next_mar8.minute()
            ),
            (2026, 3, 8, 9, 0),
            "pre-spring-forward night does not skip spring-forward day: {next_mar8}"
        );

        // Midnight spring-forward gap on the 1st of a month: jumping across
        // months from Feb 28 23:30 must resolve March 1's start to the post-gap
        // instant (01:00) rather than falling back 24 hours past 09:00.
        let midnight_gap_tz = TimeZone::posix("CST5CDT,M3.1.0/0,M11.1.0/0").unwrap();
        assert!(to_local_datetime(&midnight_gap_tz, 2026, 3, 1, 0, 0, 0).is_none());
        let before_mar1_gap = to_local_datetime(&midnight_gap_tz, 2026, 2, 28, 23, 30, 0).unwrap();
        let next_mar1 = next_fire("0 9 1 3 *", before_mar1_gap).unwrap();
        assert_eq!(
            (
                next_mar1.year(),
                next_mar1.month(),
                next_mar1.day(),
                next_mar1.hour(),
                next_mar1.minute()
            ),
            (2026, 3, 1, 9, 0),
            "midnight spring-forward gap on the 1st of a month does not skip 09:00: {next_mar1}"
        );
    }

    /// Differential oracle: the fast-forward must land on the same matching
    /// minute as the minute walk across a spread of schedules and start times,
    /// and never later than it. (The walk preserves `from`'s seconds — from
    /// 10:50:01 it returns 11:00:01 — while the fast-forward returns the
    /// match's `:00` boundary, so the two are compared per-minute; the exact
    /// second is immaterial to the scheduler, which just sleeps until the
    /// returned instant and the schedule is minute-granular.) The schedules
    /// chosen all fire within a year, so the brute-force walk stays bounded.
    #[test]
    fn next_fire_agrees_with_a_minute_walk() {
        let schedules = [
            "* * * * *",
            "*/30 * * * *",
            "0 9 * * *",
            "45 * * * *",
            "30 10 13 * 1",
            "0 9 * * 1-5",
            "5 0 1,15 * *",
            "0 12 * 6,12 *",
        ];
        let starts = [
            (2026, 1, 3, 14, 12, 0),
            (2026, 6, 13, 9, 29, 30),
            (2026, 8, 29, 10, 50, 1),
            (2026, 11, 20, 23, 59, 0),
        ];
        let mut checked = 0;
        for expr in schedules {
            let sched = parse_schedule(expr).unwrap();
            for (y, mo, d, h, mi, se) in starts {
                let from = local_dt(y, mo, d, h, mi, se);
                let horizon = from
                    .checked_add(SignedDuration::from_hours(366 * 24))
                    .unwrap();
                // The reference: one minute at a time, exactly the old walk.
                let mut walk = from.checked_add(SignedDuration::from_mins(1)).unwrap();
                let expected = loop {
                    if walk > horizon {
                        break None;
                    }
                    if matches(&sched, &walk) {
                        break Some(walk);
                    }
                    walk = walk.checked_add(SignedDuration::from_mins(1)).unwrap();
                };
                let got = next_fire(expr, from.clone());
                match (&got, &expected) {
                    (None, None) => {}
                    (Some(g), Some(e)) => {
                        assert_eq!(
                            (g.year(), g.month(), g.day(), g.hour(), g.minute()),
                            (e.year(), e.month(), e.day(), e.hour(), e.minute()),
                            "fast-forward landed on a different minute than the walk \
                             for `{expr}` from {from}"
                        );
                        assert!(
                            g <= e,
                            "fast-forward must not return a later instant than the walk \
                             for `{expr}` from {from}: {g} vs {e}"
                        );
                    }
                    _ => panic!(
                        "fast-forward diverged from the minute walk for `{expr}` from {from}: \
                         {got:?} vs {expected:?}"
                    ),
                }
                checked += 1;
            }
        }
        assert_eq!(checked, schedules.len() * starts.len(), "all combos ran");
    }

    #[tokio::test]
    async fn create_validates_schedule_and_mints_ids() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = CronCreateTool
            .execute(
                json!({"schedule": "*/30 * * * *", "content": "check CI"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.contains("cron #1 set"), "{out}");
        assert!(out.contains("`cron_cancel` (`id: 1`)"), "{out}");
        let crons = ctx.crons.lock().unwrap();
        assert_eq!(crons.len(), 1);
        assert_eq!(crons[0].id, 1);
        assert_eq!(crons[0].schedule, "*/30 * * * *");
    }

    #[tokio::test]
    async fn create_normalizes_content_and_refuses_control_only_content() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = CronCreateTool
            .execute(
                json!({"schedule": "0 0 1 1 *", "content": " \u{1b}review\r\n\t日本語\u{85} "}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.contains("review\n\t日本語"), "{out}");
        assert!(
            !out.chars()
                .filter(|&c| !matches!(c, '\n' | '\t'))
                .any(char::is_control),
            "{out:?}"
        );
        assert_eq!(ctx.crons.lock().unwrap()[0].content, "review\n\t日本語");

        assert!(deliver(&ctx, 1), "the created cron delivers");
        let delivery = ctx.background_tasks.lock().unwrap()[0]
            .result
            .as_deref()
            .unwrap()
            .to_string();
        assert!(delivery.contains("review\n\t日本語"), "{delivery}");
        assert!(
            !delivery
                .chars()
                .filter(|&c| !matches!(c, '\n' | '\t'))
                .any(char::is_control),
            "{delivery:?}"
        );

        let err = CronCreateTool
            .execute(
                json!({"schedule": "0 0 1 1 *", "content": "\u{1b}\r\u{1}\u{85}\u{9f}"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-empty `content`"), "{err}");
    }

    #[tokio::test]
    async fn create_refuses_a_schedule_that_never_fires() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let err = CronCreateTool
            .execute(json!({"schedule": "0 0 30 2 *", "content": "never"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("never fires"), "{err}");
        assert!(ctx.crons.lock().unwrap().is_empty(), "nothing was created");
    }

    #[tokio::test]
    async fn create_refuses_a_malformed_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let err = CronCreateTool
            .execute(json!({"schedule": "not a cron", "content": "x"}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid schedule"), "{err}");
    }

    #[tokio::test]
    async fn cancel_removes_the_cron_and_blocks_pending_deliveries() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        CronCreateTool
            .execute(json!({"schedule": "*/30 * * * *", "content": "a"}), &ctx)
            .await
            .unwrap();
        // Simulate a fire that landed but has not been delivered yet.
        assert!(deliver(&ctx, 1), "cron #1 exists, so the fire delivers");
        {
            let v = ctx.background_tasks.lock().unwrap();
            assert_eq!(v.len(), 1);
            assert!(!v[0].cancelled, "the pending delivery starts live");
        }
        let out = CronCancelTool
            .execute(json!({"id": 1}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("cron #1 cancelled"), "{out}");
        assert!(ctx.crons.lock().unwrap().is_empty());
        let v = ctx.background_tasks.lock().unwrap();
        assert!(
            v[0].cancelled,
            "the pending delivery was cancelled with the cron"
        );
    }

    /// `"26"`, `"#26"` and `26` all name cron 26 for `cron_cancel`.
    #[tokio::test]
    async fn a_cron_id_is_a_number_or_a_string_holding_one() {
        for form in [json!(26), json!("26"), json!("#26")] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = ToolContext::new(dir.path());
            ctx.crons.lock().unwrap().push(CronItem {
                id: 26,
                schedule: "0 9 * * *".to_string(),
                content: "standup".to_string(),
            });
            let out = CronCancelTool
                .execute(json!({"id": form}), &ctx)
                .await
                .unwrap_or_else(|e| panic!("{form}: {e:#}"));
            assert!(out.starts_with("cron #26 cancelled"), "{form}: {out}");
            assert!(ctx.crons.lock().unwrap().is_empty(), "{form}");
        }
    }

    #[tokio::test]
    async fn cancel_of_unknown_cron_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let err = CronCancelTool
            .execute(json!({"id": 9}), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no cron #9"), "{err}");
    }

    #[tokio::test]
    async fn deliver_carries_the_reminder_and_the_cancel_hint() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        *ctx.crons.lock().unwrap() = vec![CronItem {
            id: 3,
            schedule: "0 9 * * *".to_string(),
            content: "review the release notes".to_string(),
        }];
        assert!(deliver(&ctx, 3), "cron #3 exists, so the fire delivers");
        let v = ctx.background_tasks.lock().unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].kind, BackgroundKind::Cron);
        assert!(v[0].done);
        let result = v[0].result.as_deref().unwrap();
        assert!(result.contains("review the release notes"), "{result}");
        assert!(result.contains("`cron_cancel` (`id: 3`)"), "{result}");
        assert!(
            result.contains("already achieved"),
            "the cancel-if-done hint rides the reminder: {result}"
        );
    }

    /// A fire whose cron was cancelled (or cleared) while the scheduler slept
    /// must not land after the cancel: `deliver` re-checks existence under the
    /// crons lock and pushes nothing, returning false — the half of the
    /// cancel-vs-fire race that used to slip a `cancelled: false` task in.
    #[tokio::test]
    async fn deliver_skips_when_the_cron_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        assert!(!deliver(&ctx, 1), "no cron #1 to deliver");
        assert!(
            ctx.background_tasks.lock().unwrap().is_empty(),
            "no stray reminder is pushed"
        );
    }

    /// A resume may adopt a crafted persisted schedule that create-time validation
    /// would reject. Its scheduler must tear down the armed mark so the cron id
    /// is not left permanently blocked from being armed again.
    #[tokio::test]
    async fn arm_crons_clears_mark_for_an_unreachable_adopted_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        const ID: u64 = 7;
        *ctx.crons.lock().unwrap() = vec![CronItem {
            id: ID,
            schedule: "0 0 30 2 *".to_string(),
            content: "never".to_string(),
        }];

        arm_crons(&ctx);
        for _ in 0..100 {
            if ctx.cron_armed.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            ctx.cron_armed.lock().unwrap().is_empty(),
            "an unreachable adopted schedule clears its armed mark"
        );
        assert!(
            ctx.background_tasks.lock().unwrap().is_empty(),
            "an unreachable schedule creates no delivery"
        );

        ctx.crons.lock().unwrap()[0].schedule = "0 0 1 1 *".to_string();
        arm_crons(&ctx);
        assert!(
            ctx.cron_armed.lock().unwrap().contains(&ID),
            "the id can be armed again after the unreachable scheduler exits"
        );
        mark_unarmed(&ctx, ID);
    }

    /// `arm_crons` spawns a scheduler per cron exactly once — a second call
    /// (a resume re-arming crons whose tasks already run) must not double-spawn
    /// and double-deliver a fire.
    #[tokio::test]
    async fn arm_crons_is_idempotent_per_cron() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        // A schedule far in the future: the task arms and sleeps; a double-arm
        // would show as two armed marks.
        *ctx.crons.lock().unwrap() = vec![CronItem {
            id: 1,
            schedule: "0 0 1 1 *".to_string(),
            content: "new year".to_string(),
        }];
        arm_crons(&ctx);
        arm_crons(&ctx);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let armed = ctx.cron_armed.lock().unwrap();
        assert_eq!(armed.len(), 1, "one scheduler task per cron: {armed:?}");
    }

    /// Cancel removes the cron from the list and clears the armed mark
    /// synchronously (the scheduler may be mid-sleep until the next fire), so a
    /// later recreate with the same id re-arms.
    #[tokio::test]
    async fn cancel_clears_the_armed_mark() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        CronCreateTool
            .execute(json!({"schedule": "0 0 1 1 *", "content": "a"}), &ctx)
            .await
            .unwrap();
        {
            let armed = ctx.cron_armed.lock().unwrap();
            assert!(armed.contains(&1), "the create arms its cron: {armed:?}");
        }
        CronCancelTool
            .execute(json!({"id": 1}), &ctx)
            .await
            .unwrap();
        let armed = ctx.cron_armed.lock().unwrap();
        assert!(
            !armed.contains(&1),
            "cancel clears the armed mark: {armed:?}"
        );
    }

    /// Each tool refuses a call missing a field it requires, naming the tool
    /// and the field, and changes nothing.
    #[tokio::test]
    async fn each_cron_tool_refuses_a_missing_required_field() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        for (args, says) in [
            (
                json!({"content": "check CI"}),
                "`cron_create` needs a non-empty `schedule`",
            ),
            (
                json!({"schedule": "   ", "content": "check CI"}),
                "`cron_create` needs a non-empty `schedule`",
            ),
            (
                json!({"schedule": "*/30 * * * *"}),
                "`cron_create` needs a non-empty `content`",
            ),
        ] {
            let err = format!(
                "{:#}",
                CronCreateTool
                    .execute(args.clone(), &ctx)
                    .await
                    .unwrap_err()
            );
            assert!(err.contains(says), "{args}: {err}");
        }
        assert!(ctx.crons.lock().unwrap().is_empty(), "nothing was created");

        ctx.crons.lock().unwrap().push(CronItem {
            id: 4,
            schedule: "0 9 * * *".to_string(),
            content: "standup".to_string(),
        });
        for args in [json!({}), json!({"id": null})] {
            let err = format!(
                "{:#}",
                CronCancelTool
                    .execute(args.clone(), &ctx)
                    .await
                    .unwrap_err()
            );
            assert!(err.contains("`cron_cancel` needs an `id`"), "{args}: {err}");
        }
        assert_eq!(ctx.crons.lock().unwrap().len(), 1, "nothing was cancelled");
    }

    /// Each schema declares exactly its own verb's fields, marks the ones the
    /// verb needs as required, and has no `op` selector left over from the
    /// single `cron` tool.
    #[test]
    fn each_cron_tool_has_an_exact_schema() {
        let shape = |tool: &dyn Tool| {
            let p = tool.parameters();
            let mut props: Vec<String> = p["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            props.sort();
            let required: Vec<String> = p
                .get("required")
                .and_then(|r| r.as_array())
                .map(|r| r.iter().map(|v| v.as_str().unwrap().to_string()).collect())
                .unwrap_or_default();
            (tool.name(), props, required)
        };
        assert_eq!(
            shape(&CronCreateTool),
            (
                "cron_create",
                vec!["content".to_string(), "schedule".to_string()],
                vec!["schedule".to_string(), "content".to_string()]
            )
        );
        assert_eq!(
            shape(&CronCancelTool),
            (
                "cron_cancel",
                vec!["id".to_string()],
                vec!["id".to_string()]
            )
        );
        assert_eq!(shape(&CronListTool), ("cron_list", vec![], vec![]));
    }

    /// `cron_list` shows every cron by id, schedule and content, and says so
    /// when there are none. It changes nothing and runs concurrently; the two
    /// writers are order-sensitive and do not.
    #[tokio::test]
    async fn cron_list_shows_every_cron_and_only_it_is_concurrent() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        assert_eq!(
            CronListTool.execute(json!({}), &ctx).await.unwrap(),
            "(no crons)"
        );
        *ctx.crons.lock().unwrap() = vec![
            CronItem {
                id: 2,
                schedule: "0 9 * * *".to_string(),
                content: "standup".to_string(),
            },
            CronItem {
                id: 5,
                schedule: "*/30 * * * *".to_string(),
                content: "check CI".to_string(),
            },
        ];
        assert_eq!(
            CronListTool.execute(json!({}), &ctx).await.unwrap(),
            "#2 `0 9 * * *` — standup\n#5 `*/30 * * * *` — check CI\n"
        );
        assert_eq!(
            ctx.crons.lock().unwrap().len(),
            2,
            "listing changes nothing"
        );

        assert!(CronListTool.read_only() && CronListTool.concurrent());
        for tool in [&CronCreateTool as &dyn Tool, &CronCancelTool] {
            assert!(tool.read_only(), "{}", tool.name());
            assert!(!tool.concurrent(), "{}", tool.name());
        }
    }
}
