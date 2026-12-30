//! The questions a person picks from the preparation text of their appointments and from their visit
//! preparation notes, on a sheet of their own (UI only, never MCP). The doctor summary stays as it is.
//!
//! ```text
//! GET  /api/profiles/{p}/visit-questions?appointment_id=     the questions the caller can read
//! POST /api/profiles/{p}/visit-questions/preview  {ids, lang?}   the sheet's texts
//! POST /api/profiles/{p}/visit-questions.pdf      {ids, lang?, sha256?}   the sheet, with step-up
//! ```
//!
//! The browser sends ids, never text. The preview and the PDF read the texts again with the caller's
//! permission of that moment and come from one `Sheet` (`make`). A preview names the PDF it stands for
//! by its `sha256`; sent back, it refuses a sheet that would print something else (a new day, a renamed
//! profile). All three need `read:records` on the
//! caller's own grant: the list exists to be printed, and emergency access never prints. An id the
//! caller cannot read, an outdated one and one that never existed get the same 404. Each answer writes
//! one audit row that names the appointments and the notes, never their text.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Permission, Principal, today_utc};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::sha256_of;
use ownhealth_core::langs::{LANGS, lang_or_default};
use ownhealth_core::visit_questions::{self as vq, QuestionSource};
use ownhealth_ops::visit_questions_pdf::{Sheet, render};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;

use super::auth::{Body, Check, Meta, Params, R, StepUpCaller, answer, uuid_param};
use super::status::event;
use crate::error::ApiError;
use crate::extract::Caller;

/// Ids in one selection, repeated ones included. More is refused, never cut.
pub const MAX_QUESTIONS: usize = 200;

const UNAVAILABLE: &str = "One or more of these questions are not available.";
const CHANGED: &str = "The sheet is no longer the one in the preview.";

pub fn phrases() -> Value {
    json!({ "unavailable": UNAVAILABLE, "changed": CHANGED })
}

#[derive(Debug, Deserialize)]
struct SheetIn {
    ids: Vec<String>,
    lang: Option<String>,
    /// The PDF route only: the `sha256` of the preview the person saw.
    sha256: Option<String>,
}

async fn permission(conn: &mut PgConnection, p: &Principal, profile: &str) -> R<Permission> {
    let perm = Caller(p.clone())
        .require(conn, profile, Some("read:records"), None)
        .await?;
    Ok(super::break_glass::own(
        perm,
        "read:records",
        "Emergency access cannot export this profile.",
    )?)
}

fn count(n: usize) -> Option<i32> {
    Some(i32::try_from(n).unwrap_or(i32::MAX))
}

