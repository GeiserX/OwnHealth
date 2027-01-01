//! A person withdraws one genome finding known to be wrong: a lab artefact, or a call a clinical test
//! refuted. The facts file and its rows stay as imported (they are immutable); the withdrawal lives
//! beside them in `genome_finding_withdrawal`, keyed by profile and the deterministic fact id, so a
//! re-import of the same OwnGenome output keeps the finding withdrawn. A withdrawn finding leaves every
//! read built on [`crate::findings::visible_rows`]: the Genome page, the PGx grid, the drug check, the
//! couple screen, variant lookups' `cited_by_findings`, the summary and MCP. The page lists it apart,
//! with its reason, and the person can restore it. Both acts are audited by the caller.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use ownhealth_core::lock_set::{RowMode, lock_profile};
use ownhealth_core::{Error, Result};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::findings::{FindingRow, dedupe, finding_out, rows_ever_withdrawn, rows_withdrawn, visible_rows};
use crate::sensitive::norm_chrom_sql;

/// The longest reason kept, in characters (the cap of every free-text field of the facts file).
pub const REASON_MAX: usize = 2000;

/// Advisory lock classid every withdrawal and restore takes in shared mode, with `objid =
/// pg_catalog.hashtext(profile_id::text)`, before it stamps `withdrawn_at` or `restored_at` with
/// `clock_timestamp()`. MCP pins a first page's cutoff before the start of any such writer in flight
/// on the profile, so a withdrawal that commits after the first page always stamps later than that
/// cutoff and [`changed_since`] refuses the next page.
pub const WRITE_LOCK_CLASSID: i32 = 0x4f48_4757; // "OHGW"

