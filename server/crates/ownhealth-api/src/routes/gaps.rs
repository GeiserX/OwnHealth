//! Document gaps (`rules::gaps`): visits with no report on file and long stretches with no records,
//! computed on read and never stored, and the letter that asks a provider for a copy.
//!
//! ```text
//! GET /api/profiles/{p}/gaps?as_of=&lang=               read:records
//! GET /api/profiles/{p}/gaps/{key}/letter.pdf?lang=     read:records
//! ```
//!
//! The first answers the ownhealth.gaps/v1 document with the words in `lang`; a hole whose edge is a
//! lab value also needs read:labs (what the scopes leave out is counted in `withheld`). A gap the
//! person snoozed, dismissed or marked done on the Due list is in `hidden` with its `decision`. A visit
//! that only an insurance claim shows (`claim_without_report`, routes::claim_gaps) is listed when the
//! person turned that on and the caller may open the claims; `gaps_hash` never covers it. When the file
//! of those claims cannot be read, the same callers get `claims_unread: true`, and nobody else. The second
//! prints the access-request letter of a visit gap open today, for a profile whose country has one
//! (Spain: GDPR Art. 15 and Ley 41/2002 art. 18; the other EU and EEA countries: GDPR Art. 15). It
//! takes the language and nothing else: the identity number and the address print as blank lines,
//! so they are never sent or stored. A minor's letter is their legal representative's, whose name is a
//! blank line too. The letter prints the patient's name, so an access token gets 403 here in every
//! identity mode (tokens work only on /mcp), and an access whose identity mode hides names would get
//! 403 too. The audit row names the gap key and the visit's src id, never the name or the provider.
//! The letter is an export: it reads with the caller's own grant alone (403 `break_glass` when
//! read:records comes only from an open break-glass request).

use std::collections::HashMap;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use ownhealth_core::Runtime;
use ownhealth_core::access::{majority, today_utc};
use ownhealth_core::audit::write_audit;
use ownhealth_rules::gaps;
use serde_json::{Value, json};

use super::auth::{Check, R, ok};
use super::status::{event, parse_date};
use crate::error::ApiError;
use crate::extract::Caller;

fn lang_of(q: &HashMap<String, String>, check: &mut Check) -> Option<&'static str> {
    check.query_lang(q.get("lang").map(String::as_str))
}

async fn get_gaps(
    State(rt): State<Runtime>,
    Caller(c): Caller,
    Path(p): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> R {
    let mut check = Check::query();
    let as_of = parse_date(&q, &mut check);
    let lang = lang_of(&q, &mut check);
    check.done()?;
    let claims = super::claim_gaps::read(&rt, &c, &p, "read:records", None).await?;
    let mut tx = rt.pool.begin().await?;
    let perm = Caller(c.clone())
        .require(&mut tx, &p, Some("read:records"), None)
        .await?;
    let as_of = as_of.unwrap_or_else(today_utc);
    let doc = gaps::document(&mut tx, &perm.profile, as_of).await?;
    let own = claims.items(&mut tx, &perm, as_of).await?;
    let mut doc = gaps::with_decisions(&mut tx, gaps::add(doc, own.items), perm.profile.id, as_of).await?;
    if own.unread {
        doc["claims_unread"] = json!(true);
    }
    let mut e = event(&c, perm.profile.id, "GET /api/profiles/{p}/gaps");
    e.resource_type = Some("gaps".into());
    e.resource_ids = Some(vec![doc["gaps_hash"].as_str().unwrap_or_default().to_string()]);
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    ok(gaps::render(&doc, lang.unwrap_or(&c.lang), perm.read_scopes())?)
}

async fn get_letter(
    State(rt): State<Runtime>,
    Caller(c): Caller,
    Path((p, key)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> R {
    // access first, so an input check never answers for a profile the caller cannot read
    let mut tx = rt.pool.begin().await?;
    // an export: it reads with the caller's own grant alone, never through break-glass
    let perm = crate::routes::break_glass::own(
        Caller(c.clone())
            .require(&mut tx, &p, Some("read:records"), None)
            .await?,
        "read:records",
        "Emergency access cannot export this profile.",
    )?;
    // the letter prints the patient's name: an access that hides names gets no letter
    if c.identity_mode != "full" {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "This access hides names, and the letter prints the patient's name.",
        )
        .into());
    }
    let mut check = Check::query();
    let lang = lang_of(&q, &mut check).unwrap_or(ownhealth_core::langs::lang_or_default(&c.lang));
    // the language is the only input: nothing a person types reaches the letter or the audit row
    let mut extra: Vec<&String> = q.keys().filter(|k| *k != "lang").collect();
    extra.sort();
    for k in extra {
        check.push("extra_forbidden", k, "Extra inputs are not permitted", json!(q[k]));
    }
    check.done()?;
    let g = gaps::load()?;
    let today = today_utc();
    let doc = gaps::document(&mut tx, &perm.profile, today).await?;
    // a minor's letter is their legal representative's request on their behalf
    let on_behalf = perm
        .profile
        .is_minor(today, majority(&mut tx, perm.profile.household_id).await?);
    let unknown = || {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "unknown",
            "No such gap with a letter for this profile.",
        )
    };
    let item = doc["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| i["key"].as_str() == Some(key.as_str()))
        .cloned()
        .ok_or_else(unknown)?;
    let letter = item["letter"].as_str().and_then(|l| g.letter(l)).ok_or_else(unknown)?;
    let text = |k: &str| item[k].as_str().unwrap_or_default().to_string();
    let (provider, date) = (text("provider"), text("date"));
    let pdf = ownhealth_ops::letter_pdf::render(
        g,
        letter,
        &ownhealth_ops::letter_pdf::LetterIn {
            lang,
            name: &perm.profile.display_name,
            provider: &provider,
            date: &date,
            on_behalf,
        },
    );
    let srcs: Vec<String> = item["src"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let mut e = event(&c, perm.profile.id, "GET /api/profiles/{p}/gaps/{key}/letter.pdf");
    e.via = "export".into();
    e.action = "export".into();
    e.resource_type = Some("gap_letter".into());
    e.resource_ids = Some(vec![key.clone()]);
    e.rows_out = Some(1);
    e.src_ids = Some(srcs);
    e.bytes_out = Some(i32::try_from(pdf.len()).unwrap_or(i32::MAX));
    e.args_summary = Some(format!("letter={};lang={lang}", letter.id));
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    let filename = format!("ownhealth-letter-{}-{date}-{lang}.pdf", perm.profile.slug);
    let mut res = pdf.into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&format!("inline; filename=\"{filename}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(res)
}

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/gaps", get(get_gaps))
        .route("/profiles/{p}/gaps/{key}/letter.pdf", get(get_letter))
}
