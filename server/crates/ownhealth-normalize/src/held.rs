//! What a held item tells of stored results, by who asks: the one rule behind the review card, its lists and the
//! full export (issue 559). A held row repeats or contradicts results it does not hold, so its checks can quote
//! one the reader may not read.

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate};
use ownhealth_core::access::Permission;
use ownhealth_core::observations::ObservationIn;
use ownhealth_core::{Result, review};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::RefBasis;

/// Who asks for the results of one profile.
pub trait ResultReader: Sized + Send + Sync {
    fn profile_id(&self) -> Uuid;

    fn sex_at_birth(&self) -> Option<&str>;

    /// Whether they may read the ordinary data of `scope`.
    fn reads(&self, scope: &str) -> bool;

    /// The same for its sensitive data.
    fn reads_sensitive(&self, scope: &str) -> bool;

    /// Whether they open this file, on whichever profile it is. A reader of this profile alone has the files on it.
    fn opens_file(&self, conn: &mut PgConnection, file: Uuid) -> impl Future<Output = Result<bool>> + Send {
        let profile = self.profile_id();
        async move {
            Ok(
                sqlx::query_scalar("select exists (select 1 from document where id = $1 and profile_id = $2)")
                    .bind(file)
                    .bind(profile)
                    .fetch_one(conn)
                    .await?,
            )
        }
    }

    /// The same reader without the emergency access they have. None when they have none.
    fn without_emergency(&self) -> Option<Self> {
        None
    }

    /// Record that emergency access showed them something.
    fn record_emergency(&self) {}
}

impl ResultReader for Permission {
    fn profile_id(&self) -> Uuid {
        self.profile.id
    }

    fn sex_at_birth(&self) -> Option<&str> {
        self.profile.sex_at_birth.as_deref()
    }

    fn reads(&self, scope: &str) -> bool {
        self.has(scope)
    }

    fn reads_sensitive(&self, scope: &str) -> bool {
        self.may_read_sensitive(scope)
    }

    async fn opens_file(&self, conn: &mut PgConnection, file: Uuid) -> Result<bool> {
        ownhealth_core::documents::file_opens_anywhere(conn, self, file).await
    }

    fn without_emergency(&self) -> Option<Self> {
        self.emergency.is_some().then(|| self.own_only())
    }

    fn record_emergency(&self) {
        self.read_scopes();
    }
}

/// A result a review item holds (a candidate row, an amended report, each row an agent proposes) was
/// judged as if no pregnancy were recorded, as a stored row is (issue 517). When a band for pregnancy
/// could judge it, it is shown as a stored row is ([`crate::show_judgements`]). A
/// reviewer without read:sensitive for its category is shown it unassessed, with no range check, and
/// without the reasons and the note that only a range check gave: the item reads the same whether or
/// not a pregnancy is recorded (issue 432). Any other reviewer is shown it unassessed when a recorded
/// pregnancy covers its date, with the check that says why. An agent's change to one record holds no
/// judged result, only checks ([`settle_change_checks`]).
///
/// While the item waits, its result is shown with the range accepting it now would store: the sex at birth or
/// the birth date can have been corrected since it was queued ([`show_current_range`], issue 573).
///
/// A check that a held result repeats or contradicts an accepted one names that one, so it is shown only to
/// a reviewer who may read it ([`show_held_match`], issues 550 and 551). A caller with no permission on the item's
/// profile (no `reader`) is shown none.
///
/// `item` has the item's `payload` and `reasons`. The review card and the full export both ask this, so an archive
/// tells a caller nothing the card would not (issue 559).
pub async fn show_held_judgement<R: ResultReader>(
    conn: &mut PgConnection,
    reader: Option<&R>,
    item: &mut Map<String, Value>,
) -> Result<()> {
    let waits = item.get("status").is_none_or(|status| status == "open");
    let Some(payload) = item.get_mut("payload") else {
        return Ok(());
    };
    let mut withheld = WithheldReasons::default();
    let mut days = None;
    if payload.get("observation").is_some_and(Value::is_object) {
        show_held_row(conn, reader, payload, waits, &mut days, &mut withheld).await?;
    } else if let Some(rows) = payload.get_mut("rows").and_then(Value::as_array_mut) {
        for row in rows {
            show_held_row(conn, reader, row, waits, &mut days, &mut withheld).await?;
        }
    }
    if !withheld.any {
        return Ok(());
    }
    if !withheld.failed
        && let Some(why_not) = payload.get_mut("why_not").and_then(Value::as_array_mut)
    {
        why_not.retain(|why| why.as_str() != Some("a check failed"));
    }
    if let Some(reasons) = item.get_mut("reasons").and_then(Value::as_array_mut) {
        reasons.retain(|reason| {
            reason
                .as_str()
                .is_none_or(|reason| !withheld.dropped.contains(reason) || withheld.kept.contains(reason))
        });
        withheld.judged.retain(|reason| withheld.kept.contains(reason));
        withheld.added.append(&mut withheld.judged);
        for reason in withheld.added {
            if !reasons.contains(&json!(reason)) {
                reasons.push(json!(reason));
                // in the order a proposal is stored with, so the place of a reason tells nothing
                reasons.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            }
        }
    }
    Ok(())
}

