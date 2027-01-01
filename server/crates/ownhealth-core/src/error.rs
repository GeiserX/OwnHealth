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
    /// A refusal a page says in the person's own language: a stable code and the values its message
    /// needs. HTTP 409 when it conflicts with what is stored, 422 when the input is wrong.
    #[error("{}", .0.message)]
    Coded(Box<Coded>),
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
    /// The database holds migrations this process does not know: a newer version has upgraded it, and
    /// this process may write rows that miss what the newer schema records. HTTP 503 `schema_newer`.
    #[error("database has migrations this code does not know: {0:?}; the schema is newer than the code")]
    SchemaNewer(Vec<i32>),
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
    /// Another transaction holds a document that an import asks for without a wait
    /// (`review_locks::hold_named_document`). The job waits and runs again. HTTP 503 `busy`, as any other held row.
    #[error(transparent)]
    DocumentBusy(sqlx::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// The body of [`Error::Coded`].
#[derive(Debug, Clone, PartialEq)]
pub struct Coded {
    /// Stable, for a page to translate.
    pub code: &'static str,
    /// The same refusal in English, for logs and for a client that does not know the code.
    pub message: String,
    /// The values the message names (dates, line numbers), by name.
    pub details: serde_json::Map<String, serde_json::Value>,
    /// A conflict with stored data (HTTP 409); otherwise wrong input (HTTP 422).
    pub conflict: bool,
}

impl Error {
    /// [`Error::Coded`]. `details` is an object; any other value is dropped.
    pub fn coded(code: &'static str, message: impl Into<String>, details: serde_json::Value, conflict: bool) -> Self {
        Error::Coded(Box::new(Coded {
            code,
            message: message.into(),
            details: match details {
                serde_json::Value::Object(m) => m,
                _ => serde_json::Map::new(),
            },
            conflict,
        }))
    }

    /// The stable code of an [`Error::Coded`].
    pub fn coded_code(&self) -> Option<&'static str> {
        match self {
            Error::Coded(c) => Some(c.code),
            _ => None,
        }
    }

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

/// A row an exclusion constraint refused (SQLSTATE 23P01), by constraint name.
pub fn is_exclusion_violation(err: &sqlx::Error, constraint: &str) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db)
            if db.code().as_deref() == Some("23P01") && db.constraint() == Some(constraint)
    )
}

pub(crate) fn is_unique_violation(err: &sqlx::Error, constraint: &str) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db)
            if db.code().as_deref() == Some("23505") && db.constraint() == Some(constraint)
    )
}
