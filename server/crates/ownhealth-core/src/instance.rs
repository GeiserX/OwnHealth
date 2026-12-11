//! What belongs to the instance, not to a household (migration 1540).
//!
//! An instance can host several households. Most things belong to one household and every query
//! scopes them by it. A few belong to the instance itself: who runs it (the operator), and the host's
//! own resources that a household's settings can reach (the server's private network, files on its
//! disk, the inbox drop folder, the imaging server). This module is the one place that decides both.
//!
//! - The **operator** is one login, stored in `instance_authority.operator_user_id`. First-run setup
//!   names the founder; only the operator hands it on ([`transfer_operator`], a step-up action in the
//!   API); closing that login ends it ([`release_operator`]). It never follows a profile.
//! - **Host access** is what a household may use of the host. While the instance hosts one household
//!   (`hosts_households` false) that household uses the host as it always did. The first redeemed
//!   enrollment link turns hosting on ([`start_hosting`]): from then on each household uses only what
//!   its `household_host_access` row grants, and only the operator writes that row. Sources check it
//!   when they are saved ([`check_source`]) and again each time a worker runs them.

use std::net::IpAddr;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::{Error, Result};

/// The `instance_authority` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Authority {
    /// The operator's login while it is open.
    pub operator: Option<Uuid>,
    /// True once a household was founded through an enrollment link.
    pub hosts_households: bool,
}

const AUTHORITY_SQL: &str = "select (select u.id from app_user u where u.id = a.operator_user_id and u.disabled_at is null), \
     a.hosts_households from instance_authority a";

/// The instance's authority, unlocked.
pub async fn authority(conn: &mut PgConnection) -> Result<Authority> {
    let row: Option<(Option<Uuid>, bool)> = sqlx::query_as(AUTHORITY_SQL).fetch_optional(conn).await?;
    Ok(row.map_or(
        Authority {
            operator: None,
            hosts_households: false,
        },
        |(operator, hosts_households)| Authority {
            operator,
            hosts_households,
        },
    ))
}

/// The authority, locked until the caller's transaction ends: redeeming a link, closing the
/// operator's login and handing the role on wait for each other here.
pub async fn lock_authority(conn: &mut PgConnection) -> Result<Authority> {
    sqlx::query("insert into instance_authority (id) values (true) on conflict (id) do nothing")
        .execute(&mut *conn)
        .await?;
    sqlx::query("select 1 from instance_authority for update")
        .execute(&mut *conn)
        .await?;
    authority(conn).await
}

/// The operator's open login, if any.
pub async fn operator(conn: &mut PgConnection) -> Result<Option<Uuid>> {
    Ok(authority(conn).await?.operator)
}

pub async fn is_operator(conn: &mut PgConnection, user: Uuid) -> Result<bool> {
    Ok(operator(conn).await? == Some(user))
}

/// The refusal every operator-only action gives.
pub fn not_operator() -> Error {
    Error::access_denied(
        "operator_only",
        "Only the person who runs this server can do this. Ask them.",
    )
}

/// `Ok` when `user` is the operator, else [`not_operator`].
pub async fn require_operator(conn: &mut PgConnection, user: Option<Uuid>) -> Result<Uuid> {
    match user {
        Some(u) if is_operator(conn, u).await? => Ok(u),
        _ => Err(not_operator()),
    }
}

/// Record `user` as the operator. First-run setup, the demo and the host command call it; the API
/// hands the role on only through [`transfer_operator`].
pub async fn set_operator(conn: &mut PgConnection, user: Option<Uuid>) -> Result<()> {
    lock_authority(&mut *conn).await?;
    sqlx::query("update instance_authority set operator_user_id = $1, updated_at = now()")
        .bind(user)
        .execute(conn)
        .await?;
    Ok(())
}

/// The operator hands the role to another open login. The links they issued stop working: a link
/// carries the authority of the person who made it, and that person no longer runs the server.
pub async fn transfer_operator(conn: &mut PgConnection, from: Uuid, to: Uuid) -> Result<()> {
    let a = lock_authority(&mut *conn).await?;
    if a.operator != Some(from) {
        return Err(not_operator());
    }
    let open: bool = sqlx::query_scalar("select exists (select 1 from app_user where id = $1 and disabled_at is null)")
        .bind(to)
        .fetch_one(&mut *conn)
        .await?;
    if !open {
        return Err(Error::NotFound("No open login has that id.".into()));
    }
    if from == to {
        return Ok(());
    }
    sqlx::query("update instance_authority set operator_user_id = $1, updated_at = now()")
        .bind(to)
        .execute(&mut *conn)
        .await?;
    revoke_links_of(conn, from).await?;
    Ok(())
}