/// The range the card of a waiting result shows `reader`, when it hides the one accepting it now would store
/// ([`show_held_judgement`]). None when it shows that one, or holds no single result.
pub async fn hidden_card_range<R: ResultReader>(
    conn: &mut PgConnection,
    reader: &R,
    payload: &Value,
) -> Result<Option<Value>> {
    let Some(mut payload) = payload.as_object().cloned() else {
        return Ok(None);
    };
    if !payload.get("observation").is_some_and(Value::is_object) {
        return Ok(None);
    }
    // the range alone: no check is shown, so none is read
    review::settle_legacy_checks(&mut payload);
    payload.shift_remove("checks");
    let mut item = Map::from_iter([("payload".to_string(), Value::Object(payload))]);
    let mut stored = item.clone();
    show_held_judgement(&mut *conn, Some(reader), &mut item).await?;
    show_held_judgement(&mut *conn, None::<&R>, &mut stored).await?;
    let range = |item: &Map<String, Value>| {
        let shown = &item["payload"]["observation"];
        json!({"ref_low": shown["ref_low"], "ref_high": shown["ref_high"],
            "printed_ref_range": shown["printed_ref_range"]})
    };
    let shown = range(&item);
    Ok((shown != range(&stored)).then_some(shown))
}

/// What the results of one item leave of its reasons once range checks are withheld from a reviewer:
/// the reasons only a withheld range check gave (`dropped`), those another failed check gives
/// (`kept`), whether one of those failed at all, and the reasons of the checks added for this reviewer.
#[derive(Default)]
struct WithheldReasons {
    any: bool,
    dropped: BTreeSet<String>,
    kept: BTreeSet<String>,
    added: BTreeSet<String>,
    /// The reasons of the checks the range gives now ([`show_current_range`]).
    judged: BTreeSet<String>,
    failed: bool,
}