/// Mark this transaction as an in-flight withdrawal writer of `profile_id` (see [`WRITE_LOCK_CLASSID`]).
async fn claim_write(conn: &mut PgConnection, profile_id: Uuid) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock_shared($1, pg_catalog.hashtext($2::text))")
        .bind(WRITE_LOCK_CLASSID)
        .bind(profile_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// How long a withdrawal or a restore waits for another change of the person: a genome import or a ClinVar
/// comparison can hold them for minutes. Then it fails with `lock_not_available`, which a route answers as
/// "busy, try again" with nothing saved.
const LOCK_WAIT: &str = "set local lock_timeout = '500ms'";

/// Hold the person's `profile` row before a withdrawal or a restore: step 1 of the lock order
/// ([`ownhealth_core::lock_set`]), so take it before any other lock. A genome import and a ClinVar comparison
/// hold the same row in share mode until they commit, so one of the two always sees what the other wrote. The
/// caller reads what it acts on after this, in a read committed transaction.
pub async fn lock_person(conn: &mut PgConnection, profile_id: Uuid) -> Result<()> {
    sqlx::query(LOCK_WAIT).execute(&mut *conn).await?;
    let found = lock_profile(&mut *conn, profile_id, RowMode::NoKeyUpdate).await?;
    sqlx::query("reset lock_timeout").execute(&mut *conn).await?;
    if !found {
        return Err(Error::NotFound(format!("profile {profile_id}")));
    }
    Ok(())
}

/// Whether this database holds the withdrawal table. A backup check builds each profile's state on the
/// restored dump before any migration runs, so a dump from before migration 0302 has no such table; in
/// it nothing is withdrawn. Pass the answer to [`not_withdrawn_sql`] and [`withdrawn_sql`].
pub async fn on_file(conn: &mut PgConnection) -> Result<bool> {
    Ok(
        sqlx::query_scalar("select to_regclass('genome_finding_withdrawal') is not null")
            .fetch_one(conn)
            .await?,
    )
}

/// SQL that is true when the finding row `alias` is not withdrawn at the instant `param` (a bind such
/// as `$2`; null reads now). A withdrawal counts from its `withdrawn_at` until its `restored_at`.
/// `on_file` is [`on_file`]: without the table every row is not withdrawn.
pub fn not_withdrawn_sql(alias: &str, param: &str, on_file: bool) -> String {
    if !on_file {
        return "true".into();
    }
    format!("not {}", withdrawn_sql(alias, param, on_file))
}

/// A transaction for the questions with the rules of this file, inside the one of the caller if there is one. PostgreSQL
/// adds the cost of every part of the rules for every change, though it reads few of them, and above a limit it compiles
/// the question (JIT) each time. In the measured case that took up to 5.4 s, and the answer itself milliseconds (#707).
/// [`jit_as_before`] ends it. Dropped without that, as after an error, it is rolled back, and JIT is as before too. A
/// caller that is cancelled in between must give up its own transaction as well.
pub async fn without_jit(conn: &mut PgConnection) -> Result<sqlx::Transaction<'_, sqlx::Postgres>> {
    let mut tx = conn.begin().await?;
    sqlx::raw_sql("savepoint jit_off; set local jit = off")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// After the answers of [`without_jit`]: JIT is as before, for the caller and for the next user of the connection. The
/// savepoint goes too: rolled back alone it would stay open, and each question of a long comparison would nest one deeper.
pub async fn jit_as_before(mut tx: sqlx::Transaction<'_, sqlx::Postgres>) -> Result<()> {
    sqlx::query("rollback to savepoint jit_off").execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

/// SQL that is true when the finding row `alias` is withdrawn at the instant `param`. `on_file` is
/// [`on_file`]: without the table no row is withdrawn.
pub fn withdrawn_sql(alias: &str, param: &str, on_file: bool) -> String {
    if !on_file {
        return "false".into();
    }
    format!(
        "exists (select 1 from genome_finding_withdrawal w where w.profile_id = {alias}.profile_id \
         and w.fact_id = {alias}.fact_id and {})",
        in_force_sql(param)
    )
}

/// The withdrawal `w` holds at the instant `param` (null: now).
fn in_force_sql(param: &str) -> String {
    format!(
        "w.withdrawn_at <= coalesce(cast({param} as timestamptz), now()) \
         and (w.restored_at is null or w.restored_at > coalesce(cast({param} as timestamptz), now()))"
    )
}

/// The variant of the ClinVar event `event`: its own place, or, without one, those the stored rows of its record have.
fn known_sites_sql(event: &str) -> String {
    format!(
        "select * from ( \
         select true as own, {event}.chrom, {event}.pos, {event}.ref_allele, {event}.alt_allele \
         where {event}.pos is not null \
         union all \
         select false, chrom, pos, ref_allele, alt_allele from clinvar_carried \
         where {event}.pos is null and dataset_id = {event}.dataset_id and variation_id = {event}.variation_id \
         union all \
         select false, chrom, pos, ref_allele, alt_allele from clinvar_withdrawn_baseline \
         where {event}.pos is null and dataset_id = {event}.dataset_id and variation_id = {event}.variation_id) k \
         where chrom is not null and pos is not null and ref_allele is not null and alt_allele is not null"
    )
}

/// Joins and condition that are true when the variant `v` of a finding is the variant `ks` of [`known_sites_sql`],
/// as the comparison's trim_alleles has it.
fn same_variant_sql() -> (String, String) {
    (
        "cross join lateral (select \
           upper(btrim(coalesce(v ->> 'ref', ''))) as vr, \
           upper(btrim(coalesce(v ->> 'alt', ''))) as va, \
           upper(btrim(ks.ref_allele)) as kr, \
           upper(btrim(ks.alt_allele)) as ka) raw_a \
         cross join lateral (select \
           (select max(n) from generate_series(0, greatest(0, least(length(raw_a.vr), length(raw_a.va)) - 1)) as n \
            where right(raw_a.vr, n) = right(raw_a.va, n)) as vk, \
           (select max(n) from generate_series(0, greatest(0, least(length(raw_a.kr), length(raw_a.ka)) - 1)) as n \
            where right(raw_a.kr, n) = right(raw_a.ka, n)) as kk) trim_k"
            .into(),
        format!(
            "{v_chrom} = {ks_chrom} \
             and coalesce(v ->> 'pos', '') ~ '^[0-9]+$' and (v ->> 'pos')::bigint = ks.pos \
             and left(raw_a.vr, length(raw_a.vr) - trim_k.vk) = left(raw_a.kr, length(raw_a.kr) - trim_k.kk) \
             and left(raw_a.va, length(raw_a.va) - trim_k.vk) = left(raw_a.ka, length(raw_a.ka) - trim_k.kk)",
            v_chrom = norm_chrom_sql("coalesce(v ->> 'chrom', '')"),
            ks_chrom = norm_chrom_sql("ks.chrom"),
        ),
    )
}

/// SQL that is true when a finding that the minor rule lets show supports the ClinVar event `event`: the event is
/// told of that finding, or the finding cites its record or its variant. The gene alone does not say which variant it
/// is, so it does not count. Nothing here depends on a finding that is kept back.
///
/// The place counts only if the comparison that made the event stored it. An app from before migration 1929 stored none
/// that is sure: a later release can have the record at another variant. Such an event needs its finding or its record.
///
/// A minor can have thousands of events of the raw calls alone, so the findings are looked up by what they cite
/// (`genome_finding_variants`). `offset 0` keeps that index in use on tables without statistics, and the
/// counts keep it in use on tables with them: after `exists` the planner reads every finding, as if a match came
/// early.
///
/// A finding counts too if it supported the event until its file was retracted. This is for what stays on
/// file: a closed alert, and a line where a reader lists the changes of a retracted file. A finding that was withdrawn
/// or retracted for another reason does not count. No open alert and no new one rests on it. `param`: the instant at
/// which a withdrawal counts (null: now).
pub fn supported_until_retracted_sql(event: &str, param: &str) -> String {
    let with_its_file = format!(
        "(gs.status in ('current', 'superseded') or (gs.status = 'retracted' \
         and starts_with(gs.status_reason, '{}') and {}))",
        ownhealth_core::documents::RETRACTED_WITH_DOCUMENT,
        not_withdrawn_sql("gs", param, true)
    );
    support_sql(event, &with_its_file)
}

/// [`supported_until_retracted_sql`] by the findings for which `counts` is true. `gs` names the finding there.
fn support_sql(event: &str, counts: &str) -> String {
    let shows = format!(
        "gs.dataset_id = {event}.dataset_id and gs.profile_id = {event}.profile_id \
         and {counts} and not (gs.sensitive or gs.adult_onset or gs.carrier)"
    );
    let citing = |key: &str, value: &str| {
        format!(
            "(select g.dataset_id, g.profile_id, g.fact_id, g.status, g.status_reason, g.sensitive, g.adult_onset, g.carrier, g.fact \
             from genome_finding g \
             where g.fact -> 'variants' @> jsonb_build_array(jsonb_build_object('{key}', {value})) offset 0) gs"
        )
    };
    let (alleles, same) = same_variant_sql();
    let own_place = format!(
        "select {event}.chrom, {event}.pos, {event}.ref_allele, {event}.alt_allele where {event}.pos is not null \
         and exists (select 1 from genome_event_reader gd where gd.event_id = {event}.id)"
    );
    format!(
        "(exists (select 1 from genome_finding gs \
         where gs.fact_id = coalesce({event}.fact_id, {event}.old ->> 'fact_id') \
         and {shows}) \
         or 0 < (select count(*) from {by_record} where {shows}) \
         or 0 < (select count(*) from ({own_place}) ks cross join lateral {by_place} \
         cross join lateral (select v from jsonb_array_elements(case when jsonb_typeof(gs.fact -> 'variants') = 'array' \
         then gs.fact -> 'variants' else '[]'::jsonb end) v where v ->> 'pos' = ks.pos::text \
         and v ->> 'clinvar_variation_id' is null and v -> 'genotype' ->> 'call_state' = 'alt' offset 0) v {alleles} \
         where {shows} and {same}))",
        by_record = citing("clinvar_variation_id", &format!("{event}.variation_id")),
        by_place = citing("pos", "ks.pos"),
    )
}

/// SQL that is true when the ClinVar event `event` (a `genome_event` alias) rests on a finding the person
/// withdrew at the instant `param` (null: now). An event the comparison tied to a finding (its `fact_id`,
/// or `old.fact_id` for an event from before migration 1897) rests on that finding alone: a withdrawn
/// sibling that cites the same ClinVar record does not take it away. An event tied to no finding rests on
/// the dataset's findings that cite its ClinVar variation, and only while every one of them is withdrawn,
/// as the comparison holds back a record only withdrawn findings name. Such an event leaves every reader,
/// REST and MCP, as the finding left every other read, and comes back with a restore.
///
/// An event has the flags of its finding. So an event that the minor rule lets show is not one of a finding that the
/// rule keeps back, and such a finding does not keep it in the list. For a guardian (`minor`) its withdrawal does not
/// take the event away either. For the person of age it does.
///
/// A finding without a VariationID cites the event by site and alleles. Without a stored site (an event from
/// before migration 1902 that no comparison has filled) the gene decides, but only in a dataset without a
/// calls VCF: there every compared record is a finding's own variant. With a calls VCF the record may be
/// any other call in the gene, so the event stays (#514). What a reader may see of it is the reader's gate,
/// not this filter.
pub fn withdrawn_event_sql(event: &str, param: &str, on_file: bool, minor: bool) -> String {
    if !on_file {
        return "false".into();
    }
    let fact = format!("coalesce({event}.fact_id, {event}.old ->> 'fact_id')");
    // Without a calls VCF a stored row is there because of the findings at its site: an event that shows takes
    // its site only from a row of a finding that shows. The alleles of a stored row are trimmed already, so those of
    // a finding are the same with one common end.
    // Asked last and only of a row that decides something, because it reads every finding of the dataset.
    let own_row = format!(
        "(ks.own or {event}.sensitive or {event}.adult_onset or {event}.carrier \
         or exists (select 1 from genome_dataset gd where gd.id = {event}.dataset_id and gd.vcf_blob is not null) \
         or coalesce((select bool_or(not (gb.sensitive or gb.adult_onset or gb.carrier)) from genome_finding gb \
         cross join lateral jsonb_array_elements(case when jsonb_typeof(gb.fact -> 'variants') = 'array' \
         then gb.fact -> 'variants' else '[]'::jsonb end) bv \
         cross join lateral (select upper(btrim(coalesce(bv ->> 'ref', ''))) as r, \
         upper(btrim(coalesce(bv ->> 'alt', ''))) as a) b \
         where gb.dataset_id = {event}.dataset_id and gb.status in ('current', 'superseded') \
         and bv ->> 'pos' = ks.pos::text and bv -> 'genotype' ->> 'call_state' = 'alt' \
         and starts_with(b.r, ks.ref_allele) and starts_with(b.a, ks.alt_allele) \
         and substr(b.r, length(ks.ref_allele) + 1) = substr(b.a, length(ks.alt_allele) + 1) \
         and {chrom} = {ks_chrom}), true))",
        chrom = norm_chrom_sql("coalesce(bv ->> 'chrom', '')"),
        ks_chrom = norm_chrom_sql("ks.chrom"),
    );
    let (alleles, same) = same_variant_sql();
    let site_match =
        format!("exists (select 1 from known ks {alleles} where case when {same} then {own_row} else false end)");
    let cites = |f: &str| {
        // When a site for the event is known (its own, or, without one, its variation_id's in this dataset's
        // clinvar_carried or clinvar_withdrawn_baseline), require a verified site-and-allele match
        // using the comparison's trim_alleles normalisation, never gene alone. The gene decides only
        // when no site is known and no calls VCF could hold another variant of the gene.
        format!(
            "exists (select 1 from jsonb_array_elements(case when jsonb_typeof({f}.fact -> 'variants') = 'array' \
             then {f}.fact -> 'variants' else '[]'::jsonb end) v where \
             v ->> 'clinvar_variation_id' = {event}.variation_id::text \
             or (v ->> 'clinvar_variation_id' is null \
             and coalesce(v -> 'genotype' ->> 'call_state', '') = 'alt' \
             and ({site_match} \
             or case when {event}.gene is not null and upper(coalesce({f}.gene, '')) = upper({event}.gene) \
             then not exists (select 1 from genome_dataset gd where gd.id = {event}.dataset_id \
             and gd.vcf_blob is not null) \
             and not exists (select 1 from known ks where {own_row}) else false end)))"
        )
    };
    // The variants are read once for each event, whatever the number of findings. `offset 0` keeps the order: the few
    // withdrawals first, then their findings by index, also on tables without statistics.
    format!(
        "case when {fact} is not null then exists (select 1 from genome_finding gw \
         where gw.dataset_id = {event}.dataset_id and gw.profile_id = {event}.profile_id and gw.fact_id = {fact} \
         and {gw_out}) \
         else (with known as materialized ({known_sites}) \
         select exists (select 1 from (select w.fact_id from genome_finding_withdrawal w \
         where w.profile_id = {event}.profile_id and {in_force} offset 0) w \
         cross join lateral (select g.gene, g.fact, g.sensitive or g.adult_onset or g.carrier as kept_back \
         from genome_finding g where g.profile_id = {event}.profile_id \
         and g.fact_id = w.fact_id and g.dataset_id = {event}.dataset_id offset 0) gw \
         where (not {minor} or {event}.sensitive or {event}.adult_onset or {event}.carrier or not gw.kept_back) \
         and {gw_cites}) \
         and not exists (select 1 from genome_finding gn where gn.dataset_id = {event}.dataset_id \
         and gn.profile_id = {event}.profile_id and gn.status in ('current', 'superseded') and {gn_cites} \
         and ({event}.sensitive or {event}.adult_onset or {event}.carrier \
         or not (gn.sensitive or gn.adult_onset or gn.carrier)) \
         and not {gn_out})) end",
        gw_out = withdrawn_sql("gw", param, on_file),
        in_force = in_force_sql(param),
        known_sites = known_sites_sql(event),
        gn_out = withdrawn_sql("gn", param, on_file),
        gw_cites = cites("gw"),
        gn_cites = cites("gn"),
    )
}

/// Whether a withdrawal of the profile began or ended after `at`. A paged read pinned at `at` then no
/// longer holds the findings the person allows now: its next page is refused rather than resumed.
/// `at` must be pinned before every withdrawal writer in flight (see [`WRITE_LOCK_CLASSID`]); then a
/// change that commits after the read always stamps later than `at`.
pub async fn changed_since(conn: &mut PgConnection, profile_id: Uuid, at: DateTime<Utc>) -> Result<bool> {
    if !on_file(&mut *conn).await? {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "select exists (select 1 from genome_finding_withdrawal where profile_id = $1 \
         and (withdrawn_at > $2 or restored_at > $2))",
    )
    .bind(profile_id)
    .bind(at)
    .fetch_one(conn)
    .await?)
}

/// The reason as stored: trimmed, 1 to [`REASON_MAX`] characters, no control characters other than a
/// line break or a tab.
pub fn clean_reason(raw: &str) -> Result<String> {
    let reason = raw.trim();
    if reason.is_empty() {
        return Err(Error::Invalid("reason: say why the finding is wrong".into()));
    }
    if reason.chars().count() > REASON_MAX {
        return Err(Error::Invalid(format!("reason: at most {REASON_MAX} characters")));
    }
    if reason.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return Err(Error::Invalid("reason: control characters are not allowed".into()));
    }
    Ok(reason.to_string())
}