/// The host command (`ownhealth operator --user`): give the role to any open login, of any household,
/// with no session. The previous operator's links stop working. Returns the previous operator.
pub async fn assign_operator(conn: &mut PgConnection, to: Uuid) -> Result<Option<Uuid>> {
    let a = lock_authority(&mut *conn).await?;
    let open: bool = sqlx::query_scalar("select exists (select 1 from app_user where id = $1 and disabled_at is null)")
        .bind(to)
        .fetch_one(&mut *conn)
        .await?;
    if !open {
        return Err(Error::NotFound("No open login has that id.".into()));
    }
    sqlx::query("update instance_authority set operator_user_id = $1, updated_at = now()")
        .bind(to)
        .execute(&mut *conn)
        .await?;
    if let Some(from) = a.operator.filter(|f| *f != to) {
        revoke_links_of(conn, from).await?;
    }
    Ok(a.operator)
}

/// Closing the operator's login ends the role and the links they issued. Call it in the closing
/// transaction, before the login is disabled.
pub async fn release_operator(conn: &mut PgConnection, user: Uuid) -> Result<bool> {
    let a = lock_authority(&mut *conn).await?;
    revoke_links_of(&mut *conn, user).await?;
    if a.operator != Some(user) {
        return Ok(false);
    }
    sqlx::query("update instance_authority set operator_user_id = null, updated_at = now()")
        .execute(conn)
        .await?;
    Ok(true)
}

/// Delete the open household enrollment links `user` issued.
async fn revoke_links_of(conn: &mut PgConnection, user: Uuid) -> Result<u64> {
    Ok(sqlx::query(
        "delete from auth_challenge where purpose = 'household_enroll' and used_at is null \
         and data->>'issued_by' = $1",
    )
    .bind(user.to_string())
    .execute(conn)
    .await?
    .rows_affected())
}

// ------------------------------------------------------------------ host access ----

/// What a household may use of the host. [`HostAccess::default`] is nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct HostAccess {
    /// Addresses on the server's own network (loopback, LAN, Tailscale): a mail server, Paperless or
    /// Nightscout at home, plain http to them.
    pub private_network: bool,
    /// Files on the server's disk named in a setting: a local ClinVar release, a mail CA file.
    pub local_files: bool,
    /// The household's drop folder, a relative path below OWNHEALTH_INBOX_DIR ("" for all of it).
    pub drop_dir: Option<String>,
    /// The instance's imaging server (Orthanc).
    pub imaging: bool,
}

impl HostAccess {
    /// Everything: the only household of an instance that hosts no other.
    pub fn full() -> Self {
        HostAccess {
            private_network: true,
            local_files: true,
            drop_dir: Some(String::new()),
            imaging: true,
        }
    }
}

/// What `household` may use of the host now.
pub async fn host_access(conn: &mut PgConnection, household: Uuid) -> Result<HostAccess> {
    if !authority(&mut *conn).await?.hosts_households {
        return Ok(HostAccess::full());
    }
    Ok(sqlx::query_as(
        "select private_network, local_files, drop_dir, imaging from household_host_access where household_id = $1",
    )
    .bind(household)
    .fetch_optional(conn)
    .await?
    .unwrap_or_default())
}

/// `Ok` when `household` may use the instance's imaging server.
pub async fn require_imaging(conn: &mut PgConnection, household: Uuid) -> Result<()> {
    if host_access(conn, household).await?.imaging {
        return Ok(());
    }
    Err(Error::access_denied(
        "host_access",
        "This server's operator has not let your household use the imaging server. Ask them.",
    ))
}

/// The first household founded through a link turns hosting on. The operator's own household keeps
/// what it had (everything), now written down so it can be narrowed. Call it inside the redeeming
/// transaction, with the authority locked.
pub async fn start_hosting(conn: &mut PgConnection, operator_household: Uuid) -> Result<()> {
    let hosting: bool = sqlx::query_scalar("select hosts_households from instance_authority for update")
        .fetch_optional(&mut *conn)
        .await?
        .unwrap_or(false);
    if hosting {
        return Ok(());
    }
    sqlx::query(
        "insert into household_host_access (household_id, private_network, local_files, drop_dir, imaging) \
         values ($1, true, true, '', true) on conflict (household_id) do nothing",
    )
    .bind(operator_household)
    .execute(&mut *conn)
    .await?;
    sqlx::query("update instance_authority set hosts_households = true, updated_at = now()")
        .execute(conn)
        .await?;
    Ok(())
}

