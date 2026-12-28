//! The claim gaps (`rules::claims`) of one caller, for the gaps card and the Due list, in two steps.
//! [`read`] finds the pulls this caller may open and reads each file off the async threads, before the
//! route begins its transaction: a file can be large, and no database connection waits for it.
//! [`Read::items`] then compares the claims with the record inside that transaction, after it checked
//! again which of those pulls the caller may open.
//!
//! Every call decrypts and reads the newest pull again. Nothing of a claim is cached or stored, and a
//! profile without the prompts turned on costs the access check and one query.

use chrono::NaiveDate;
use ownhealth_core::access::{Permission, Principal};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::{Error, Result, Runtime};
use ownhealth_rules::claims::{self, Claim};
use serde_json::Value;
use sqlx::PgConnection;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::error::ApiError;
use crate::extract::Caller;

/// One file is decrypted and parsed at a time, whoever asks. A request that waits holds no connection.
pub static ONE_FILE: Semaphore = Semaphore::const_new(1);

/// The claims of the pulls one caller may open, by the document they came from. None when the file did
/// not open or did not read.
#[derive(Default)]
pub struct Read(Vec<(Uuid, Option<Vec<Claim>>)>);

/// What one caller is told of the claims.
#[derive(Default)]
pub struct Own {
    pub items: Vec<Value>,
    /// A file that this caller may open could not be read, so visits can be missing from `items`.
    pub unread: bool,
}

/// Read the claims for the route that then asks for `scope` and `action`, which fail here as they do
/// there. An action reads with the caller's own grant alone. Empty when the prompts are off and when the
/// caller may not open the claims.
pub async fn read(
    rt: &Runtime,
    principal: &Principal,
    p: &str,
    scope: &str,
    action: Option<&str>,
) -> std::result::Result<Read, ApiError> {
    let (owner, pulls) = {
        let mut conn = rt.pool.acquire().await?;
        let mut perm = Caller(principal.clone())
            .require(&mut conn, p, Some(scope), action)
            .await?;
        if action.is_some() {
            perm = perm.own_only();
        }
        if !perm.has("read:records") {
            return Ok(Read::default());
        }
        (
            BlobOwner::Profile(perm.profile.id),
            claims::pulls(&mut conn, &perm).await?,
        )
    };
    let mut found = Vec::new();
    for pull in pulls {
        let permit = ONE_FILE.acquire().await.map_err(|e| Error::Other(e.into()))?;
        let blobs = rt.blobs.clone();
        let document = pull.document;
        let claims = tokio::task::spawn_blocking(move || {
            // held until the file is read, also when the request is dropped meanwhile
            let _permit = permit;
            let file = blobs.open_seek(owner, &pull.sha256).ok()?;
            claims::read(file, document).ok()
        })
        .await
        .map_err(|e| Error::Other(e.into()))?;
        if claims.is_none() {
            // the message of a parse error can quote the file, so only the document is named
            tracing::warn!(document = %document, "the claims of a pull could not be read");
        }
        found.push((document, claims));
    }
    Ok(Read(found))
}

impl Read {
    /// The items to add to the gaps document or the Due list. A pull that this caller may no longer
    /// open, or that is no longer the one that counts, adds none and is not told as unread.
    pub async fn items(&self, conn: &mut PgConnection, perm: &Permission, as_of: NaiveDate) -> Result<Own> {
        if self.0.is_empty() {
            return Ok(Own::default());
        }
        let open = claims::pulls(&mut *conn, perm).await?;
        let mut own = Own::default();
        let mut claims: Vec<Claim> = Vec::new();
        for (document, read) in &self.0 {
            if !open.iter().any(|pull| pull.document == *document) {
                continue;
            }
            match read {
                Some(read) => claims.extend(read.iter().cloned()),
                None => own.unread = true,
            }
        }
        own.items = claims::items(conn, perm, claims, as_of).await?;
        Ok(own)
    }
}