/// Give a waiting result the range, flag and range checks accepting it now would store, when its range is no
/// longer the one it was queued with. One queued with no basis, whose range still stands, takes only the flag:
/// nothing says how its range was judged then, and a range check that failed is why it waits, so it stays.
async fn show_current_range(
    conn: &mut PgConnection,
    row: &mut Map<String, Value>,
    withheld: &mut WithheldReasons,
) -> Result<()> {
    let Some((was, timing, part)) = review::held_result(&Value::Object(row.clone())) else {
        return Ok(());
    };
    let Some(now) = crate::store::held_result_now(&mut *conn, was.clone(), timing, part).await? else {
        return Ok(());
    };
    // whether limits judge, and whether the source sent a range for pregnancy, which decides below who is
    // shown the result assessed: an item an older release queued says neither
    let says = |obs: &ObservationIn| {
        let basis = obs.ref_basis.as_ref();
        basis.map_or((false, false, false), |basis| {
            (basis.unfit, basis.inactive, basis.pregnancy_range_sent)
        })
    };
    if (was.ref_low, was.ref_high, &was.printed_ref_range, &was.ref_applies)
        == (now.ref_low, now.ref_high, &now.printed_ref_range, &now.ref_applies)
        && says(&was) == says(&now)
        && (was.ref_basis.is_none() || was.interpretation == now.interpretation)
    {
        if was.interpretation != now.interpretation
            && let Some(observation) = row.get_mut("observation").and_then(Value::as_object_mut)
        {
            observation.insert("interpretation".into(), json!(now.interpretation));
        }
        return Ok(());
    }
    let checks = crate::store::held_range_checks(&mut *conn, &now, timing, part).await?;
    let now = serde_json::to_value(&now)?;
    if let Some(observation) = row.get_mut("observation").and_then(Value::as_object_mut) {
        for key in [
            "ref_low",
            "ref_high",
            "printed_ref_range",
            "ref_applies",
            "ref_basis",
            "interpretation",
        ] {
            observation.insert(key.into(), now[key].clone());
        }
    }
    let reason = |check: &Value| {
        check["reason"]
            .as_str()
            .filter(|_| check["ok"] != true)
            .map(String::from)
    };
    if let Some(shown) = row.get_mut("checks").and_then(Value::as_array_mut) {
        shown.retain(|check| {
            let range = crate::check_tells_judgement(check);
            if range {
                withheld.dropped.extend(reason(check));
            }
            !range
        });
        let mut told = Vec::new();
        for check in &checks {
            let check = serde_json::to_value(check)?;
            if crate::check_tells_judgement(&check) {
                withheld.judged.extend(reason(&check));
                told.push(check);
            }
        }
        // before the checks that tell of stored results, whose place tells nothing
        shown.splice(0..0, told);
    }
    withheld.any = true;
    Ok(())
}

/// [`show_held_judgement`] for one held result: `row` has its `observation` and its `checks`. `days`
/// are the recorded pregnancies, read once for the item and only for a reviewer who may read them.
async fn show_held_row<R: ResultReader>(
    conn: &mut PgConnection,
    reader: Option<&R>,
    row: &mut Value,
    waits: bool,
    days: &mut Option<crate::PregnantDays>,
    withheld: &mut WithheldReasons,
) -> Result<()> {
    let date = review::payload_date(row);
    let Some(row) = row.as_object_mut() else {
        return Ok(());
    };
    review::settle_legacy_checks(row);
    if waits {
        show_current_range(&mut *conn, row, withheld).await?;
    }
    // whether the result is shown unassessed, and whether a recorded pregnancy is why
    let (mut withhold, mut covered) = (false, false);
    if let Some(reader) = reader
        && let Some(observation) = row.get_mut("observation").and_then(Value::as_object_mut)
    {
        let category = observation
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("laboratory");
        let reads_sensitive = reader.reads_sensitive(ownhealth_core::observations::category_scope(category));
        let basis: Option<crate::RefBasis> = observation
            .get("ref_basis")
            .and_then(|basis| serde_json::from_value(basis.clone()).ok());
        let banded = crate::pregnancy_band_could_judge(
            observation.get("printed_ref_range").and_then(Value::as_str),
            basis.as_ref(),
            reader.sex_at_birth(),
        );
        if banded && reads_sensitive {
            if days.is_none() {
                *days = Some(crate::PregnantDays::load(&mut *conn, reader.profile_id(), None).await?);
            }
            if date.is_some_and(|date| days.as_ref().is_some_and(|days| days.covers(date))) {
                let flag =
                    crate::unjudged_flag(basis.as_ref(), observation.get("printed_flag").and_then(Value::as_str));
                crate::withhold_held_assessment(observation);
                observation.insert("interpretation".into(), json!(flag));
                (withhold, covered) = (true, true);
            }
        } else if banded {
            crate::withhold_held_assessment(observation);
            withhold = true;
        }
    }
    withheld.any |= withhold;
    show_held_match(&mut *conn, reader, row, withheld).await?;
    // the checks that tell how the range judged an unassessed result go, with the reasons only they
    // gave; every other failed check of the item keeps its reason
    if let Some(checks) = row.get_mut("checks").and_then(Value::as_array_mut) {
        checks.retain(|check| {
            let range = withhold && crate::check_tells_judgement(check);
            if check.get("ok").and_then(Value::as_bool) != Some(true) {
                let reason = check
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.is_empty())
                    .map(str::to_string);
                if range {
                    withheld.dropped.extend(reason);
                } else {
                    withheld.failed = true;
                    withheld.kept.extend(reason);
                }
            }
            !range
        });
        if covered {
            let why = crate::pregnancy_unjudged_check();
            withheld.failed = true;
            withheld.kept.extend(why.reason.clone());
            checks.push(serde_json::to_value(why)?);
        }
    }
    Ok(())
}

