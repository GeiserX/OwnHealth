//! The one way out of the MCP server (mcp.md 9.6). Every payload a handler sends is a [`Sealed`],
//! and only an [`Egress`] seals data about a person: a tool's answer or error, a resource, the
//! resources list. The token's identity mode is applied there ([`crate::redact`]), so a tool, an
//! error path or a resource added later cannot reach the client without it.
//!
//! A tool's whole envelope crosses this boundary before rendering or measuring each candidate
//! page. A successful answer, including a resource backed by a tool, uses that same sealed value.
//!
//! What holds no fact about a person is sealed by name with [`Sealed::reference`]: tools/list, the
//! resource templates, the prompts and the rule pack.

use std::collections::BTreeSet;

use chrono::NaiveDate;
use ownhealth_core::access::{self, Permission, Principal};
use ownhealth_core::{Error, Runtime};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::envelope::{ToolError, dumps};
use crate::limits::{self, Limits};
use crate::redact;
use crate::resources::{Resource, ResourceRead};
use crate::tools;
use crate::v2_contract;

/// A payload that crossed the boundary. Its field is private: only [`Egress`] and
/// [`Sealed::reference`] make one, and every handler result is built from one (`lib.rs`).
#[derive(Debug)]
pub struct Sealed(Value);

impl Sealed {
    /// Data that holds no fact about a person (tools/list, resource templates, prompts, the rule
    /// pack): sent as it is.
    pub fn reference(v: Value) -> Sealed {
        Sealed(v)
    }

    pub(crate) fn value(&self) -> &Value {
        &self.0
    }

    pub fn into_value(self) -> Value {
        self.0
    }

    /// Wrap sealed content in a frame of fixed fields (a list result and its cache hints).
    pub fn frame(self, f: impl FnOnce(Value) -> Value) -> Sealed {
        Sealed(f(self.0))
    }
}

/// Rate admission precedes household queries. Usage and audit remain in the tool/read pipeline,
/// so a denied call is counted, but a failure to load the identity boundary here is never charged.
pub(crate) struct Admission {
    pub limits: Limits,
    pub day: NaiveDate,
    pub wait: Option<f64>,
    /// The token was deleted after its check: the call is refused.
    pub gone: bool,
    /// For a refusal or an error, and the first half of what an answer leaves through ([`Egress::after`]).
    pub egress: Egress,
}

impl Admission {
    pub async fn take(rt: &Runtime, principal: &Principal, reference: bool) -> Result<Self, Error> {
        let mut tx = rt.pool.begin().await?;
        let limits = limits::limits_of(&mut tx, principal.token_id).await?;
        let day = limits::today(&mut tx).await?;
        let taken = limits::take_call(
            &mut tx,
            principal.token_id.unwrap_or_default(),
            limits.rate_per_min,
            None,
        )
        .await;
        let (wait, gone) = match taken {
            Ok(wait) => {
                tx.commit().await?;
                (wait, false)
            }
            Err(e) if limits::token_is_gone(&e) || matches!(e, Error::Db(sqlx::Error::RowNotFound)) => {
                tx.rollback().await?;
                (None, true)
            }
            Err(e) => return Err(e),
        };
        let egress = if wait.is_some() || gone || reference {
            Egress::reference_only(principal)
        } else {
            Egress::of(rt, principal).await?
        };
        Ok(Self {
            limits,
            day,
            wait,
            gone,
            egress,
        })
    }
}

/// The caller's identity mode, and the names and handles it replaces.
pub struct Egress {
    mode: String,
    /// Lists of household names, scrubbed from untrusted text outside full mode. An answer can have two
    /// ([`Egress::after`]), and each looks at the text by itself.
    names: Vec<Vec<String>>,
    /// minimal mode: each granted profile's slug and its opaque handle.
    profiles: Vec<(String, String)>,
}

impl Egress {
    pub async fn of(rt: &Runtime, principal: &Principal) -> Result<Egress, Error> {
        if redact::stricter(&principal.identity_mode, None) == "full" {
            return Ok(Egress::reference_only(principal));
        }
        let mut conn = rt.pool.acquire().await?;
        Egress::read(&mut conn, &rt.settings.secret_key, principal).await
    }

    /// The boundary for an answer, read after its data and on the same connection. It replaces the names that this
    /// list or the one from `before` the call has, because a person can get another name while the call runs. The
    /// handles are the ones from before, and the one of `asked`, the profile that the call was let in for: in two
    /// households a profile can have the same slug, and then only the permission tells whose data goes out.
    pub(crate) async fn after(
        conn: &mut PgConnection,
        secret: &str,
        principal: &Principal,
        before: &Egress,
        asked: Option<&Permission>,
    ) -> Result<Egress, Error> {
        let mut both = Egress::read(conn, secret, principal).await?;
        both.names.extend(before.names.iter().cloned());
        both.names.dedup();
        both.profiles.clone_from(&before.profiles);
        if let Some(perm) = asked.filter(|_| both.mode == "minimal") {
            let slug = &perm.profile.slug;
            both.profiles.retain(|(known, _)| known != slug);
            let handle = v2_contract::minimal_profile_handle(secret, principal, perm);
            both.profiles.push((slug.clone(), handle));
        }
        Ok(both)
    }