fn check_fact_id(fact_id: &str) -> Result<()> {
    let ok = fact_id.len() == 18
        && fact_id.starts_with("f_")
        && fact_id[2..]
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if ok {
        Ok(())
    } else {
        Err(Error::NotFound(format!(
            "{fact_id}: not a genome finding of this profile"
        )))
    }
}

/// Withdraw the profile's finding `fact_id` with `reason`. The finding must be on file now and not
/// withdrawn already (409, also when a concurrent withdrawal wins). Returns the withdrawal with its id,
/// which a restore names.
pub async fn withdraw(
    conn: &mut PgConnection,
    profile_id: Uuid,
    fact_id: &str,
    reason: &str,
    actor: Option<Uuid>,
) -> Result<Value> {
    check_fact_id(fact_id)?;
    let reason = clean_reason(reason)?;
    let mut tx = conn.begin().await?;
    lock_person(&mut tx, profile_id).await?;
    let rows = visible_rows(&mut tx, profile_id, None).await?;
    if !rows.iter().any(|r| r.fact_id == fact_id) {
        let open: Option<i32> = sqlx::query_scalar(
            "select 1 from genome_finding_withdrawal where profile_id = $1 and fact_id = $2 and restored_at is null",
        )
        .bind(profile_id)
        .bind(fact_id)
        .fetch_optional(&mut *tx)
        .await?;
        return Err(match open {
            Some(_) => Error::Lifecycle(format!("{fact_id}: this finding is already withdrawn")),
            None => Error::NotFound(format!("{fact_id}: not a genome finding of this profile")),
        });
    }
    // The stamp is taken under the writer lock and at the statement's own instant, never the
    // transaction's start, so a paged read pinned before this writer sees it as a later change.
    claim_write(&mut tx, profile_id).await?;
    let (id, at): (Uuid, DateTime<Utc>) = sqlx::query_as(
        "insert into genome_finding_withdrawal (profile_id, fact_id, reason, withdrawn_by, withdrawn_at) \
         values ($1, $2, $3, $4, clock_timestamp()) returning id, withdrawn_at",
    )
    .bind(profile_id)
    .bind(fact_id)
    .bind(&reason)
    .bind(actor)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| {
        // Two withdrawals raced past the check above; the open-withdrawal index kept the first.
        let raced = matches!(&e, sqlx::Error::Database(d) if d.code().as_deref() == Some("23505"));
        if raced {
            Error::Lifecycle(format!("{fact_id}: this finding is already withdrawn"))
        } else {
            e.into()
        }
    })?;
    // a finding shown to a child's guardians because of this one no longer is
    crate::ingest::apply_to_stored(&mut tx, Some(profile_id), None).await?;
    crate::clinvar::settle_alerts(&mut tx, profile_id).await?;
    tx.commit().await?;
    Ok(json!({"fact_id": fact_id, "withdrawal_id": id, "reason": reason, "withdrawn_at": at.to_rfc3339()}))
}

