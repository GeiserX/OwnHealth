//! Is the job queue draining? Counts and ages per queue and job kind, read from the `job` table, with one
//! [`State`] each, so a slow job is told from a stalled one (`ownhealth queue-health`).
//!
//! The answer holds numbers, the two queue names and registered job kinds, nothing else: a kind no crate
//! registered counts as `other`, and no payload, dedupe key, error text, worker name or row id leaves the
//! query. It reads and never writes.
//!
//! What the table cannot tell, for want of a column:
//! - when a running job started: a lease only says that its worker still renews it, so a handler that
//!   hangs while its worker lives counts as running;
//! - how many attempts failed in a period: a retry leaves no time of its own;
//! - whether a queued job with failed attempts now waits for something outside, unless its error is the
//!   partition wait, a full disk or a busy document: it counts as retrying.
//!
//! The query reads the whole table twice. No index serves the ended jobs, and nothing deletes them, so its
//! cost grows with the history: run it on demand or every few minutes, not every second.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::jobs::{LEASE_SECONDS, PREVIOUS_POLL_SUFFIX, registered_kinds};
use crate::sources::POLL_JOB;

/// A job due for longer than this is late, and a dead worker's lease ends after this long. Late alone is not
/// stalled: a free worker may leave a job to others, so the leases and the jobs that ended decide, never
/// the number of workers.
pub const LATE_AFTER_SECONDS: i64 = LEASE_SECONDS as i64;

/// What one job kind, or the whole queue, is doing. The order is the precedence: the last that applies wins.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    /// Nothing to do now, however long ago the last job ran. Jobs scheduled for later do not count.
    #[default]
    Idle,
    /// Jobs run with a live lease, or became due a moment ago.
    Working,
    /// A job waits for something outside it. It has not failed.
    Waiting,
    /// A job failed and runs again after its backoff.
    Retrying,
    /// A job is late, and its queue is getting through others.
    Delayed,
    /// A job gave up, and nobody has closed its review item, or that item is not filed or its files are not
    /// queued for removal yet.
    Failed,
    /// A lease ran out, or a job is late and its queue runs nothing.
    Stalled,
}

impl State {
    pub const ALL: [State; 7] = [
        State::Idle,
        State::Working,
        State::Waiting,
        State::Retrying,
        State::Delayed,
        State::Failed,
        State::Stalled,
    ];

    pub fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Working => "working",
            State::Waiting => "waiting",
            State::Retrying => "retrying",
            State::Delayed => "delayed",
            State::Failed => "failed",
            State::Stalled => "stalled",
        }
    }
}

/// The jobs of one kind on one queue. Every job counts once: ended well, or in one of `due`, `scheduled`,
/// `waiting`, `retrying`, `running`, `expired` and `dead`.
#[derive(Debug, Clone, Default, PartialEq, sqlx::FromRow)]
pub struct KindHealth {
    pub queue: String,
    pub kind: String,
    #[sqlx(skip)]
    pub state: State,
    /// Ready for a worker now, a retry whose backoff is over included.
    pub due: i64,
    /// How long the oldest due job has been due (not how long ago it was made).
    pub oldest_due_seconds: Option<i64>,
    /// Asked to run later.
    pub scheduled: i64,
    /// Waits for something outside the job, or for the source's previous poll.
    pub waiting: i64,
    /// Failed, and waits for its backoff.
    pub retrying: i64,
    /// Running, with a lease its worker renews.
    pub running: i64,
    /// Running, with a lease that ran out.
    pub expired: i64,
    /// Gave up, since ever.
    pub dead: i64,
    /// Of `dead`, those whose review item is open. One with no item a household can close counts for a day.
    /// One in the state `failed` still has to queue the removal of its files or to file its item, and counts
    /// until it did.
    pub dead_open: i64,
    pub done_last_hour: i64,
    pub last_success_seconds: Option<i64>,
    /// Since a job last ended, well or not: a sign that the queue moves.
    last_end_seconds: Option<i64>,
}