/// The audit row of one answer: the appointments and notes it read from, and how many questions it holds.
fn audit_row(p: &Principal, perm: &Permission, tool: &str, sources: &[QuestionSource]) -> AuditEvent {
    let mut e = event(p, perm.profile.id, tool);
    e.resource_type = Some("visit_questions".into());
    e.resource_ids = Some(sources.iter().map(|s| format!("{}:{}", s.kind, s.id)).collect());
    e.src_ids = Some(sources.iter().filter_map(|s| s.src_id.clone()).collect());
    let questions = sources.iter().map(|s| s.questions.len()).sum();
    e.rows_out = count(questions);
    e.args_summary = Some(format!("questions={questions}"));
    e
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn list(State(rt): State<Runtime>, Caller(p): Caller, Path(profile): Path<String>, Query(q): Params) -> R {
    let mut check = Check::query();
    let appointment = match q.get("appointment_id") {
        None => None,
        raw => uuid_param(&mut check, "appointment_id", raw),
    };
    check.done()?;
    let mut tx = rt.pool.begin().await?;
    let perm = permission(&mut tx, &p, &profile).await?;
    let sources = vq::list(&mut tx, &perm, appointment).await?;
    let e = audit_row(&p, &perm, "GET /api/profiles/{p}/visit-questions", &sources);
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    let items: Vec<Value> = sources
        .iter()
        .map(|s| {
            json!({
                "kind": s.kind,
                "id": s.id,
                "title": s.title,
                "at": s.at,
                "sensitivity": s.sensitivity,
                "questions": s.questions.iter().map(|q| json!({"id": q.id, "text": q.text})).collect::<Vec<_>>(),
            })
        })
        .collect();
    let body = json!({ "items": items, "max": MAX_QUESTIONS });
    Ok(no_store(answer(StatusCode::OK, body, &[])))
}

/// One sheet, ready to show or to send.
struct Made {
    perm: Permission,
    sources: Vec<QuestionSource>,
    sheet: Sheet,
    pdf: Vec<u8>,
    pages: usize,
    date: String,
}

impl Made {
    fn audit_row(&self, p: &Principal, tool: &str) -> AuditEvent {
        let mut e = audit_row(p, &self.perm, tool, &self.sources);
        e.args_summary = Some(format!(
            "lang={};questions={};pages={}",
            self.sheet.lang,
            self.sheet.questions.len(),
            self.pages
        ));
        e
    }
}

/// The one way from a selection to a sheet, for the preview and for the PDF.
async fn make(conn: &mut PgConnection, p: &Principal, profile: &str, body: &SheetIn) -> R<Made> {
    let lang = body.lang.as_deref().unwrap_or_else(|| lang_or_default(&p.lang));
    Check::body()
        .literal("lang", Some(lang), &LANGS)
        .items("ids", body.ids.len(), 1, MAX_QUESTIONS)
        .done()?;
    let perm = permission(&mut *conn, p, profile).await?;
    let sources = vq::list(&mut *conn, &perm, None).await?;
    let sources = vq::select(sources, &body.ids)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "visit_questions_unavailable", UNAVAILABLE))?;
    let date = today_utc().format("%Y-%m-%d").to_string();
    let questions = sources.iter().flat_map(|s| s.questions.iter().map(|q| q.text.as_str()));
    let sheet = Sheet::new(lang, &perm.profile.display_name, &date, questions);
    let (pdf, pages) = render(&sheet);
    Ok(Made {
        perm,
        sources,
        sheet,
        pdf,
        pages,
        date,
    })
}

async fn preview(
    State(rt): State<Runtime>,
    Caller(p): Caller,
    Path(profile): Path<String>,
    Body(body): Body<SheetIn>,
) -> R {
    let mut tx = rt.pool.begin().await?;
    let made = make(&mut tx, &p, &profile, &body).await?;
    let e = made.audit_row(&p, "POST /api/profiles/{p}/visit-questions/preview");
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    let mut body = made.sheet.preview(made.pages);
    body["sha256"] = json!(sha256_of(&made.pdf));
    Ok(no_store(answer(StatusCode::OK, body, &[])))
}

async fn print(
    State(rt): State<Runtime>,
    StepUpCaller(p): StepUpCaller,
    meta: Meta,
    Path(profile): Path<String>,
    Body(body): Body<SheetIn>,
) -> R {
    let mut tx = rt.pool.begin().await?;
    let made = make(&mut tx, &p, &profile, &body).await?;
    if body.sha256.as_ref().is_some_and(|seen| *seen != sha256_of(&made.pdf)) {
        return Err(ApiError::new(StatusCode::CONFLICT, "visit_questions_changed", CHANGED).into());
    }
    let mut e = made.audit_row(&p, "POST /api/profiles/{p}/visit-questions.pdf");
    e.via = "export".into();
    e.action = "export".into();
    e.bytes_out = count(made.pdf.len());
    e.ip = meta.ip.clone();
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    let filename = format!(
        "ownhealth-visit-questions-{}-{}-{}.pdf",
        made.perm.profile.slug, made.sheet.lang, made.date
    );
    let mut res = no_store(made.pdf.into_response());
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
    if let Ok(v) = HeaderValue::from_str(&format!("inline; filename=\"{filename}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(res)
}

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/visit-questions", get(list))
        .route("/profiles/{p}/visit-questions/preview", post(preview))
        .route("/profiles/{p}/visit-questions.pdf", post(print))
}