/// The operator sets what `household` may use. Two households' drop folders never overlap, and one
/// household holds the imaging server at a time; a household that loses its drop folder or narrows
/// it must have no folder inbox left outside it.
pub async fn grant_host_access(
    conn: &mut PgConnection,
    by: Uuid,
    household: Uuid,
    access: &HostAccess,
) -> Result<HostAccess> {
    if lock_authority(&mut *conn).await?.operator != Some(by) {
        return Err(not_operator());
    }
    lock_drop_dirs(&mut *conn).await?;
    let exists: bool = sqlx::query_scalar("select exists (select 1 from household where id = $1)")
        .bind(household)
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Err(Error::NotFound("No household has that id.".into()));
    }
    let drop_dir = match access.drop_dir.as_deref() {
        Some(d) => Some(clean_rel(d)?),
        None => None,
    };
    if let Some(d) = &drop_dir {
        let others: Vec<(String, String)> = sqlx::query_as(
            "select h.name, a.drop_dir from household_host_access a join household h on h.id = a.household_id \
             where a.household_id <> $1 and a.drop_dir is not null",
        )
        .bind(household)
        .fetch_all(&mut *conn)
        .await?;
        if let Some((name, other)) = others.iter().find(|(_, o)| overlaps(d, o)) {
            return Err(Error::Invalid(format!(
                "drop_dir: {d:?} overlaps the drop folder {other:?} of the household {name:?}; give each household a \
                 folder of its own"
            )));
        }
    }
    let folders: Vec<Value> =
        sqlx::query_scalar("select config from source where household_id = $1 and kind = 'folder'")
            .bind(household)
            .fetch_all(&mut *conn)
            .await?;
    for config in &folders {
        if !folder_within(config, drop_dir.as_deref()) {
            return Err(Error::Invalid(
                "drop_dir: a folder inbox of this household reads outside this folder; change or delete it first"
                    .into(),
            ));
        }
    }
    if access.imaging {
        let holder: Option<Uuid> =
            sqlx::query_scalar("select household_id from household_host_access where imaging and household_id <> $1")
                .bind(household)
                .fetch_optional(&mut *conn)
                .await?;
        if holder.is_some() {
            return Err(Error::Invalid(
                "imaging: another household uses the imaging server; take it from that household first".into(),
            ));
        }
    } else {
        let studies: bool = sqlx::query_scalar(
            "select exists (select 1 from imaging_study s join profile p on p.id = s.profile_id \
             where p.household_id = $1)",
        )
        .bind(household)
        .fetch_one(&mut *conn)
        .await?;
        let had: bool = sqlx::query_scalar(
            "select coalesce((select imaging from household_host_access where household_id = $1), false)",
        )
        .bind(household)
        .fetch_one(&mut *conn)
        .await?;
        if studies && had {
            return Err(Error::Invalid(
                "imaging: this household keeps studies on the imaging server; it keeps the server until they are \
                 deleted"
                    .into(),
            ));
        }
    }
    let granted: HostAccess = sqlx::query_as(
        "insert into household_host_access (household_id, private_network, local_files, drop_dir, imaging, granted_by) \
         values ($1, $2, $3, $4, $5, $6) on conflict (household_id) do update set \
         private_network = excluded.private_network, local_files = excluded.local_files, \
         drop_dir = excluded.drop_dir, imaging = excluded.imaging, granted_by = excluded.granted_by, \
         granted_at = now() returning private_network, local_files, drop_dir, imaging",
    )
    .bind(household)
    .bind(access.private_network)
    .bind(access.local_files)
    .bind(&drop_dir)
    .bind(access.imaging)
    .bind(by)
    .fetch_one(conn)
    .await?;
    Ok(granted)
}

/// Saving a folder inbox and granting a drop folder wait for each other, so two of them cannot both
/// pass the overlap check before either commits.
pub async fn lock_drop_dirs(conn: &mut PgConnection) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtext('ownhealth.drop_dirs'))")
        .execute(conn)
        .await?;
    Ok(())
}

/// A plain relative path (no `..`, no hidden part, no leading `/`), with `/` separators; "" is the
/// whole inbox folder.
pub fn clean_rel(dir: &str) -> Result<String> {
    let trimmed = dir.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let p = Path::new(trimmed);
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(n) => match n.to_str() {
                Some(s) if !s.starts_with('.') => parts.push(s.to_string()),
                _ => {
                    return Err(Error::Invalid(format!(
                        "drop_dir: {dir:?} may not name a hidden folder"
                    )));
                }
            },
            _ => {
                return Err(Error::Invalid(format!(
                    "drop_dir: {dir:?} must be a plain path below the inbox folder"
                )));
            }
        }
    }
    Ok(parts.join("/"))
}

/// `path` is `dir` or below it ("" holds everything).
pub fn within(dir: &str, path: &str) -> bool {
    let (d, p) = (Path::new(dir), Path::new(path));
    dir.is_empty() || p.starts_with(d)
}

/// One of the two holds the other.
pub fn overlaps(a: &str, b: &str) -> bool {
    within(a, b) || within(b, a)
}

