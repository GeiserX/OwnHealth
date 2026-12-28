//! What a connection has read, for the Connections screen: `recovery` in the health rows of
//! `routes::inboxes`. An account that is connected again says nothing about the period it was away, so
//! four things are said apart: the account is connected, a sync waits or runs or days are left, the
//! period known to be read, and what came before it. Everything comes from what the syncs stored, and a
//! period nothing shows as read is null. No request leaves the server.
//!
//! - `openwearables`: one feed per vendor, from the cursor ([`openwearables::feeds`]). Its API takes an
//!   interval, so a feed that has days to catch up on says which the next sync reads.
//! - `smart`, `bluebutton`: every sync asks for the whole record, so the record is covered up to the
//!   start of the last sync that ended `ok` with the present sign-in: another one may open another
//!   account. A sync with a problem read only a part.
//! - `dexcom`: nothing pulls it yet, so its period is not known.
//! - Any other source has no `recovery`: an inbox, or the provider directory, which holds no readings.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use ownhealth_core::jobs::PREVIOUS_POLL_SUFFIX;
use ownhealth_core::sources::POLL_JOB;
use ownhealth_devices::openwearables::{self, Earlier, Feed};
use serde::Serialize;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

/// The kinds that carry a `recovery`.
const KINDS: [&str; 4] = ["smart", "bluebutton", "dexcom", "openwearables"];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Recovery {
    /// A sync is queued or runs now.
    pub running: bool,
    pub feeds: Vec<Feed>,
}

#[derive(sqlx::FromRow)]
struct Stored {
    id: Uuid,
    kind: String,
    enabled: bool,
    cursor: Option<Value>,
    /// Enabled, the vendor asks for no new sign-in and its grant has not ended.
    signed_in: bool,
    running: bool,
    /// The start of the last sync of the present sign-in that read everything it asked for.
    read_at: Option<DateTime<Utc>>,
    /// The sign-in of that sync left out some kinds of record.
    scope_limited: bool,
}

/// The recovery of each of these sources that is a connection.
pub async fn of_connections(
    conn: &mut PgConnection,
    ids: &[Uuid],
    now: DateTime<Utc>,
) -> ownhealth_core::Result<HashMap<Uuid, Recovery>> {
    // The job, not the run row, says whether a sync runs: a worker that died leaves its run row open.
    let rows: Vec<Stored> = sqlx::query_as(
        "select s.id, s.kind, s.enabled, s.cursor, \
         s.enabled and s.reconsent_needed_at is null \
           and (s.grant_expires_at is null or s.grant_expires_at > $3) as signed_in, \
         exists (select 1 from job j where j.state in ('queued', 'running') \
           and j.dedupe_key = any(array[$4::text || ':' || s.id::text, $4::text || ':' || s.id::text || $5::text])) as running, \
         r.started_at as read_at, coalesce(r.scope_limited, false) as scope_limited \
         from source s left join lateral (select started_at, skipped ? 'not_granted' as scope_limited \
           from source_run where source_id = s.id and s.kind <> 'openwearables' and status = 'ok' \
           and oauth_grant_id is not distinct from s.oauth_grant_id \
           and trigger in ('poll', 'manual') order by started_at desc, id desc limit 1) r on true \
         where s.id = any($1) and s.kind = any($2)",
    )
    .bind(ids)
    .bind(KINDS)
    .bind(now)
    .bind(POLL_JOB)
    .bind(PREVIOUS_POLL_SUFFIX)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|s| {
            let feeds = if s.kind == "openwearables" {
                openwearables::feeds(s.cursor.as_ref(), s.enabled, now)
            } else {
                vec![Feed {
                    provider: None,
                    connected: Some(s.signed_in),
                    catching_up: false,
                    covered_from: None,
                    covered_to: s.read_at,
                    earlier: if s.read_at.is_some() {
                        Earlier::WholeRecord
                    } else {
                        Earlier::Unknown
                    },
                    scope_limited: s.scope_limited,
                    preview: None,
                }]
            };
            let recovery = Recovery {
                running: s.enabled && s.running,
                feeds,
            };
            (s.id, recovery)
        })
        .collect())
}
