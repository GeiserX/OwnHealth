//! The one error type of the core. Each variant maps to one HTTP answer in `ownhealth-api`
//! (`ApiError`): the same codes the Python app returned.

/// What a core function can fail with. Lanes wrap it or add their own error types; the HTTP mapping
/// lives in `ownhealth_api::ApiError`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No grant, a token not allowed on the profile, a missing scope or role action. `code` is stable:
    /// `profile_not_granted` (HTTP 404), `profile_required`, `insufficient_scope`, `forbidden` (403).
    #[error("{message}")]
    AccessDenied {
        code: String,
        message: String,
        allowed: Vec<String>,
    },
    /// A review queue conflict (item not open, edits that move a fact). HTTP 409 `conflict`.
    #[error("{0}")]
    Review(String),
    /// A lifecycle conflict (superseding a superseded row, retracting without a reason). HTTP 409.
    #[error("{0}")]
    Lifecycle(String),
    /// A provenance rule broken (unknown src, another profile's src). HTTP 409.
    #[error("{0}")]
    Provenance(String),
    /// An upload nobody can import. HTTP 415 `unsupported_upload`.
    #[error("{0}")]
    Upload(String),
    /// A value that fails validation (the Python ValueError / pydantic error). HTTP 422.
    #[error("{0}")]
    Invalid(String),
    /// A request that names a field the operation does not take (a review edit of a column a
    /// reviewer may not set). HTTP 400 `bad_request`.
    #[error("{0}")]
    BadRequest(String),
    /// A record whose end is before its start (`date_range`): names the end field, then the start.
    /// HTTP 422 `date_range`.
    #[error("{end}: the end date is before the start date ({start})")]
    DateRange { start: &'static str, end: &'static str },
    /// The provider policy rejects samples from this provider. HTTP 422.
    #[error("Wearable samples from provider {provider:?} are not allowed.")]
    WearableIngestDenied { provider: String },
    /// A row the caller named does not exist. HTTP 404 `unknown` (the code the Python routes sent).
    #[error("{0}")]
    NotFound(String),
    /// A v0.2 interface whose lane has not landed yet (RUST-CONTRACTS.md section 10). HTTP 501
    /// `not_implemented`. None may be left at release.
    #[error("not implemented yet: {0}")]
    NotImplemented(&'static str),
    /// The audit chain cannot be checked: an audit table is no longer a plain table
    /// (`audit::verify_chain`). Someone with the owner's rights changed it, so a caller can tell this
    /// apart from a database that is down. HTTP 500, as any other server fault.
    #[error("{0}")]
    AuditUncheckable(String),
    /// The wearable partition job found unexpected schema state. HTTP 500.
    #[error("{0}")]
    PartitionState(String),
    /// The lock order broken, or its bookkeeping unreadable (`lock_set.rs`): a bug in the caller, never
    /// the person's input. HTTP 500, as any other server fault.
    #[error("{0}")]
    Lock(String),
    /// A profile key that does not open, or cannot be read or stored (`keys.rs`). Its message names
    /// no key. HTTP 500, as any other server fault.
    #[error(transparent)]
    Key(#[from] crate::keys::KeyError),
    /// The restore loaded the database and can resume once it can record the losses.
    #[error(
        "{0}. Resolve the reported error. Keep the app stopped and rerun the same restore \
         with the same backup, keyring, and options"
    )]
    RestoreLoss(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn access_denied(code: &str, message: impl Into<String>) -> Self {
        Error::AccessDenied {
            code: code.into(),
            message: message.into(),
            allowed: Vec::new(),
        }
    }

    pub fn access_denied_with(code: &str, message: impl Into<String>, allowed: Vec<String>) -> Self {
        Error::AccessDenied {
            code: code.into(),
            message: message.into(),
            allowed,
        }
    }

    /// The stable code when this is an access error.
    pub fn access_code(&self) -> Option<&str> {
        match self {
            Error::AccessDenied { code, .. } => Some(code),
            _ => None,
        }
    }

    /// The Postgres error message, for checks that a trigger fired (tests and job errors).
    pub fn db_message(&self) -> Option<String> {
        match self {
            Error::Db(sqlx::Error::Database(e)) => Some(e.message().to_string()),
            _ => None,
        }
    }
}

pub(crate) fn is_unique_violation(err: &sqlx::Error, constraint: &str) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db)
            if db.code().as_deref() == Some("23505") && db.constraint() == Some(constraint)
    )
}