/// The withdrawal this transaction restores, for the guard of migration 1904.
async fn name_restored(conn: &mut PgConnection, withdrawal: &str) -> Result<()> {
    sqlx::query("select set_config('ownhealth.genome_restored', $1, true)")
        .bind(withdrawal)
        .execute(conn)
        .await?;
    Ok(())
}

/// Restore the profile's withdrawn finding `fact_id`: it shows again everywhere. `withdrawal_id` names
/// the withdrawal the person reviewed; when it is no longer the open one (restored meanwhile, perhaps
/// withdrawn again with another reason) nothing changes and the answer is 409, so a restore never ends a
/// withdrawal nobody reviewed. 404 when the finding is not withdrawn now.
pub async fn restore(
    conn: &mut PgConnection,
    profile_id: Uuid,
    fact_id: &str,
    withdrawal_id: Uuid,
    actor: Option<Uuid>,
) -> Result<Value> {
    check_fact_id(fact_id)?;
    let mut tx = conn.begin().await?;
    lock_person(&mut tx, profile_id).await?;
    // stamped as a withdrawal is: under the writer lock, at the statement's own instant
    claim_write(&mut tx, profile_id).await?;
    let at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "update genome_finding_withdrawal set restored_at = greatest(clock_timestamp(), withdrawn_at), \
         restored_by = $4 where id = $3 and profile_id = $1 and fact_id = $2 and restored_at is null \
         returning restored_at",
    )
    .bind(profile_id)
    .bind(fact_id)
    .bind(withdrawal_id)
    .bind(actor)
    .fetch_optional(&mut *tx)
    .await?;
    if at.is_some() {
        // a finding its withdrawal withheld from a child's guardians shows again, if the rule allows it now
        // the lifecycle guard lets a carrier flag fall only while this names the restored withdrawal
        name_restored(&mut tx, &withdrawal_id.to_string()).await?;
        crate::ingest::apply_to_stored(&mut tx, Some(profile_id), Some(fact_id)).await?;
        name_restored(&mut tx, "").await?;
        crate::clinvar::settle_alerts(&mut tx, profile_id).await?;
    }
    tx.commit().await?;
    if let Some(at) = at {
        return Ok(json!({"fact_id": fact_id, "withdrawal_id": withdrawal_id, "restored_at": at.to_rfc3339()}));
    }
    let open: Option<i32> = sqlx::query_scalar(
        "select 1 from genome_finding_withdrawal where profile_id = $1 and fact_id = $2 and restored_at is null",
    )
    .bind(profile_id)
    .bind(fact_id)
    .fetch_optional(&mut *conn)
    .await?;
    Err(match open {
        Some(_) => Error::Lifecycle(format!(
            "{fact_id}: this finding was withdrawn again since you looked; reload to see why"
        )),
        None => Error::NotFound(format!("{fact_id}: this finding is not withdrawn")),
    })
}