impl KindHealth {
    /// `moving`: the kind's queue runs a job with a live lease, or ended one within [`LATE_AFTER_SECONDS`].
    fn judge(&self, moving: bool) -> State {
        let late = self.oldest_due_seconds.is_some_and(|s| s > LATE_AFTER_SECONDS);
        if self.expired > 0 || (late && !moving) {
            State::Stalled
        } else if self.dead_open > 0 {
            State::Failed
        } else if late {
            State::Delayed
        } else if self.retrying > 0 {
            State::Retrying
        } else if self.waiting > 0 {
            State::Waiting
        } else if self.running > 0 || self.due > 0 {
            State::Working
        } else {
            State::Idle
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueueHealth {
    pub checked_at: DateTime<Utc>,
    /// Each queue and kind that has a job row.
    pub kinds: Vec<KindHealth>,
}

// `totals` reads the whole table in one pass and sorts nothing. `counts` gives each job that is not done one class
// and counts the classes; `job_dedupe` allows one `previous` at most. `items` is read once, not once per dead job:
// no index finds a review item by its job. The item of a job that belongs to no household is left out: no review
// queue shows it, so nobody could close it.
const HEALTH_SQL: &str = "with items as (select payload->>'job_id' as job_id, bool_or(status = 'open') as is_open \
       from review_item where kind = 'job_failed' and household_id is not null group by 1), \
     judged as (select j.queue, j.kind, j.run_after, \
         case when j.state = 'queued' and previous.dedupe_key is not null then 'waiting' \
           when j.state = 'queued' and j.run_after <= $1::timestamptz then 'due' \
           when j.state = 'queued' and j.last_error is null then 'scheduled' \
           when j.state = 'queued' and (j.attempts = 0 \
             or j.last_error like any (array['PartitionPendingError:%', 'StorageFullError:%', 'BusyError:%'])) then 'waiting' \
           when j.state = 'queued' then 'retrying' \
           when j.state = 'running' and j.locked_until >= $1::timestamptz then 'running' \
           when j.state = 'running' then 'expired' \
           when j.state = 'failed' then 'dead_open' \
           when coalesce(i.is_open, j.finished_at > $1::timestamptz - interval '1 day') then 'dead_open' \
           else 'dead' end as class \
       from job j \
         left join job previous on j.state = 'queued' and j.kind = $3 \
           and previous.dedupe_key = j.dedupe_key || $4 and previous.state in ('queued', 'running') \
         left join items i on j.state = 'dead' and i.job_id = j.id::text \
       where j.state <> 'done'), \
     counts as (select queue, kind, \
         count(*) filter (where class = 'due') as due, \
         min(run_after) filter (where class = 'due') as due_since, \
         count(*) filter (where class = 'scheduled') as scheduled, \
         count(*) filter (where class = 'waiting') as waiting, \
         count(*) filter (where class = 'retrying') as retrying, \
         count(*) filter (where class = 'running') as running, \
         count(*) filter (where class = 'expired') as expired, \
         count(*) filter (where class in ('dead', 'dead_open')) as dead, \
         count(*) filter (where class = 'dead_open') as dead_open \
       from judged group by queue, kind), \
     totals as (select queue, kind, \
         count(*) filter (where state = 'done' and finished_at > $1::timestamptz - interval '1 hour') \
           as done_last_hour, \
         max(finished_at) filter (where state = 'done') as last_success, \
         max(finished_at) as last_end \
       from job group by queue, kind) \
     select t.queue, case when t.kind = any($2::text[]) then t.kind else 'other' end as kind, \
       coalesce(sum(c.due), 0)::bigint as due, \
       floor(extract(epoch from $1::timestamptz - min(c.due_since)))::bigint as oldest_due_seconds, \
       coalesce(sum(c.scheduled), 0)::bigint as scheduled, \
       coalesce(sum(c.waiting), 0)::bigint as waiting, \
       coalesce(sum(c.retrying), 0)::bigint as retrying, \
       coalesce(sum(c.running), 0)::bigint as running, \
       coalesce(sum(c.expired), 0)::bigint as expired, \
       coalesce(sum(c.dead), 0)::bigint as dead, \
       coalesce(sum(c.dead_open), 0)::bigint as dead_open, \
       sum(t.done_last_hour)::bigint as done_last_hour, \
       floor(extract(epoch from $1::timestamptz - max(t.last_success)))::bigint as last_success_seconds, \
       floor(extract(epoch from $1::timestamptz - max(t.last_end)))::bigint as last_end_seconds \
     from totals t left join counts c on c.queue = t.queue and c.kind = t.kind group by 1, 2 order by 1, 2";

/// The queue now, by the database's clock (the one the leases are written with), for the registered kinds.
pub async fn check(conn: &mut PgConnection) -> sqlx::Result<QueueHealth> {
    let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    check_at(conn, now, &registered_kinds()).await
}

/// The queue as the rows stand, judged at `now`. A kind outside `kinds` counts as `other`.
pub async fn check_at(conn: &mut PgConnection, now: DateTime<Utc>, kinds: &[String]) -> sqlx::Result<QueueHealth> {
    let mut rows: Vec<KindHealth> = sqlx::query_as(HEALTH_SQL)
        .bind(now)
        .bind(kinds)
        .bind(POLL_JOB)
        .bind(PREVIOUS_POLL_SUFFIX)
        .fetch_all(conn)
        .await?;
    let moving: Vec<String> = rows
        .iter()
        .filter(|r| r.running > 0 || r.last_end_seconds.is_some_and(|s| s <= LATE_AFTER_SECONDS))
        .map(|r| r.queue.clone())
        .collect();
    for r in &mut rows {
        // a job can end between the reading of the clock and the query
        for age in [&mut r.oldest_due_seconds, &mut r.last_success_seconds] {
            *age = age.map(|s| s.max(0));
        }
        r.state = r.judge(moving.contains(&r.queue));
    }
    Ok(QueueHealth {
        checked_at: now,
        kinds: rows,
    })
}

const HEADER: [&str; 14] = [
    "queue",
    "kind",
    "state",
    "due",
    "oldest due",
    "scheduled",
    "waiting",
    "retrying",
    "running",
    "expired",
    "dead",
    "dead open",
    "done 1h",
    "last success",
];
const NO_JOBS: &str = "no jobs";

impl QueueHealth {
    /// The most urgent state of any kind; an empty queue is idle.
    pub fn state(&self) -> State {
        self.kinds.iter().map(|k| k.state).max().unwrap_or_default()
    }

    /// False when someone has to look: a kind is stalled or failed.
    pub fn ok(&self) -> bool {
        self.state() < State::Failed
    }

    pub fn json(&self) -> Value {
        let kinds: Vec<Value> = self
            .kinds
            .iter()
            .map(|k| {
                json!({
                    "queue": k.queue,
                    "kind": k.kind,
                    "state": k.state.name(),
                    "due": k.due,
                    "oldest_due_seconds": k.oldest_due_seconds,
                    "scheduled": k.scheduled,
                    "waiting": k.waiting,
                    "retrying": k.retrying,
                    "running": k.running,
                    "expired": k.expired,
                    "dead": k.dead,
                    "dead_open": k.dead_open,
                    "done_last_hour": k.done_last_hour,
                    "last_success_seconds": k.last_success_seconds,
                })
            })
            .collect();
        json!({
            "ok": self.ok(),
            "state": self.state().name(),
            "checked_at": self.checked_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            "kinds": kinds,
        })
    }

    /// The same as a table, for a terminal.
    pub fn text(&self) -> String {
        let mut table: Vec<Vec<String>> = vec![HEADER.iter().map(|h| h.to_string()).collect()];
        table.extend(self.kinds.iter().map(|k| {
            vec![
                k.queue.clone(),
                k.kind.clone(),
                k.state.name().to_string(),
                k.due.to_string(),
                age(k.oldest_due_seconds),
                k.scheduled.to_string(),
                k.waiting.to_string(),
                k.retrying.to_string(),
                k.running.to_string(),
                k.expired.to_string(),
                k.dead.to_string(),
                k.dead_open.to_string(),
                k.done_last_hour.to_string(),
                age(k.last_success_seconds),
            ]
        }));
        let mut out = format!("state: {}\n", self.state().name());
        if self.kinds.is_empty() {
            return out + NO_JOBS + "\n";
        }
        let widths: Vec<usize> = (0..HEADER.len())
            .map(|c| table.iter().map(|row| row[c].len()).max().unwrap_or_default())
            .collect();
        for row in &table {
            let cells: Vec<String> = row.iter().zip(&widths).map(|(cell, w)| format!("{cell:<w$}")).collect();
            out.push_str(cells.join("  ").trim_end());
            out.push('\n');
        }
        out
    }
}

fn age(seconds: Option<i64>) -> String {
    match seconds {
        None => "-".into(),
        Some(s) if s < 120 => format!("{}s", s.max(0)),
        Some(s) if s < 2 * 3600 => format!("{}m", s / 60),
        Some(s) if s < 2 * 86400 => format!("{}h", s / 3600),
        Some(s) => format!("{}d", s / 86400),
    }
}

/// Every word [`QueueHealth::text`] writes, for the wording lint.
pub fn phrases() -> Value {
    json!({"header": HEADER, "states": State::ALL.map(State::name), "empty": NO_JOBS})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The precedence, one step at a time: each line adds one cause to the kind above it, and the state
    /// moves to the more urgent one.
    #[test]
    fn the_most_urgent_cause_names_the_state() {
        let mut k = KindHealth {
            scheduled: 3,
            dead: 2,
            last_success_seconds: Some(400 * 86400),
            ..KindHealth::default()
        };
        let mut seen = vec![k.judge(false)];
        k.running = 1;
        seen.push(k.judge(true));
        k.waiting = 1;
        seen.push(k.judge(true));
        k.retrying = 1;
        seen.push(k.judge(true));
        k.due = 1;
        k.oldest_due_seconds = Some(LATE_AFTER_SECONDS + 1);
        seen.push(k.judge(true));
        k.dead_open = 1;
        seen.push(k.judge(true));
        k.expired = 1;
        seen.push(k.judge(true));
        assert_eq!(seen, State::ALL);
    }

    #[test]
    fn a_job_is_late_only_past_the_limit() {
        let due = |s| KindHealth {
            due: 1,
            oldest_due_seconds: Some(s),
            ..KindHealth::default()
        };
        assert_eq!(due(LATE_AFTER_SECONDS).judge(false), State::Working);
        assert_eq!(due(LATE_AFTER_SECONDS + 1).judge(false), State::Stalled);
        assert_eq!(due(LATE_AFTER_SECONDS + 1).judge(true), State::Delayed);
    }

    #[test]
    fn ages_print_in_one_unit() {
        let shown = [None, Some(-1), Some(119), Some(120), Some(7200), Some(172_800)].map(age);
        assert_eq!(shown, ["-", "0s", "119s", "2m", "2h", "2d"]);
    }
}