/// Which stored result a held row is said to repeat or contradict: one this reviewer may read. A row whose own
/// checks do not tell of all its matches holds them all, the one that counts first
/// ([`review::HIDDEN_CHECKS`]). When the reviewer may not read all its own checks tell of, or
/// the first match is not among them (an agent was not told of it), the first readable one is shown in place of
/// them, so the row reads as if no other were on file. A match always comes after the other checks: its place
/// must not tell what the agent was told.
///
/// A row a PDF import held has one check for each result it matches
/// ([`review::STORED_MATCHES`]): every reviewer is shown those of the results they may read, in
/// place of the row's own. Neither field itself ever shows.
async fn show_held_match<R: ResultReader>(
    conn: &mut PgConnection,
    reader: Option<&R>,
    row: &mut Map<String, Value>,
    withheld: &mut WithheldReasons,
) -> Result<()> {
    let all = row.shift_remove(review::HIDDEN_CHECKS);
    let all = all.as_ref().and_then(Value::as_array);
    let stored = row.shift_remove(review::STORED_MATCHES);
    let stored = stored.as_ref().and_then(Value::as_array);
    let Some(checks) = row.get("checks").and_then(Value::as_array) else {
        return Ok(());
    };
    let matches = |check: &Value| check["ok"] != true && check["name"].as_str().is_some_and(crate::matches_result);
    let told: Vec<Value> = checks.iter().filter(|check| matches(check)).cloned().collect();
    let observation = row.get("observation").unwrap_or(&Value::Null);
    let mut shown = Vec::new();
    if let Some(reader) = reader {
        // a check that names no result is not among the stored ones: it keeps its own rule
        let unnamed = told
            .iter()
            .filter(|check| stored.is_none() || crate::matched_observation(check).is_none());
        for check in stored.into_iter().flatten().chain(unnamed) {
            if match_readable(&mut *conn, reader, observation, check).await? {
                shown.push(check.clone());
            }
        }
        if stored.is_none()
            && let Some(all) = all
            && (shown.len() < told.len() || all.first() != told.first())
        {
            shown.clear();
            for check in all {
                if match_readable(&mut *conn, reader, observation, check).await? {
                    shown.push(check.clone());
                    break;
                }
            }
        }
        // shown only because of emergency access: that is a use of it, also when the row itself is not
        if let Some(own) = reader.without_emergency() {
            for check in &shown {
                if !match_readable(&mut *conn, &own, observation, check).await? {
                    reader.record_emergency();
                    break;
                }
            }
        }
    }
    if let Some(checks) = row.get_mut("checks").and_then(Value::as_array_mut) {
        checks.retain(|check| !matches(check));
        checks.extend(shown.iter().cloned());
    }
    if shown == told {
        return Ok(());
    }
    let reasons = |checks: &[Value]| -> Vec<String> {
        let reasons = checks.iter().filter_map(|check| check["reason"].as_str());
        reasons.filter(|reason| !reason.is_empty()).map(String::from).collect()
    };
    withheld.any = true;
    withheld.dropped.extend(reasons(&told));
    withheld.added.extend(reasons(&shown));
    Ok(())
}

