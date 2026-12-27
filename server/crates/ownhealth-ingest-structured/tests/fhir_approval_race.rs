//! A result that a person corrects or withdraws while another person approves the same result from a
//! reviewed file. Each side has its own connection, and the one that holds the stored result commits only
//! when the database says that the other waits for it.

mod common;

use std::time::Duration;

use common::{
    Env, R, backend, correct_lab, family, held_labs, import_labs, import_labs_for, lab_patient, lab_result, live_labs,
    withdraw_lab,
};
use ownhealth_core::Error;
use ownhealth_core::demo::Family;
use ownhealth_core::lock_set::MAX_LOCK_ATTEMPTS;
use ownhealth_core::review;
use ownhealth_core::review_locks::SOURCE_CHANGED;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

const A1C: &str = "Hemoglobin A1c";

type Tx = Transaction<'static, Postgres>;

fn a1c(value: f64) -> Value {
    lab_result("synthetic-a1c", "4548-4", A1C, value, "%")
}

/// Answer once backend `waiter` waits for a lock that backend `holder` has. An error after 30 s.
async fn waits_for(pool: &PgPool, waiter: i32, holder: i32) -> R {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let waits: bool = sqlx::query_scalar("select $1 = any(pg_blocking_pids($2))")
                .bind(holder)
                .bind(waiter)
                .fetch_one(pool)
                .await?;
            if waits {
                return anyhow::Ok(());
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the second change never waited for the first"))?
}

/// Commit `holding` once backend `waiter` waits for it.
async fn commit_when_awaited(pool: &PgPool, mut holding: Tx, waiter: i32) -> R {
    let holder = backend(&mut holding).await?;
    waits_for(pool, waiter, holder).await?;
    Ok(holding.commit().await?)
}

/// A profile with one stored result and the same result of a later, reviewed file, which waits for a yes.
struct Case {
    env: Env,
    fam: Family,
    stored: Uuid,
    item: Uuid,
}

impl Case {
    async fn new(sent: Value, again: Value) -> anyhow::Result<Case> {
        let env = Env::new().await?;
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        import_labs(&mut tx, &env, &fam, "first", &[sent], false).await?;
        let live = live_labs(&mut tx, &fam, A1C).await?;
        anyhow::ensure!(live.len() == 1, "{live:?}");
        let (doc, _) = import_labs(&mut tx, &env, &fam, "again", &[again], true).await?;
        let held = held_labs(&mut tx, doc).await?;
        anyhow::ensure!(held.len() == 1, "{held:?}");
        tx.commit().await?;
        Ok(Case {
            env,
            fam,
            stored: live[0].0,
            item: held[0].0,
        })
    }

    async fn approve(&self, tx: &mut Tx) -> ownhealth_core::Result<Vec<Uuid>> {
        review::accept(tx, self.item, self.fam.user("alex"), None).await
    }

    /// Approve the item while `holding`, an open change of the stored result, commits.
    async fn approve_during(&self, holding: Tx) -> anyhow::Result<Vec<Uuid>> {
        let mut approving = self.env.tx().await?;
        let waiter = backend(&mut approving).await?;
        let (approved, awaited) = tokio::join!(
            self.approve(&mut approving),
            commit_when_awaited(&self.env.db.pool, holding, waiter)
        );
        awaited?;
        let approved = approved?;
        approving.commit().await?;
        Ok(approved)
    }

    /// Correct result `id` on a connection of its own, not committed yet.
    async fn correct(&self, id: Uuid, value: &str) -> anyhow::Result<Correction> {
        let mut tx = self.env.tx().await?;
        let backend = backend(&mut tx).await?;
        let id = correct_lab(&mut tx, &self.fam, id, value).await?;
        Ok(Correction { tx, backend, id })
    }

    /// The results a person sees, with their values.
    async fn live(&self) -> anyhow::Result<Vec<(Uuid, String)>> {
        live_labs(&mut *self.env.tx().await?, &self.fam, A1C).await
    }

    /// The status of result `id` and the result it replaced.
    async fn version(&self, id: Uuid) -> anyhow::Result<(String, Option<Uuid>)> {
        Ok(
            sqlx::query_as("select status, supersedes from observation where id = $1")
                .bind(id)
                .fetch_one(&self.env.db.pool)
                .await?,
        )
    }
}

/// A person who saved nothing because the result had changed.
#[track_caller]
fn assert_changed(refused: &anyhow::Error) {
    assert!(
        matches!(refused.downcast_ref::<Error>(), Some(Error::Lifecycle(_))),
        "{refused:?}"
    );
}

// --------------------------------------------------- the approval waits for the other change ----

#[tokio::test]
async fn a_result_approved_during_its_correction_is_not_stored_beside_it() -> R {
    let case = Case::new(a1c(5.9), a1c(5.9)).await?;
    let mut correcting = case.env.tx().await?;
    let corrected = correct_lab(&mut correcting, &case.fam, case.stored, "5.7").await?;
    let approved = case.approve_during(correcting).await?;
    assert_eq!(case.live().await?, [(corrected, "5.7".to_string())]);
    assert!(approved.is_empty(), "{approved:?}");
    Ok(())
}

#[tokio::test]
async fn an_update_approved_during_a_correction_replaces_the_correction() -> R {
    let case = Case::new(a1c(5.9), a1c(6.1)).await?;
    let mut correcting = case.env.tx().await?;
    let corrected = correct_lab(&mut correcting, &case.fam, case.stored, "5.7").await?;
    let approved = case.approve_during(correcting).await?;
    assert_eq!(case.live().await?, [(approved[0], "6.1".to_string())]);
    assert_eq!(
        case.version(approved[0]).await?,
        ("current".to_string(), Some(corrected))
    );
    Ok(())
}

#[tokio::test]
async fn a_sensitive_result_approved_during_its_correction_is_stored_once() -> R {
    let labelled = |value: f64| {
        let mut result = a1c(value);
        result["meta"] =
            json!({"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "PSY"}]});
        result
    };
    let case = Case::new(labelled(5.9), labelled(6.1)).await?;
    let mut correcting = case.env.tx().await?;
    let corrected = correct_lab(&mut correcting, &case.fam, case.stored, "5.7").await?;
    let approved = case.approve_during(correcting).await?;
    assert_eq!(case.live().await?, [(approved[0], "6.1".to_string())]);
    assert_eq!(
        case.version(approved[0]).await?,
        ("current".to_string(), Some(corrected))
    );
    let labels: Vec<String> = sqlx::query_scalar("select unnest(sensitivity) from observation where id = $1")
        .bind(approved[0])
        .fetch_all(&case.env.db.pool)
        .await?;
    assert!(!labels.is_empty(), "the result was not a sensitive one");
    Ok(())
}

/// The person approves the row after the result was withdrawn, so the result comes back, once.
#[tokio::test]
async fn a_result_approved_during_its_withdrawal_comes_back_once() -> R {
    let case = Case::new(a1c(5.9), a1c(5.9)).await?;
    let mut withdrawing = case.env.tx().await?;
    withdraw_lab(&mut withdrawing, case.stored).await?;
    let approved = case.approve_during(withdrawing).await?;
    assert_eq!(case.live().await?, [(approved[0], "5.9".to_string())]);
    assert_eq!(case.version(case.stored).await?.0, "retracted");
    Ok(())
}

// --------------------------------------------------- the other change waits for the approval ----

#[tokio::test]
async fn a_correction_of_a_result_that_an_approval_replaced_is_refused() -> R {
    let case = Case::new(a1c(5.9), a1c(6.1)).await?;
    let mut approving = case.env.tx().await?;
    let approved = case.approve(&mut approving).await?;
    let mut correcting = case.env.tx().await?;
    let waiter = backend(&mut correcting).await?;
    let (corrected, awaited) = tokio::join!(
        correct_lab(&mut correcting, &case.fam, case.stored, "5.7"),
        commit_when_awaited(&case.env.db.pool, approving, waiter)
    );
    awaited?;
    assert_changed(&corrected.expect_err("two results replaced one"));
    correcting.rollback().await?;
    assert_eq!(case.live().await?, [(approved[0], "6.1".to_string())]);
    Ok(())
}

/// Approving a result that is stored already stores nothing, so the correction that waited for it stands.
#[tokio::test]
async fn a_correction_after_an_approval_of_the_same_result_stands() -> R {
    let case = Case::new(a1c(5.9), a1c(5.9)).await?;
    let mut approving = case.env.tx().await?;
    assert!(case.approve(&mut approving).await?.is_empty());
    let mut correcting = case.env.tx().await?;
    let waiter = backend(&mut correcting).await?;
    let (corrected, awaited) = tokio::join!(
        correct_lab(&mut correcting, &case.fam, case.stored, "5.7"),
        commit_when_awaited(&case.env.db.pool, approving, waiter)
    );
    awaited?;
    let corrected = corrected?;
    correcting.commit().await?;
    assert_eq!(case.live().await?, [(corrected, "5.7".to_string())]);
    Ok(())
}

#[tokio::test]
async fn a_withdrawal_of_a_result_that_an_approval_replaced_is_refused() -> R {
    let case = Case::new(a1c(5.9), a1c(6.1)).await?;
    let mut approving = case.env.tx().await?;
    let approved = case.approve(&mut approving).await?;
    let mut withdrawing = case.env.tx().await?;
    let waiter = backend(&mut withdrawing).await?;
    let (withdrawn, awaited) = tokio::join!(
        withdraw_lab(&mut withdrawing, case.stored),
        commit_when_awaited(&case.env.db.pool, approving, waiter)
    );
    awaited?;
    assert_changed(&withdrawn.expect_err("a replaced result was withdrawn"));
    withdrawing.rollback().await?;
    assert_eq!(case.live().await?, [(approved[0], "6.1".to_string())]);
    Ok(())
}

// ------------------------------------------------------- results that change more than once ----

/// An open correction of a result: its transaction, its backend and the new version.
struct Correction {
    tx: Tx,
    backend: i32,
    id: Uuid,
}

/// What an approval of an update answers while its result is corrected `times` times (2 or 3), each time
/// between two reads of the approval. Another laboratory's result with the same name makes the room for
/// that: while the approval waits for the one, the other is corrected. The approval reads the result
/// stored last first, which is why `ours` is stored after `theirs`.
async fn approve_while_corrected(case: &Case, times: usize) -> anyhow::Result<(ownhealth_core::Result<Uuid>, Uuid)> {
    let pool = &case.env.db.pool;
    let theirs: Uuid = sqlx::query_scalar(
        "select id from observation where profile_id = $1 and status = 'current' and printed_value = '7.5'",
    )
    .bind(case.fam.profile("alex"))
    .fetch_one(pool)
    .await?;
    let mut approving = case.env.tx().await?;
    let waiter = backend(&mut approving).await?;
    let their_first = case.correct(theirs, "7.6").await?;
    let our_first = case.correct(case.stored, "5.1").await?;
    let changes = async {
        // the first read finds both results corrected
        waits_for(pool, waiter, our_first.backend).await?;
        our_first.tx.commit().await?;
        waits_for(pool, waiter, their_first.backend).await?;
        let our_second = case.correct(our_first.id, "5.2").await?;
        their_first.tx.commit().await?;
        // and so does the second one
        waits_for(pool, waiter, our_second.backend).await?;
        let their_second = case.correct(their_first.id, "7.7").await?;
        our_second.tx.commit().await?;
        waits_for(pool, waiter, their_second.backend).await?;
        if times == 2 {
            their_second.tx.commit().await?;
            return anyhow::Ok(our_second.id);
        }
        let our_third = case.correct(our_second.id, "5.3").await?;
        their_second.tx.commit().await?;
        waits_for(pool, waiter, our_third.backend).await?;
        our_third.tx.commit().await?;
        Ok(our_third.id)
    };
    let (approved, last) = tokio::join!(case.approve(&mut approving), changes);
    // an approval that ended early leaves the changes waiting for it, so its answer comes first
    let approved = match approved {
        Ok(ids) => {
            approving.commit().await?;
            let live = case.live().await?;
            assert_eq!(live.len(), 2, "one result of each laboratory: {live:?}");
            Ok(ids[0])
        }
        Err(error) => Err(error),
    };
    Ok((approved, last?))
}

async fn two_laboratories() -> anyhow::Result<Case> {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut theirs = a1c(7.5);
    theirs["effectiveDateTime"] = json!("2026-03-10T09:00:00+01:00");
    let patient = lab_patient("urn:synthetic-other-lab", "1979-05-14");
    import_labs_for(&mut tx, &env, &fam, "other", &patient, &[theirs], false).await?;
    tx.commit().await?;
    let mut tx = env.tx().await?;
    import_labs(&mut tx, &env, &fam, "first", &[a1c(5.9)], false).await?;
    let live = live_labs(&mut tx, &fam, A1C).await?;
    let stored = live.iter().find(|(_, value)| value == "5.9").map(|(id, _)| *id);
    anyhow::ensure!(live.len() == 2, "{live:?}");
    let (doc, _) = import_labs(&mut tx, &env, &fam, "again", &[a1c(6.1)], true).await?;
    let held = held_labs(&mut tx, doc).await?;
    anyhow::ensure!(held.len() == 1, "{held:?}");
    tx.commit().await?;
    Ok(Case {
        env,
        fam,
        stored: stored.ok_or_else(|| anyhow::anyhow!("{live:?}"))?,
        item: held[0].0,
    })
}

/// The second read of the approval waits for a correction too, and misses its result as the first one did.
#[tokio::test]
async fn a_result_corrected_twice_during_its_approval_is_stored_once() -> R {
    let case = two_laboratories().await?;
    let (approved, corrected) = approve_while_corrected(&case, 2).await?;
    let approved = approved?;
    assert_eq!(case.version(approved).await?, ("current".to_string(), Some(corrected)));
    Ok(())
}

/// An approval whose result changes each time it looks stores nothing, and the item waits as before.
#[tokio::test]
async fn an_approval_stops_when_its_result_keeps_changing() -> R {
    assert_eq!(MAX_LOCK_ATTEMPTS, 3, "correct the result once for each attempt");
    let case = two_laboratories().await?;
    let (approved, corrected) = approve_while_corrected(&case, 3).await?;
    assert!(
        matches!(&approved, Err(Error::Lifecycle(why)) if why == SOURCE_CHANGED),
        "{approved:?}"
    );
    let mut live = case.live().await?;
    live.retain(|(_, value)| value != "7.7");
    assert_eq!(live, [(corrected, "5.3".to_string())]);
    let item: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(case.item)
        .fetch_one(&case.env.db.pool)
        .await?;
    assert_eq!(item, "open");
    Ok(())
}