/// One withdrawn finding as the page lists it: what it said and why it was withdrawn. Its result and
/// PRS status are those of [`finding_out`], so a PRS outside its validated coverage stays refused here too.
fn listed(r: &FindingRow, id: Uuid, reason: &str, at: &DateTime<Utc>) -> Value {
    let out = finding_out(r);
    let told = |k: &str| out.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "withdrawal_id": id,
        "prs": told("prs"),
        "fact_id": r.fact_id,
        "category": r.category,
        "gene": r.gene,
        "rsid": r.rsid,
        "hgvs": r.hgvs,
        "diplotype": told("diplotype"),
        "phenotype": told("phenotype"),
        "zygosity": r.zygosity,
        "call_state": r.call_state,
        "condition": told("condition"),
        "value": told("value"),
        "evidence": r.evidence,
        "confidence": r.confidence,
        "src": r.src_id,
        "reason": reason,
        "withdrawn_at": at.to_rfc3339(),
    })
}

/// The row that speaks for each finding, as on the page. For a `minor` the withheld rows are left out before the
/// effective source is chosen, so a hidden copy of a finding changes nothing.
fn effective(mut rows: Vec<FindingRow>, minor: bool, withheld: impl Fn(&FindingRow) -> bool) -> Vec<FindingRow> {
    if minor {
        rows.retain(|r| !withheld(r));
    }
    dedupe(rows)
}

