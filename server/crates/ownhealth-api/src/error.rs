//! Errors as FastAPI answered them: `{"detail": {"code": ..., "message": ..., ...}}`.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ownhealth_core::Error;
use ownhealth_core::storage::{Full, NOTHING_CHANGED};
use serde_json::{Map, Value, json};

pub type ApiResult<T> = Result<T, ApiError>;

/// PostgreSQL's `lock_not_available`: a `NOWAIT` lock another transaction holds.
const LOCK_NOT_AVAILABLE: &str = "55P03";
/// The code of a change that met a lock it may not wait for; the client sends it again.
pub const BUSY: &str = "busy";
const BUSY_RETRY_SECONDS: u64 = 1;
/// The code of a request that a full disk of the server refused.
pub const STORAGE_FULL: &str = "storage_full";

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
    /// Merged into `detail` after code and message (e.g. `allowed`).
    pub extra: Box<Map<String, Value>>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &str, message: impl Into<String>) -> ApiError {
        ApiError {
            status,
            code: code.into(),
            message: message.into(),
            extra: Box::default(),
        }
    }

    pub fn with(mut self, key: &str, value: Value) -> ApiError {
        self.extra.insert(key.into(), value);
        self
    }

    pub fn unauthenticated() -> ApiError {
        ApiError::new(StatusCode::UNAUTHORIZED, "unauthenticated", "Log in first.")
    }

    pub fn not_found() -> ApiError {
        ApiError::new(StatusCode::NOT_FOUND, "not_found", "Not found.")
    }
}

impl From<Error> for ApiError {
    fn from(e: Error) -> ApiError {
        // a disk of the server is full: the change rolled back whole, and the message names the disk by
        // what it holds
        if let Some(full) = Full::of(&e) {
            tracing::error!(error = %full, "request failed");
            full.log();
            return ApiError::new(
                StatusCode::INSUFFICIENT_STORAGE,
                STORAGE_FULL,
                format!("{full}. {NOTHING_CHANGED}"),
            );
        }
        match e {
            Error::AccessDenied { code, message, allowed } => {
                let status = if code == "profile_not_granted" {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::FORBIDDEN
                };
                ApiError::new(status, &code, message).with("allowed", json!(allowed))
            }
            // a held study whose upload was removed: its own code, so a page can say it in the person's language
            Error::Review(m) if m == ownhealth_imaging::import::UPLOAD_REMOVED => {
                ApiError::new(StatusCode::CONFLICT, "upload_removed", m)
            }
            // an upload whose stored zip a release deleted before it was recorded
            Error::Review(m) if m == ownhealth_imaging::upload::UPLOAD_LOST => {
                ApiError::new(StatusCode::CONFLICT, "upload_lost", m)
            }
            // a birth-date confirmation made against dates that changed while the item was open
            Error::Review(m) if m == ownhealth_ingest_structured::apple_health::BIRTH_DATE_CHANGED => {
                ApiError::new(StatusCode::CONFLICT, "birth_date_changed", m)
            }
            Error::Review(m) | Error::Lifecycle(m) | Error::Provenance(m) => {
                ApiError::new(StatusCode::CONFLICT, "conflict", m)
            }
            Error::Upload(m) => ApiError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_upload", m),
            Error::Invalid(m) => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid", m),
            Error::BadRequest(m) => ApiError::new(StatusCode::BAD_REQUEST, "bad_request", m),
            Error::Coded(c) => {
                let status = if c.conflict {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::UNPROCESSABLE_ENTITY
                };
                let mut e = ApiError::new(status, c.code, c.message);
                *e.extra = c.details;
                e
            }
            // an end before the start: its own code and both fields, so a form can mark the end date
            Error::DateRange { start, end } => {
                ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "date_range", e.to_string())
                    .with("field", json!(end))
                    .with("start_field", json!(start))
            }
            Error::WearableIngestDenied { .. } => {
                ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid", e.to_string())
            }
            // a row whose stored file is gone: its own code, so a page can say it in the person's language
            Error::NotFound(m) if m == ownhealth_core::blobs::MISSING_FILE => {
                ApiError::new(StatusCode::NOT_FOUND, "blob_missing", m)
            }
            Error::NotFound(m) => ApiError::new(StatusCode::NOT_FOUND, "unknown", m),
            // a profile a restore of an older backup brought back after its delete: its key is
            // shredded, so it takes no new file; deleting it again removes the rest
            Error::Key(k) if k.0 == ownhealth_core::keys::PROFILE_DELETED => ApiError::new(
                StatusCode::GONE,
                "profile_deleted",
                "This profile was deleted. A restore brought its records back; delete it again to remove them.",
            ),
            // The server's own keys (a keyring folder with the wrong owner or mode, another secrets
            // key): the person cannot change that and a retry does not help, so the page says who
            // must act. The log carries the fix, and /readyz fails until it is made.
            Error::Key(k) => {
                tracing::error!(error = %k.0, "the profile keys cannot be used");
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "keys_unavailable",
                    "The server cannot use its encryption keys, so it stores no new file. Its administrator must fix this: the server log says what to change (deploy/README.md, \"The keyring\").",
                )
            }
            // a newer version upgraded the database while this server ran: the change rolled back whole
            Error::SchemaNewer(_) => {
                tracing::error!(error = %e, "a write was refused");
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "schema_newer",
                    "A newer version of OwnHealth has updated the database, so this server saved nothing. Its administrator must start the current version.",
                )
            }
            Error::NotImplemented(what) => ApiError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                format!("Not implemented yet: {what}."),
            ),
            // a profile lock taken without waiting after a file claim (`lock_set`), that another
            // transaction holds: the change rolled back whole, and the same request succeeds once that
            // transaction ends
            Error::Db(sqlx::Error::Database(d)) if d.code().as_deref() == Some(LOCK_NOT_AVAILABLE) => ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                BUSY,
                "Another change to this profile is running. Try again in a moment.",
            )
            .with("retry_after_s", json!(BUSY_RETRY_SECONDS)),
            Error::DocumentBusy(e) => Error::Db(e).into(),
            other => {
                tracing::error!(error = %other, "request failed");
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "Internal error.")
            }
        }
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> ApiError {
        Error::Db(e).into()
    }
}

impl From<ownhealth_auth::csrf::CsrfFailed> for ApiError {
    fn from(e: ownhealth_auth::csrf::CsrfFailed) -> ApiError {
        ApiError::new(StatusCode::FORBIDDEN, "csrf_failed", e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut detail = Map::new();
        detail.insert("code".into(), json!(self.code));
        detail.insert("message".into(), json!(self.message));
        detail.extend(*self.extra);
        let mut response = (self.status, Json(json!({ "detail": detail }))).into_response();
        if self.code == BUSY {
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from(BUSY_RETRY_SECONDS),
            );
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use ownhealth_core::storage::Volume;

    use super::*;

    /// A full disk answers with its own code, and names the disk by what it holds.
    #[test]
    fn a_full_disk_has_its_own_answer() {
        let full = Volume::Documents.tag(std::io::ErrorKind::StorageFull.into());
        let e = ApiError::from(Error::Io(full));
        assert_eq!(e.status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(e.code, "storage_full");
        assert_eq!(
            e.message,
            "not enough free space for document storage. Nothing was changed. \
             The same request works again once there is space"
        );
        let other = ApiError::from(Error::Io(std::io::ErrorKind::PermissionDenied.into()));
        assert_eq!(
            (other.code.as_str(), other.message.as_str()),
            ("internal", "Internal error.")
        );
    }
}