/// Whether `reader` may be shown a check of a held row that tells of a stored result: the one it names, or, from
/// an import that did not name it yet, every one it can be about.
async fn match_readable<R: ResultReader>(
    conn: &mut PgConnection,
    reader: &R,
    observation: &Value,
    check: &Value,
) -> Result<bool> {
    Ok(match crate::matched_observation(check) {
        Some(id) => crate::observations_readable(conn, reader, &[id]).await?,
        None => crate::unnamed_match_readable(conn, reader, observation, check).await?,
    })
}

/// Whether a result a re-derivation names is withheld from `reader` (issue 432): for a reader without
/// read:sensitive for lab results, a sensitive one, or one a band for pregnancy could judge, which
/// that reader reads unassessed. The one rule behind the entries the item shows (REST `GET
/// /api/review`, and the full export) and whether the item shows at all.
pub fn rederive_row_withheld<R: ResultReader>(
    reader: &R,
    is_sensitive: bool,
    printed_ref_range: Option<&str>,
    ref_basis: Option<&RefBasis>,
) -> bool {
    !reader.reads_sensitive("read:labs")
        && (is_sensitive || crate::pregnancy_band_could_judge(printed_ref_range, ref_basis, reader.sex_at_birth()))
}

/// The date a proposed correction of a result is stored on: the one it asks for, else the corrected
/// result's own. None when the proposal keeps neither (it moves the result to a category of another
/// scope, so it does not quote the previous fields).
pub fn change_date(fields: Option<&Map<String, Value>>, previous: Option<&Map<String, Value>>) -> Option<NaiveDate> {
    let timing = [fields, previous].into_iter().flatten().find_map(|f| f.get("timing"))?;
    match timing["effective_at"].as_str() {
        Some(at) => DateTime::parse_from_rfc3339(at).ok().map(|at| at.date_naive()),
        None => {
            let day = timing["date"].as_str()?;
            let parsed = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
            (parsed.format("%Y-%m-%d").to_string() == day).then_some(parsed)
        }
    }
}

/// Settle the checks of a proposal's `payload` for this reader. A proposal whose result a range for
/// pregnancy could judge holds two lists: `checks`, for a date a pregnancy covers, and
/// `unassessed_checks`, for any other. The first is shown only to a reader with `read:sensitive`
/// while a pregnancy recorded now covers the date (issue 522); the field itself never shows
/// (issue 432). A proposal that does not say its date keeps the checks it was made with.
pub async fn settle_change_checks<R: ResultReader>(
    conn: &mut PgConnection,
    reader: Option<&R>,
    payload: &mut Map<String, Value>,
) -> Result<()> {
    let Some(unassessed) = payload.shift_remove("unassessed_checks") else {
        return Ok(());
    };
    let category = payload.get("category").and_then(Value::as_str).unwrap_or_default();
    let applies = match reader.filter(|reader| reader.reads_sensitive(category)) {
        Some(reader) => {
            let fields = payload.get("draft").and_then(|draft| draft["fields"].as_object());
            let previous = payload.get("previous_fields").and_then(Value::as_object);
            match change_date(fields, previous) {
                Some(date) => pregnancy_covers(conn, reader, date).await?,
                None => true,
            }
        }
        None => false,
    };
    if !applies {
        payload.insert("checks".into(), unassessed);
    }
    Ok(())
}

/// Whether a pregnancy recorded now covers `date`, so that a range for pregnancy leaves a result of
/// that day unjudged. Never for a male profile, whose results every reader is shown as judged.
pub async fn pregnancy_covers<R: ResultReader>(conn: &mut PgConnection, reader: &R, date: NaiveDate) -> Result<bool> {
    Ok(crate::known_sex(reader.sex_at_birth()) != Some("male")
        && crate::pregnant_on(conn, reader.profile_id(), date).await?)
}