/// A folder source's settings read inside `drop_dir` (None: the household has no drop folder).
pub fn folder_within(config: &Value, drop_dir: Option<&str>) -> bool {
    let Some(dir) = drop_dir else {
        return false;
    };
    let sub = config.get("subdir").and_then(Value::as_str).unwrap_or_default();
    match clean_rel(sub) {
        Ok(sub) => within(dir, &sub),
        Err(_) => false,
    }
}

/// An address on the server's own network, written in the setting itself (an IP, `localhost`).
/// A name that resolves to one is caught when the worker connects.
fn names_private_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    h.parse::<IpAddr>().is_ok_and(|ip| !crate::net::is_public(ip))
}

fn host_of_url(url: &str) -> Option<String> {
    url::Url::parse(url.trim()).ok()?.host_str().map(str::to_string)
}

/// The host resources a source of `kind` with `config` needs. One message per refusal names what the
/// operator has to grant.
pub fn check_source(kind: &str, config: &Value, access: &HostAccess) -> Result<()> {
    let refuse = |what: &str| {
        Err(Error::access_denied(
            "host_access",
            format!(
                "This server's operator has not let your household use {what}. Ask them, or use a service on the \
                 internet."
            ),
        ))
    };
    let flag = |k: &str| config.get(k).and_then(Value::as_bool).unwrap_or(false);
    let text = |k: &str| {
        config
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    match kind {
        "folder" => {
            if !folder_within(config, access.drop_dir.as_deref()) {
                return match access.drop_dir.as_deref() {
                    None => refuse("a drop folder on the server"),
                    Some(d) => Err(Error::access_denied(
                        "host_access",
                        format!("subdir: your household's drop folder is {d:?}; choose a folder inside it."),
                    )),
                };
            }
        }
        "email" => {
            if text("ca_file").is_some() && !access.local_files {
                return refuse("files on the server's disk (ca_file)");
            }
            if text("host").is_some_and(names_private_host) && !access.private_network {
                return refuse("the server's own network");
            }
        }
        "paperless" | "nightscout" | "clinvar" => {
            if text("path").is_some() && !access.local_files {
                return refuse("files on the server's disk (path)");
            }
            let url = text("base_url").or_else(|| text("url"));
            let private_host = url.and_then(host_of_url).is_some_and(|h| names_private_host(&h));
            if (flag("allow_private") || private_host) && !access.private_network {
                return refuse("the server's own network (allow_private)");
            }
        }
        _ => {}
    }
    Ok(())
}

/// Whether `ip` may be reached for a household with `access` (the mail client's own check).
pub fn may_reach(access: &HostAccess, ip: IpAddr) -> bool {
    access.private_network || crate::net::is_public(ip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn drop_dirs_nest_and_overlap() {
        assert!(within("", "a/b") && within("a", "a/b") && within("a/b", "a/b"));
        assert!(!within("a/b", "a") && !within("ab", "a/b") && !within("a", "ab"));
        assert!(overlaps("", "x") && overlaps("a/b", "a") && !overlaps("a", "b"));
        assert_eq!(clean_rel(" homes/noa/ ").ok().as_deref(), Some("homes/noa"));
        assert!(clean_rel("../x").is_err() && clean_rel("/x").is_err() && clean_rel("a/.done").is_err());
    }

    #[test]
    fn a_source_needs_what_its_settings_name() {
        let none = HostAccess::default();
        let full = HostAccess::full();
        assert!(check_source("email", &json!({"host": "imap.example.com"}), &none).is_ok());
        for (kind, config) in [
            ("email", json!({"host": "192.168.1.5"})),
            ("email", json!({"host": "localhost"})),
            (
                "email",
                json!({"host": "imap.example.com", "ca_file": "/etc/ssl/x.pem"}),
            ),
            (
                "paperless",
                json!({"base_url": "https://docs.example.com", "allow_private": true}),
            ),
            ("nightscout", json!({"url": "http://10.0.0.3:1337"})),
            ("clinvar", json!({"path": "/srv/clinvar.vcf.gz"})),
            ("folder", json!({})),
        ] {
            let e = check_source(kind, &config, &none).err();
            assert_eq!(
                e.as_ref().and_then(Error::access_code),
                Some("host_access"),
                "{kind} {config}"
            );
            assert!(check_source(kind, &config, &full).is_ok(), "{kind} {config}");
        }
        let homes = HostAccess {
            drop_dir: Some("homes/noa".into()),
            ..HostAccess::default()
        };
        assert!(check_source("folder", &json!({"subdir": "homes/noa/scans"}), &homes).is_ok());
        assert!(check_source("folder", &json!({"subdir": "homes"}), &homes).is_err());
        assert!(check_source("folder", &json!({}), &homes).is_err());
    }
}