    async fn read(conn: &mut PgConnection, secret: &str, principal: &Principal) -> Result<Egress, Error> {
        let mode = redact::stricter(&principal.identity_mode, None);
        if mode == "full" {
            return Ok(Egress::reference_only(principal));
        }
        let perms = access::accessible_profiles(&mut *conn, principal).await?;
        let households: BTreeSet<Uuid> = perms
            .iter()
            .map(|p| p.profile.household_id)
            .chain(principal.household_id)
            .collect();
        let mut names = Vec::new();
        for household in households {
            names.extend(tools::household_names(&mut *conn, Some(household)).await?);
        }
        names.sort();
        names.dedup();
        names.sort_by_key(|n| std::cmp::Reverse(n.chars().count()));
        let profiles: Vec<(String, String)> = if mode == "minimal" {
            perms
                .iter()
                .map(|p| {
                    (
                        p.profile.slug.clone(),
                        v2_contract::minimal_profile_handle(secret, principal, p),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let names = vec![names];
        Ok(Egress { mode, names, profiles })
    }

    /// The boundary with no household names or handles: for a read of shipped reference data only (the rule
    /// pack), which then needs no database, and for full mode, which replaces none.
    pub fn reference_only(principal: &Principal) -> Egress {
        Egress {
            mode: redact::stricter(&principal.identity_mode, None),
            names: Vec::new(),
            profiles: Vec::new(),
        }
    }

    fn full(&self) -> bool {
        self.mode == "full"
    }

    fn walk(&self, v: Value, as_of: NaiveDate, v2: bool) -> Value {
        redact::redact(v, &self.mode, as_of, &self.names, v2, &self.profiles)
    }

    /// Preserve order and exempt only the envelope's own clock and cursor.
    pub(crate) fn envelope(&self, env: Map<String, Value>, day: NaiveDate, v2: bool) -> Sealed {
        Sealed(Value::Object(redact::envelope(
            env,
            &self.mode,
            day,
            &self.names,
            v2,
            &self.profiles,
        )))
    }

    /// The record handles a response shows: each identifier as this mode writes it in an id field
    /// (`doc_2026-09-14_ab12cd34` reads `doc_redacted_ab12cd34` in minimal mode), so the audit can
    /// match the rows that were sent.
    pub(crate) fn shown_handles(&self, handles: Vec<(String, Uuid)>, day: NaiveDate, v2: bool) -> Vec<(String, Uuid)> {
        if self.full() {
            return handles;
        }
        handles
            .into_iter()
            .map(|(handle, id)| {
                let shown = self.walk(json!({"id": handle}), day, v2);
                (shown["id"].as_str().map_or(handle, str::to_owned), id)
            })
            .collect()
    }

    /// A refusal renders the same fields it sends in structuredContent.
    pub(crate) fn tool_error(&self, err: &ToolError, v2: bool) -> Sealed {
        let body = self.walk(Value::Object(err.body()), access::today(), v2);
        let mut text = Map::new();
        text.insert("isError".into(), Value::Bool(true));
        text.extend(body.as_object().cloned().unwrap_or_default());
        Sealed(json!({
            "content": [{"type": "text", "text": dumps(&Value::Object(text))}],
            "structuredContent": body,
            "isError": true,
        }))
    }

    /// The uri a read names, as the client sent it, with its profile segment
    /// (`ownhealth://profile/<id>/...`) read as the profile's handle in minimal mode. That mode
    /// opens a profile by its handle or `me` only, so a granted slug is not expected here.
    fn profile_uri(&self, uri: &str) -> String {
        let Some((id, what)) = uri
            .strip_prefix("ownhealth://profile/")
            .and_then(|rest| rest.split_once('/'))
        else {
            return uri.to_string();
        };
        match self.profiles.iter().find(|(slug, _)| slug == id) {
            Some((_, handle)) => format!("ownhealth://profile/{handle}/{what}"),
            None => uri.to_string(),
        }
    }

    /// Other personal resources have no envelope or cursor.
    pub(crate) fn personal(&self, content: Value) -> Sealed {
        Sealed(self.walk(content, access::today(), false))
    }

    /// A resources/read result. Its body was sealed inside the read, before charging.
    pub fn resource(&self, uri: &str, read: ResourceRead) -> Sealed {
        let ResourceRead { body, mime, ttl, .. } = read;
        let uri = json!(self.profile_uri(uri));
        Sealed(json!({
            "contents": [{"uri": uri, "mimeType": mime, "text": body}],
            "ttlMs": ttl,
            "cacheScope": "private",
        }))
    }

    /// The resources/list entries.
    pub fn resources(&self, items: Vec<Resource>) -> Sealed {
        let today = access::today();
        Sealed(Value::Array(
            items
                .into_iter()
                .map(|item| match item {
                    Resource::Reference(v) => v,
                    Resource::Personal(v) if self.full() => v,
                    Resource::Personal(v) => self.walk(v, today, false),
                })
                .collect(),
        ))
    }
}