/// The findings with a withdrawal, in force or restored, that this reader sees: by the choice [`list_withdrawn`]
/// makes. The ZIP export holds the withdrawals of these.
pub async fn shown_facts(
    conn: &mut PgConnection,
    profile_id: Uuid,
    minor: bool,
    withheld: impl Fn(&FindingRow) -> bool,
) -> Result<HashSet<String>> {
    let rows = rows_ever_withdrawn(conn, profile_id).await?;
    let shown = effective(rows, minor, &withheld).into_iter().filter(|r| !withheld(r));
    Ok(shown.map(|r| r.fact_id).collect())
}

/// The profile's findings withdrawn now, newest withdrawal first, each once. Rows the gate withholds
/// (`withheld`: sensitive or the minor rule) are counted, not listed. [`effective`] picks the row of each.
pub async fn list_withdrawn(
    conn: &mut PgConnection,
    profile_id: Uuid,
    minor: bool,
    withheld: impl Fn(&FindingRow) -> bool,
) -> Result<(Vec<Value>, usize)> {
    let reasons: Vec<(Uuid, String, String, DateTime<Utc>)> = sqlx::query_as(
        "select id, fact_id, reason, withdrawn_at from genome_finding_withdrawal \
         where profile_id = $1 and restored_at is null order by withdrawn_at desc, fact_id",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    let rows = effective(rows_withdrawn(&mut *conn, profile_id).await?, minor, &withheld);
    let mut out = Vec::new();
    let mut hidden = 0;
    for (id, fact_id, reason, at) in &reasons {
        // The effective source of the finding speaks for it, as on the page.
        let Some(row) = rows.iter().find(|r| &r.fact_id == fact_id) else {
            continue;
        };
        if withheld(row) {
            hidden += 1;
        } else {
            out.push(listed(row, *id, reason, at));
        }
    }
    Ok((out, hidden))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_is_said_and_short() {
        assert_eq!(
            clean_reason("  a lab artefact, Sanger negative \n").ok().as_deref(),
            Some("a lab artefact, Sanger negative")
        );
        assert!(clean_reason("   ").is_err());
        assert!(clean_reason(&"x".repeat(REASON_MAX + 1)).is_err());
        assert!(clean_reason(&"x".repeat(REASON_MAX)).is_ok());
        assert!(clean_reason("bad\u{0007}bell").is_err());
        assert!(clean_reason("two\nlines\tand a tab").is_ok());
    }

    #[test]
    fn a_fact_id_has_its_shape() {
        assert!(check_fact_id("f_0123456789abcdef").is_ok());
        for bad in [
            "f_0123456789ABCDEF",
            "f_0123",
            "g_0123456789abcdef",
            "f_0123456789abcdeg",
            "f_0123456789abcdef0",
        ] {
            assert!(check_fact_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_sql_reads_the_withdrawal_at_the_instant_asked() {
        let sql = not_withdrawn_sql("f", "$2", true);
        assert!(sql.starts_with("not exists"));
        assert!(sql.contains("w.fact_id = f.fact_id"));
        assert!(sql.contains("coalesce(cast($2 as timestamptz), now())"));
        // A dump from before the table: nothing is withdrawn, and the table is not named.
        assert_eq!(not_withdrawn_sql("f", "$2", false), "true");
        assert_eq!(withdrawn_sql("f", "$2", false), "false");
    }
}
