//! The one way a write path takes the locks of the review lock order: gather the rows it will touch,
//! lock them in the global order, read them again under the locks, and retry with what that read found
//! when it changed. Only then does the path write. Every statement that takes one of these locks lives in
//! this file; `tests/review_lock_guard.rs` in the `ownhealth` crate fails when another file takes one.
//!
//! | Step | Lock |
//! | --- | --- |
//! | 0 | A path's own turn, first on paths that take it: the Orthanc study advisory lock by StudyInstanceUID (`orthanc.rs`), a connector pull's `source.pull` key, an Open Wearables user's key, the ClinVar alerts of a person ([`lock_clinvar_turn`]) |
//! | 1 | Profiles in ascending UUID order, each in the strongest mode needed, then the callers' grants on it |
//! | 2 | Export advisory locks, by profile and kind, then the mail-move advisory locks of released mails, by mail id |
//! | 3 | The shared side of the blob copy lock, then blob advisory locks by profile and hash, then the plain-copy locks by hash, then document rows by id |
//! | 4 | `imaging_import` rows, then `candidate_row` rows, by id |
//! | 5 | Dependent rows by id: `source`, `genome_dataset`, then `imaging_study` |
//! | 6 | Review items by id; a staged transfer after its proposal (`documents::import_transfer`) |
//! | 7 | A held mail's `quarantine_item` row, for its release (`quarantine::lock_held`) |
//! | 8 | Record-writer advisory locks, by profile and record table ([`lock_record_writers`]). That of `observation`: only an import of a printed report, and a change that withdraws one |
//! | 9 | Saved record versions (`observation`, `condition`, `appointment` and the other record tables): an archive batch's citation links (`archive::link_many`), a correction's old version (`lifecycle::lock_current`) |
//!
//! A path never waits for a lock of a lower step while it holds one of a higher step, and within a
//! step it takes rows in key order. The order a path writes in, or answers in, is its own: a bulk
//! approval locks its candidates by id and decides them in queue order, an upload locks its files by
//! hash and files them in request order.
//!
//! [`lock_planned`] runs a [`LockPlan`]. The plan reads, first without locks and then under them,
//! every row the path will touch ([`LockSet`]). When the second read names a row the locks do not
//! cover (a document moved in, a child appeared, a row changed owner), the attempt is rolled back and
//! the next one locks what that read named, as a fresh call would: a lock the path no longer needs
//! (the export key of an owner the document left) is not held while the next attempt waits. After [`MAX_LOCK_ATTEMPTS`] the plan's own error ends the request.
//! A write may touch only rows of the set the plan returned: a row that appears after the second read
//! is not locked, so the path leaves it alone.
//!
//! **One door.** Outside this crate a path takes these locks in one of two ways, and no other:
//!
//! - [`lock_planned`], for a set that spans steps (a profile and then a row, a file lock and then a
//!   row). It hands back only what the plan read under the locks. [`LockSet::acquire`] is private to
//!   this crate, so another crate cannot take such a set without that read.
//! - A one-step helper, which takes locks of one kind and answers what it found: [`lock_profile`],
//!   [`lock_profiles`], [`lock_exports`], [`lock_blob`], [`lock_source`], [`lock_rows`] (rows only,
//!   steps 3 to 7), [`lock_document`], [`lock_study`], [`lock_imaging_upload`] and
//!   [`lock_record_writers`], and the file claims
//!   of `blobs` (`blobs::claim`, `blobs::claim_folders`). A row helper answers [`RowLock`], which a
//!   caller cannot drop unread.
//!
//! **The retry rule.** A plan's output is what it read under its locks, and the path acts only on that
//! output, never on what it read before it waited. Each lock is taken in a mode that conflicts with
//! every write to the fields the path read (a field it reads must stay as read until it commits: `FOR
//! SHARE` or stronger, not `FOR KEY SHARE`, when the path reads more than the key). One exception: a
//! path that reads only a profile's sex at birth and birth date may hold it `FOR KEY SHARE`, because
//! those two are written under `FOR UPDATE` alone (`set_identity` in `ownhealth-auth`). Hand entry does
//! (`prepare_manual_observation`), so it never waits for an import (issue 523). A new writer of either
//! field takes `FOR UPDATE` too, or this exception ends. A row the read did
//! not find, or found already decided, is not the path's to change: it answers "gone" or "already
//! decided" instead.
//!
//! Profile deletion locks the profile exclusively before any dependent rows. Its foreign-key passes can
//! then visit those tables in another order.
//!
//! Every lock lives until its transaction ends, so [`LockSet::acquire`] and [`lock_planned`] refuse a
//! connection outside a transaction: there a row lock would end with its statement, an advisory lock at
//! once, and a plan's attempt would commit its own locks away before the caller writes.
//!
//! In a debug build, [`LockSet::acquire`] also checks the order across calls. It checks each lock before
//! the statement that takes it can wait, the copy lock too, and records each lock it took in a
//! transaction-local setting (`ownhealth.held_locks`, which a rollback to a savepoint undoes
//! together with the locks); the document and imaging-import row locks outside this file go through it
//! too, so every row that closes the order is on record. Then, once the transaction holds a document, an
//! imaging import or a candidate row, it refuses, unless the same lock is held already in at least the
//! mode asked:
//!
//! - any lock of an earlier kind in a plan's set ([`lock_planned`]): a profile, an export key or a file
//!   lock after a document, or a document after a candidate row;
//! - a file lock (blob or copy lock) from any acquisition, a single helper too. Filing a document
//!   (`documents::create_document`) takes its file lock, so a path that files a document it did not plan
//!   while it holds a row (the class of an Apple Health import that filed its ECGs after it locked the
//!   export's row) fails its tests instead of deadlocking once in production.
//!
//! The profile gate lets one such file lock through: a blob lock of a profile the transaction holds
//! `FOR NO KEY UPDATE` or stronger, as every import job holds its document's profile. A file lock waits
//! only for an exclusive one, and the check holds every exclusive file lock to one of two shapes: under
//! its profile row in share mode or stronger, which conflicts with the gate's mode so the two are never
//! held at once; or bare, a cleanup's lock with only the copy lock before it and no lock after it, which
//! never waits while it holds anything another transaction wants. Either way no cycle closes on a file
//! lock behind the gate.
//!
//! Once the transaction claims a file (a blob lock), a profile or grant lock never waits: it is taken
//! with `NOWAIT`, in release builds too. A wait there would close a cycle with a writer that holds the
//! profile row and waits for the claim (an upload that holds its profiles in share mode and asks for the
//! file exclusively). A lock that is free, or that this transaction holds already, is taken at once; one
//! that another transaction holds fails with `lock_not_available` (55P03). The caller's transaction then
//! ends as it does after a deadlock: a job runs again, a route answers 503 with `Retry-After`. The claim
//! sets the transaction-local `ownhealth.claims_file` in the statement that takes it, and the profile
//! statement reads it, so a path that claims nothing runs no extra statement. An export key or a
//! mail-move key after a claim stays refused (a debug build): no path needs one there.
//!
//! After a row, a single helper's profile, grant or export lock is recorded but not refused: the one such lock found
//! after a row, a reviewed FHIR acceptance's grant check after the decision's key-share document lock,
//! meets no path that writes grants and then locks a document. Two acquisitions skip the check, each with
//! its reason at its call: [`try_shared_blob_out_of_order`] for the imaging report filing, and
//! [`own_rows_only`] for the demo seed. Rows of one table that two plans take one after the other are not
//! refused: each plan sorts its own, and a ClinVar diff locks the alerts of the person under its dataset
//! lock. Source, dataset, study and review-item rows do not close the order (see `Rank::closes_the_order`). Step 9 rows are taken outside this file and not recorded: a path that
//! saves a version of a record it locked (a correction) takes the writer lock of its table first, so
//! it never waits for that lock while it holds a row an archive batch waits for. A correction of a result
//! takes the documents its new version names before that row too
//! (`review_locks::lock_correction_documents`): a move of one holds it and waits for the row. An accept
//! that replaces a result takes them with its item (`review_locks::lock_review_item`), and after that only
//! without waiting (`review_locks::hold_replaced_result`, `review_locks::hold_newest_version`). A
//! re-derivation takes those of every result it reads, after their profiles
//! (`review_locks::lock_rederived_documents`).

use std::collections::{BTreeMap, BTreeSet};

use futures::future::BoxFuture;
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::{Error, Result};

/// How many times [`lock_planned`] locks a set before the plan's error ends the request.
pub const MAX_LOCK_ATTEMPTS: usize = 3;

/// A row lock, weakest first: each mode blocks everything the modes before it block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowMode {
    KeyShare,
    Share,
    NoKeyUpdate,
    Update,
}

impl RowMode {
    fn clause(self) -> &'static str {
        match self {
            RowMode::KeyShare => "for key share",
            RowMode::Share => "for share",
            RowMode::NoKeyUpdate => "for no key update",
            RowMode::Update => "for update",
        }
    }
}

/// A blob advisory lock: an upload, a move or a filing takes it shared, a removal or an upload that
/// checks for a duplicate takes it exclusively. Every blob lock also claims the plain copy of the same
/// bytes ([`LockSet::plain`]), the one file every owner of an unsealed store reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum BlobMode {
    Shared,
    Exclusive,
}

/// The shared side of the blob copy lock, before removing files a backup may still copy. `Try` answers
/// at once while a backup copies; `Wait` waits for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CopyLock {
    Try,
    Wait,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProfileLock {
    mode: RowMode,
    /// The users whose grant on the profile the set locks `FOR SHARE`, in id order.
    grants: BTreeSet<Uuid>,
}

/// Every lock of the review order that a write path takes, keyed so that a set iterates in lock order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockSet {
    profiles: BTreeMap<Uuid, ProfileLock>,
    exports: BTreeSet<(Uuid, String)>,
    mails: BTreeSet<Uuid>,
    copy: Option<CopyLock>,
    blobs: BTreeMap<(Uuid, String), BlobMode>,
    plains: BTreeMap<String, BlobMode>,
    documents: BTreeMap<Uuid, RowMode>,
    imaging_imports: BTreeMap<Uuid, RowMode>,
    candidate_rows: BTreeSet<Uuid>,
    sources: BTreeMap<Uuid, RowMode>,
    datasets: BTreeSet<Uuid>,
    studies: BTreeSet<Uuid>,
    review_items: BTreeSet<Uuid>,
    quarantine_items: BTreeSet<Uuid>,
    writers: BTreeSet<(Uuid, String)>,
}

fn stronger<K: Ord, M: Ord + Copy>(map: &mut BTreeMap<K, M>, key: K, mode: M) {
    map.entry(key).and_modify(|m| *m = (*m).max(mode)).or_insert(mode);
}

fn covered<K: Ord, M: Ord + Copy>(have: &BTreeMap<K, M>, want: &BTreeMap<K, M>) -> bool {
    want.iter()
        .all(|(key, mode)| have.get(key).is_some_and(|held| held >= mode))
}

impl LockSet {
    pub fn new() -> LockSet {
        LockSet::default()
    }

    /// A profile row in `mode` (a deleted profile is reported by [`Held::has_profile`]).
    pub fn profile(&mut self, id: Uuid, mode: RowMode) -> &mut Self {
        self.profiles
            .entry(id)
            .and_modify(|lock| lock.mode = lock.mode.max(mode))
            .or_insert(ProfileLock {
                mode,
                grants: BTreeSet::new(),
            });
        self
    }

    /// A profile row in `mode` and `user`'s grant on it `FOR SHARE` ([`Held::granted`]). Several users'
    /// grants on one profile are all locked, in user id order.
    pub fn profile_with_grant(&mut self, id: Uuid, mode: RowMode, user: Uuid) -> &mut Self {
        self.profile(id, mode);
        if let Some(lock) = self.profiles.get_mut(&id) {
            lock.grants.insert(user);
        }
        self
    }

    pub fn export(&mut self, profile: Uuid, kind: &str) -> &mut Self {
        self.exports.insert((profile, kind.to_owned()));
        self
    }

    /// Whether the set takes `profile`'s export key of `kind`.
    pub fn has_export(&self, profile: Uuid, kind: &str) -> bool {
        self.exports.contains(&(profile, kind.to_owned()))
    }

    /// The mail-move lock of a released mail: moves of documents that share the mail run one at a time,
    /// and each reads where the others left the mail's documents (`documents::rekey_document`).
    pub fn mail(&mut self, quarantine_item: Uuid) -> &mut Self {
        self.mails.insert(quarantine_item);
        self
    }

    pub fn copy(&mut self, lock: CopyLock) -> &mut Self {
        self.copy = Some(self.copy.map_or(lock, |held| held.max(lock)));
        self
    }

    /// The claim of `profile`'s copy of `sha256` (`blobs::claim` is its entry point). It also claims the
    /// plain copy shared, so a removal of the plain copy for any owner leaves it meanwhile; a removal
    /// asks for the plain copy exclusively on top ([`LockSet::plain`]).
    pub fn blob(&mut self, profile: Uuid, sha256: &str, mode: BlobMode) -> &mut Self {
        stronger(&mut self.blobs, (profile, sha256.to_ascii_lowercase()), mode);
        self.plain(sha256, BlobMode::Shared);
        self
    }

    /// The claim of the plain copy of `sha256` (`blobs/sha256/..`), which every owner of a store that
    /// does not seal reads, and every legacy reader too. A writer holds it shared from before its bytes
    /// land until its transaction ends; a removal of the plain copy asks for it exclusively and never
    /// waits for it: while any writer holds it, [`Held::plain_free`] is false and the plain copy stays.
    pub fn plain(&mut self, sha256: &str, mode: BlobMode) -> &mut Self {
        stronger(&mut self.plains, sha256.to_ascii_lowercase(), mode);
        self
    }

    pub fn document(&mut self, id: Uuid, mode: RowMode) -> &mut Self {
        stronger(&mut self.documents, id, mode);
        self
    }

    pub fn imaging_import(&mut self, id: Uuid, mode: RowMode) -> &mut Self {
        stronger(&mut self.imaging_imports, id, mode);
        self
    }

    pub fn candidate_row(&mut self, id: Uuid) -> &mut Self {
        self.candidate_rows.insert(id);
        self
    }

    pub fn source(&mut self, id: Uuid, mode: RowMode) -> &mut Self {
        stronger(&mut self.sources, id, mode);
        self
    }

    pub fn dataset(&mut self, id: Uuid) -> &mut Self {
        self.datasets.insert(id);
        self
    }

    pub fn study(&mut self, id: Uuid) -> &mut Self {
        self.studies.insert(id);
        self
    }

    pub fn review_item(&mut self, id: Uuid) -> &mut Self {
        self.review_items.insert(id);
        self
    }

    /// A held mail's row `FOR UPDATE`, for its release (`quarantine::lock_held`): after the profile it
    /// goes to, as a profile delete takes that profile before it deletes the profile's held mail.
    pub fn quarantine_item(&mut self, id: Uuid) -> &mut Self {
        self.quarantine_items.insert(id);
        self
    }

    /// The documents of the set, in lock order.
    pub fn documents(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.documents.keys().copied()
    }

    /// The blob locks of the set, by (profile, lowercase hash), in lock order.
    pub fn blobs(&self) -> impl Iterator<Item = (Uuid, &str)> + '_ {
        self.blobs.keys().map(|(profile, sha)| (*profile, sha.as_str()))
    }

    /// The plain-copy locks of the set, by lowercase hash, in lock order.
    pub fn plains(&self) -> impl Iterator<Item = &str> + '_ {
        self.plains.keys().map(String::as_str)
    }

    /// The imaging studies of the set, in lock order.
    pub fn studies(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.studies.iter().copied()
    }

    /// The review items of the set, in lock order.
    pub fn review_items(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.review_items.iter().copied()
    }

    /// The mail-move locks of the set, in lock order.
    pub fn mails(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.mails.iter().copied()
    }

    /// The profiles of the set, in lock order.
    pub fn profiles(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.profiles.keys().copied()
    }

    /// Each profile of the set with its mode, in lock order.
    pub fn profile_modes(&self) -> BTreeMap<Uuid, RowMode> {
        self.profiles.iter().map(|(id, lock)| (*id, lock.mode)).collect()
    }

    /// The set without its profiles: what remains for a caller that locked the profiles itself.
    pub fn without_profiles(&self) -> LockSet {
        LockSet {
            profiles: BTreeMap::new(),
            ..self.clone()
        }
    }

    /// Add every lock of `other`, keeping the stronger mode of a row in both.
    pub fn merge(&mut self, other: &LockSet) {
        for (id, lock) in &other.profiles {
            self.profile(*id, lock.mode);
            for user in &lock.grants {
                self.profile_with_grant(*id, lock.mode, *user);
            }
        }
        self.exports.extend(other.exports.iter().cloned());
        self.mails.extend(&other.mails);
        if let Some(lock) = other.copy {
            self.copy(lock);
        }
        for (key, mode) in &other.blobs {
            stronger(&mut self.blobs, key.clone(), *mode);
        }
        for (key, mode) in &other.plains {
            stronger(&mut self.plains, key.clone(), *mode);
        }
        for (id, mode) in &other.documents {
            self.document(*id, *mode);
        }
        for (id, mode) in &other.imaging_imports {
            self.imaging_import(*id, *mode);
        }
        self.candidate_rows.extend(&other.candidate_rows);
        for (id, mode) in &other.sources {
            self.source(*id, *mode);
        }
        self.datasets.extend(&other.datasets);
        self.studies.extend(&other.studies);
        self.review_items.extend(&other.review_items);
        self.quarantine_items.extend(&other.quarantine_items);
        self.writers.extend(other.writers.iter().cloned());
    }

    /// Whether holding this set holds every lock of `other`, each in at least its mode.
    pub fn covers(&self, other: &LockSet) -> bool {
        other.profiles.iter().all(|(id, want)| {
            self.profiles
                .get(id)
                .is_some_and(|have| have.mode >= want.mode && want.grants.is_subset(&have.grants))
        }) && other.exports.is_subset(&self.exports)
            && other.mails.is_subset(&self.mails)
            && other.copy <= self.copy
            && covered(&self.blobs, &other.blobs)
            && covered(&self.plains, &other.plains)
            && covered(&self.documents, &other.documents)
            && covered(&self.imaging_imports, &other.imaging_imports)
            && other.candidate_rows.is_subset(&self.candidate_rows)
            && covered(&self.sources, &other.sources)
            && other.datasets.is_subset(&self.datasets)
            && other.studies.is_subset(&self.studies)
            && other.review_items.is_subset(&self.review_items)
            && other.quarantine_items.is_subset(&self.quarantine_items)
            && other.writers.is_subset(&self.writers)
    }

    /// Take every lock of the set in the global order, in `conn`'s open transaction (an error when it has
    /// none). Locks this transaction already holds are taken again at once. Stops after a refused
    /// [`CopyLock::Try`] ([`Held::copy_free`]) and takes nothing after it; a plan ([`lock_planned`]) fails
    /// there instead. A debug build refuses a lock of an earlier kind than a row the transaction holds
    /// (see the module notes), before the lock's statement can wait.
    pub(crate) async fn acquire(&self, conn: &mut PgConnection) -> Result<Held> {
        self.acquire_checked(conn, Check::Helper).await
    }

    /// [`LockSet::acquire`] for the lock tests, which take sets by hand and out of order on purpose.
    /// Only with the `testing` feature; `ownhealth/tests/review_lock_guard.rs` fails on a call of it in
    /// any crate's `src`.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub async fn acquire_unplanned(&self, conn: &mut PgConnection) -> Result<Held> {
        self.acquire(conn).await
    }

    async fn acquire_checked(&self, conn: &mut PgConnection, check: Check) -> Result<Held> {
        require_transaction(conn)?;
        let mut order = if cfg!(debug_assertions) {
            Some(HeldOrder::read(&mut *conn, check).await?)
        } else {
            None
        };
        let held = self.take(&mut *conn, order.as_mut()).await;
        if let Some(order) = order {
            // A refusal of the order check runs no statement, so the transaction still records what was
            // taken before it, which stays held until the rollback that follows. A database error aborts
            // the transaction: a write would fail as well and hide the error, so it goes back alone.
            if held.is_ok() || order.refused {
                order.write(&mut *conn).await?;
            }
        }
        held
    }

    /// Each lock is checked against the order before its statement can wait, and recorded once taken.
    async fn take(&self, conn: &mut PgConnection, order: Option<&mut HeldOrder>) -> Result<Held> {
        let mut order = Note(order);
        let mut held = Held::default();
        for (&id, lock) in &self.profiles {
            let rank = Rank::Profile(id, None);
            order.check(&rank, lock.mode as u8)?;
            // The first statement may wait, and locks no row once this transaction claims a file (its
            // filter reads `CLAIM_SETTING`, so it costs nothing more on a path that claims none). No row
            // then means a claim or a profile that is gone: the second statement takes the row without
            // waiting, or finds it gone.
            let (sql, nowait) = match lock.mode {
                RowMode::KeyShare => (
                    "select id from profile where id = $1 \
                     and pg_catalog.current_setting($2, true) is distinct from 'on' for key share",
                    "select id from profile where id = $1 for key share nowait",
                ),
                RowMode::Share => (
                    "select id from profile where id = $1 \
                     and pg_catalog.current_setting($2, true) is distinct from 'on' for share",
                    "select id from profile where id = $1 for share nowait",
                ),
                RowMode::NoKeyUpdate => (
                    "select id from profile where id = $1 \
                     and pg_catalog.current_setting($2, true) is distinct from 'on' for no key update",
                    "select id from profile where id = $1 for no key update nowait",
                ),
                RowMode::Update => (
                    "select id from profile where id = $1 \
                     and pg_catalog.current_setting($2, true) is distinct from 'on' for update",
                    "select id from profile where id = $1 for update nowait",
                ),
            };
            let mut found: Option<Uuid> = sqlx::query_scalar(sql)
                .bind(id)
                .bind(CLAIM_SETTING)
                .fetch_optional(&mut *conn)
                .await?;
            if found.is_none() {
                found = sqlx::query_scalar(nowait).bind(id).fetch_optional(&mut *conn).await?;
            }
            // A profile that is gone goes on record too, unlike a missing grant or row: no transaction can
            // hold it, so no exclusive file lock gated by it can be held either, and a plan that finds its
            // profile deleted still takes its file and row locks on the way to its "gone" answer.
            order.record(rank, lock.mode as u8);
            if found.is_none() {
                held.missing_profiles.insert(id);
                continue;
            }
            // Every mode but key share can block a family history move: the head refuses to follow it.
            if lock.mode != RowMode::KeyShare {
                crate::access::note_profile_locked(&mut *conn).await?;
            }
            for &user in &lock.grants {
                let rank = Rank::Profile(id, Some(user));
                order.check(&rank, 0)?;
                // as the profile row: no wait once this transaction claims a file
                let mut grant: Option<i32> = sqlx::query_scalar(
                    "select 1 from profile_grant where profile_id = $1 and user_id = $2 \
                     and pg_catalog.current_setting($3, true) is distinct from 'on' for share",
                )
                .bind(id)
                .bind(user)
                .bind(CLAIM_SETTING)
                .fetch_optional(&mut *conn)
                .await?;
                if grant.is_none() {
                    grant = sqlx::query_scalar(
                        "select 1 from profile_grant where profile_id = $1 and user_id = $2 for share nowait",
                    )
                    .bind(id)
                    .bind(user)
                    .fetch_optional(&mut *conn)
                    .await?;
                }
                if grant.is_some() {
                    order.record(rank, 0);
                    held.granted.insert((id, user));
                }
            }
        }
        for (profile, kind) in &self.exports {
            let rank = Rank::Export(*profile, kind.clone());
            order.check(&rank, 0)?;
            sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(export_key(*profile, kind))
                .execute(&mut *conn)
                .await?;
            order.record(rank, 0);
        }
        for &mail in &self.mails {
            order.check(&Rank::Mail(mail), 0)?;
            sqlx::query(
                "select pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtext('ownhealth.mail_move'), \
                 pg_catalog.hashtext($1::text))",
            )
            .bind(mail)
            .execute(&mut *conn)
            .await?;
            order.record(Rank::Mail(mail), 0);
        }
        if let Some(copy) = self.copy {
            // checked before the wait: a removal that may not take it here never waits for a backup
            order.check(&Rank::Copy, copy as u8)?;
            if !removal_side(&mut *conn, copy == CopyLock::Wait).await? {
                held.copy_refused = true;
                return Ok(held);
            }
            order.record(Rank::Copy, copy as u8);
        }
        for ((profile, sha), mode) in &self.blobs {
            let rank = Rank::Blob(*profile, sha.clone());
            order.check(&rank, *mode as u8)?;
            // the claim and the setting that makes every later profile or grant lock a NOWAIT one, in one
            // statement: a savepoint rollback undoes both
            let sql = match mode {
                BlobMode::Shared => {
                    "select pg_advisory_xact_lock_shared(hashtextextended($1, 0)), pg_catalog.set_config($2, 'on', true)"
                }
                BlobMode::Exclusive => {
                    "select pg_advisory_xact_lock(hashtextextended($1, 0)), pg_catalog.set_config($2, 'on', true)"
                }
            };
            sqlx::query(sql)
                .bind(blob_key(*profile, sha))
                .bind(CLAIM_SETTING)
                .execute(&mut *conn)
                .await?;
            held.blobs_taken.insert((*profile, sha.to_ascii_lowercase()));
            order.record(rank, *mode as u8);
        }
        for (sha, mode) in &self.plains {
            let rank = Rank::Plain(sha.clone());
            order.check(&rank, *mode as u8)?;
            let key = plain_key(sha);
            match mode {
                BlobMode::Shared => {
                    sqlx::query(
                        "select pg_advisory_xact_lock_shared(hashtextextended($1, 0)), \
                         pg_catalog.set_config($2, 'on', true)",
                    )
                    .bind(key)
                    .bind(CLAIM_SETTING)
                    .execute(&mut *conn)
                    .await?;
                }
                // never waits: a writer that holds it keeps the plain copy
                BlobMode::Exclusive => {
                    let got: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                        .bind(key)
                        .fetch_one(&mut *conn)
                        .await?;
                    if !got {
                        continue;
                    }
                    held.plain_held.insert(sha.clone());
                }
            }
            held.plains_taken.insert(sha.to_ascii_lowercase());
            order.record(rank, *mode as u8);
        }
        let (candidates, datasets) = (updates(&self.candidate_rows), updates(&self.datasets));
        let (studies, items) = (updates(&self.studies), updates(&self.review_items));
        let held_mail = updates(&self.quarantine_items);
        let rows: [(&'static str, Step, &BTreeMap<Uuid, RowMode>); 8] = [
            ("document", Step::Document, &self.documents),
            ("imaging_import", Step::ImagingImport, &self.imaging_imports),
            ("candidate_row", Step::CandidateRow, &candidates),
            ("source", Step::Source, &self.sources),
            ("genome_dataset", Step::Dataset, &datasets),
            ("imaging_study", Step::Study, &studies),
            ("review_item", Step::ReviewItem, &items),
            ("quarantine_item", Step::QuarantineItem, &held_mail),
        ];
        for (table, step, ids) in rows {
            for (&id, &mode) in ids {
                order.check(&Rank::Row(step, id), mode as u8)?;
            }
            let found = lock_table_rows(&mut *conn, table, ids).await?;
            for &id in &found {
                order.record(Rank::Row(step, id), ids[&id] as u8);
            }
            held.missing_rows.extend(ids.keys().filter(|id| !found.contains(id)));
        }
        for (profile, table) in &self.writers {
            let rank = Rank::Writer(*profile, table.clone());
            order.check(&rank, 0)?;
            sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(writer_key(*profile, table))
                .execute(&mut *conn)
                .await?;
            order.record(rank, 0);
        }
        Ok(held)
    }
}

/// The order record of one acquisition, absent in a release build.
struct Note<'o>(Option<&'o mut HeldOrder>);

impl Note<'_> {
    fn check(&mut self, rank: &Rank, mode: u8) -> Result<()> {
        match self.0.as_deref_mut() {
            Some(order) => order.check(rank, mode),
            None => Ok(()),
        }
    }

    fn record(&mut self, rank: Rank, mode: u8) {
        if let Some(order) = self.0.as_deref_mut() {
            order.record(rank, mode);
        }
    }
}

/// The steps of row locks after the blobs, in lock order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    Document,
    ImagingImport,
    CandidateRow,
    Source,
    Dataset,
    Study,
    ReviewItem,
    QuarantineItem,
}

/// One lock of the review order, ordered as [`LockSet::acquire`] takes them. A grant sorts right after
/// its profile.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Profile(Uuid, Option<Uuid>),
    Export(Uuid, String),
    Mail(Uuid),
    Copy,
    Blob(Uuid, String),
    Plain(String),
    Row(Step, Uuid),
    Writer(Uuid, String),
}

impl Rank {
    /// Whether holding this lock forbids going back below it. Source, dataset and study rows do not, yet:
    /// a source poll holds its source for the whole run and files documents after it, an order these
    /// tables kept before they joined the primitive. A review item does not either: it is the last lock
    /// of a decision, and the demo and the tests run several imports and decisions in one transaction,
    /// so what comes after it belongs to the next one.
    fn closes_the_order(&self) -> bool {
        matches!(
            self,
            Rank::Row(Step::Document | Step::ImagingImport | Step::CandidateRow, _)
        )
    }

    /// The kind of lock, in the global order: profiles, export keys, mail-move keys, the copy lock,
    /// blobs, plain copies, then each row table in step order. Locks of one kind sort by id inside a plan.
    fn tier(&self) -> u8 {
        match self {
            Rank::Profile(..) => 0,
            Rank::Export(..) => 1,
            Rank::Mail(_) => 2,
            Rank::Copy => 3,
            Rank::Blob(..) => 4,
            Rank::Plain(_) => 5,
            Rank::Row(step, _) => 6 + *step as u8,
            Rank::Writer(..) => 6 + Step::QuarantineItem as u8 + 1,
        }
    }

    fn key(&self) -> String {
        match self {
            Rank::Profile(id, None) => format!("profile {id}"),
            Rank::Profile(id, Some(user)) => format!("grant {id} {user}"),
            Rank::Export(id, kind) => format!("export {id} {kind}"),
            Rank::Mail(id) => format!("mail {id}"),
            Rank::Copy => "copy".into(),
            Rank::Blob(id, sha) => format!("blob {id} {sha}"),
            Rank::Plain(sha) => format!("plain {sha}"),
            Rank::Row(step, id) => format!("{step:?} {id}"),
            Rank::Writer(id, table) => format!("writer {id} {table}"),
        }
    }

    fn parse(key: &str) -> Option<Rank> {
        let mut words = key.split(' ');
        let kind = words.next()?;
        let mut id = || words.next().and_then(|w| Uuid::parse_str(w).ok());
        let rank = match kind {
            "profile" => Rank::Profile(id()?, None),
            "grant" => Rank::Profile(id()?, Some(id()?)),
            "export" => Rank::Export(id()?, words_rest(key, 2)?),
            "mail" => Rank::Mail(id()?),
            "copy" => Rank::Copy,
            "blob" => Rank::Blob(id()?, words_rest(key, 2)?),
            "plain" => Rank::Plain(words_rest(key, 1)?),
            "writer" => Rank::Writer(id()?, words_rest(key, 2)?),
            step => Rank::Row(
                match step {
                    "Document" => Step::Document,
                    "ImagingImport" => Step::ImagingImport,
                    "CandidateRow" => Step::CandidateRow,
                    "Source" => Step::Source,
                    "Dataset" => Step::Dataset,
                    "Study" => Step::Study,
                    "ReviewItem" => Step::ReviewItem,
                    "QuarantineItem" => Step::QuarantineItem,
                    _ => return None,
                },
                id()?,
            ),
        };
        Some(rank)
    }
}

/// The words of `key` after the first `skip`.
fn words_rest(key: &str, skip: usize) -> Option<String> {
    key.splitn(skip + 1, ' ').nth(skip).map(str::to_owned)
}

/// Which locks of an acquisition the order check refuses after a row that closes the order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Check {
    /// A plan's set: every lock of an earlier kind.
    Plan,
    /// A single helper: file locks (blob and copy locks) only.
    Helper,
    /// Recorded, never refused.
    Off,
}

/// The locks of the review order this transaction holds, as [`LockSet::acquire`] recorded them, with
/// the strength of each mode.
struct HeldOrder {
    held: BTreeMap<Rank, u8>,
    changed: bool,
    check: Check,
    /// The check refused a lock of this acquisition.
    refused: bool,
}

const HELD_SETTING: &str = "ownhealth.held_locks";
/// Set to `on` by the statement that claims a file (a blob lock), until the transaction or the savepoint
/// that took it ends: from then on a profile or grant lock is taken with `NOWAIT`.
const CLAIM_SETTING: &str = "ownhealth.claims_file";
const OWN_ROWS_SETTING: &str = "ownhealth.own_rows_only";

/// Mark this transaction as one that locks only rows it created and has not committed (the demo seed's
/// new household): no other transaction can see those rows or name their keys, so none of its locks can
/// wait, and the order check stops refusing for the rest of the transaction. Locks are still taken and
/// recorded.
pub async fn own_rows_only(conn: &mut PgConnection) -> Result<()> {
    require_transaction(conn)?;
    sqlx::query("select pg_catalog.set_config($1, 'on', true)")
        .bind(OWN_ROWS_SETTING)
        .execute(conn)
        .await?;
    Ok(())
}

impl HeldOrder {
    async fn read(conn: &mut PgConnection, check: Check) -> Result<HeldOrder> {
        let (text, own_rows): (Option<String>, Option<String>) =
            sqlx::query_as("select pg_catalog.current_setting($1, true), pg_catalog.current_setting($2, true)")
                .bind(HELD_SETTING)
                .bind(OWN_ROWS_SETTING)
                .fetch_one(&mut *conn)
                .await?;
        let check = if own_rows.as_deref() == Some("on") {
            Check::Off
        } else {
            check
        };
        let mut held = BTreeMap::new();
        for line in text.as_deref().unwrap_or_default().lines() {
            let parsed = line
                .rsplit_once('=')
                .and_then(|(key, mode)| Some((Rank::parse(key)?, mode.parse().ok()?)));
            let Some((rank, mode)) = parsed else {
                return Err(Error::Lock(format!("unreadable held lock {line:?}")));
            };
            held.insert(rank, mode);
        }
        Ok(HeldOrder {
            held,
            changed: false,
            check,
            refused: false,
        })
    }

    /// Check `rank` in `mode`, then record it as taken.
    #[cfg(test)]
    fn take(&mut self, rank: Rank, mode: u8) -> Result<()> {
        self.check(&rank, mode)?;
        self.record(rank, mode);
        Ok(())
    }

    /// Record `rank` in `mode` once its statement took it.
    fn record(&mut self, rank: Rank, mode: u8) {
        if self.held.get(&rank).is_some_and(|held| *held >= mode) {
            return;
        }
        self.held.insert(rank, mode);
        self.changed = true;
    }

    /// Refuse `rank` in `mode` when the transaction holds a row of a later kind and not this lock, and the
    /// acquisition checks this kind of lock. Runs before the lock's statement, so a refused lock is never
    /// waited for.
    fn check(&mut self, rank: &Rank, mode: u8) -> Result<()> {
        let refused = self.refusal(rank, mode);
        self.refused |= refused.is_err();
        refused
    }

    fn refusal(&self, rank: &Rank, mode: u8) -> Result<()> {
        if self.held.get(rank).is_some_and(|held| *held >= mode) {
            return Ok(());
        }
        // A plain-copy claim closes no cycle wherever it is asked, and holding one forbids nothing after
        // it: an exclusive one is always a try, so it never waits and never queues, and a shared one
        // waits only for an exclusive one that is already held, by a removal that takes it last and holds
        // it while it waits for nothing more. No shared claim ever queues behind it.
        if matches!(rank, Rank::Plain(_)) {
            return Ok(());
        }
        // A waiting copy lock waits for a whole backup copy: it must be the first lock of its
        // transaction, so nothing another transaction wants is held meanwhile. Another lock first
        // takes the copy lock with `CopyLock::Try` and rolls back while a backup copies.
        if *rank == Rank::Copy
            && mode == CopyLock::Wait as u8
            && self.check != Check::Off
            && let Some(other) = self.held.keys().find(|held| **held != Rank::Copy)
        {
            return Err(Error::Lock(format!(
                "lock order: a copy lock that waits for a backup asked while this transaction holds {}",
                other.key()
            )));
        }
        // A transaction that claims a file to write it never removes it: two such transactions would
        // each wait for the other's shared claim. The removal goes to its own transaction instead
        // (`blobs::queue_removal`).
        if let Rank::Blob(..) = rank
            && mode == BlobMode::Exclusive as u8
            && self.check != Check::Off
            && self.held.contains_key(rank)
        {
            return Err(Error::Lock(format!(
                "lock order: {} asked exclusively while this transaction claims it to write",
                rank.key()
            )));
        }
        let checked = match self.check {
            Check::Plan => true,
            Check::Helper => matches!(rank, Rank::Blob(..) | Rank::Copy),
            Check::Off => false,
        };
        // The profile gate. A file lock conflicts only with an exclusive one, and an exclusive file lock
        // is taken either under its profile row in share mode or stronger, or bare: with nothing but the
        // copy lock before it and no lock after it, so it never waits while it holds what another
        // transaction wants (both refused below otherwise). While this transaction holds the profile
        // `FOR NO KEY UPDATE` or stronger, no exclusive file lock of the first kind can be held
        // meanwhile, and one of the second kind is always let go: a file lock of that profile closes no
        // cycle after a row either.
        if self.check != Check::Off {
            if let Some((bare, _)) = self.held.iter().find(|(held, mode)| self.bare_exclusive(held, **mode)) {
                return Err(Error::Lock(format!(
                    "lock order: {} asked after {}, taken exclusively without its profile row",
                    rank.key(),
                    bare.key()
                )));
            }
            if self.bare_exclusive(rank, mode)
                && let Some(other) = self
                    .held
                    .keys()
                    .find(|held| **held != Rank::Copy && !matches!(held, Rank::Plain(_)))
            {
                return Err(Error::Lock(format!(
                    "lock order: {} asked exclusively without its profile row while this transaction holds {}",
                    rank.key(),
                    other.key()
                )));
            }
        }
        // A file claim ranks after every export key and mail-move key: a transaction that claims a file's
        // copy asks for none it does not hold yet. Each closes a cycle with a writer that takes the key
        // first and then the file: an arrival that held its claim while it waited for its export key,
        // behind a move that held the key and asked for the same claim. A profile or grant lock after a
        // claim is not refused: it never waits (`CLAIM_SETTING`, taken `NOWAIT`), so it closes no cycle.
        if self.check != Check::Off
            && matches!(rank, Rank::Export(..) | Rank::Mail(_))
            && let Some(file) = self.held.keys().find(|held| matches!(held, Rank::Blob(..)))
        {
            return Err(Error::Lock(format!(
                "lock order: {} asked while this transaction claims {}",
                rank.key(),
                file.key()
            )));
        }
        let gate_open = matches!(rank, Rank::Blob(profile, _)
            if self.row_mode(&Rank::Profile(*profile, None)) >= Some(RowMode::NoKeyUpdate as u8));
        if checked
            && !gate_open
            && let Some(last) = self.held.keys().rev().find(|held| held.closes_the_order())
            && last.tier() > rank.tier()
        {
            return Err(Error::Lock(format!(
                "lock order: {} asked while this transaction holds {}",
                rank.key(),
                last.key()
            )));
        }
        Ok(())
    }

    /// The strongest mode this transaction holds `rank` in, as recorded.
    fn row_mode(&self, rank: &Rank) -> Option<u8> {
        self.held.get(rank).copied()
    }

    /// An exclusive file lock of a profile this transaction does not hold in share mode or stronger.
    fn bare_exclusive(&self, rank: &Rank, mode: u8) -> bool {
        matches!(rank, Rank::Blob(profile, _)
            if mode == BlobMode::Exclusive as u8
                && self.row_mode(&Rank::Profile(*profile, None)) < Some(RowMode::Share as u8))
    }

    async fn write(self, conn: &mut PgConnection) -> Result<()> {
        if !self.changed {
            return Ok(());
        }
        let text: Vec<String> = self
            .held
            .iter()
            .map(|(rank, mode)| format!("{}={mode}", rank.key()))
            .collect();
        sqlx::query("select pg_catalog.set_config($1, $2, true)")
            .bind(HELD_SETTING)
            .bind(text.join("\n"))
            .execute(conn)
            .await?;
        Ok(())
    }
}

fn updates(ids: &BTreeSet<Uuid>) -> BTreeMap<Uuid, RowMode> {
    ids.iter().map(|id| (*id, RowMode::Update)).collect()
}

/// Lock rows of `table` in id order, one statement for each run of rows that share a mode, and answer
/// the ids the statements found: a row that does not exist is not locked.
async fn lock_table_rows(
    conn: &mut PgConnection,
    table: &'static str,
    rows: &BTreeMap<Uuid, RowMode>,
) -> Result<Vec<Uuid>> {
    let mut locked = Vec::new();
    let mut rows = rows.iter().peekable();
    while let Some((&first, &mode)) = rows.next() {
        let mut run = vec![first];
        while let Some((&id, _)) = rows.next_if(|(_, m)| **m == mode) {
            run.push(id);
        }
        let sql = format!(
            "select id from {table} where id = any($1) order by id {}",
            mode.clause()
        );
        let found: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(&run)
            .fetch_all(&mut *conn)
            .await?;
        locked.extend(found);
    }
    Ok(locked)
}

/// The text of the advisory key of `profile`'s copy of `sha256`, as PostgreSQL hashes it
/// (`hashtextextended(key, 0)`). Public for the lock tests in `ownhealth/tests/review_lock_order.rs`,
/// which check in `pg_locks` that a backend waits on this exact lock.
#[doc(hidden)]
pub fn blob_lock_key(profile: Uuid, sha256: &str) -> String {
    blob_key(profile, sha256)
}

fn blob_key(profile: Uuid, sha256: &str) -> String {
    format!("ownhealth.blob:{}:{}", profile.simple(), sha256.to_ascii_lowercase())
}

fn plain_key(sha256: &str) -> String {
    format!("ownhealth.blob_plain:{}", sha256.to_ascii_lowercase())
}

fn export_key(profile: Uuid, kind: &str) -> String {
    format!("ownhealth:exports:{kind}:{profile}")
}

fn writer_key(profile: Uuid, table: &str) -> String {
    format!("ownhealth:records:{table}:{profile}")
}

/// What [`LockSet::acquire`] found while it locked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    missing_profiles: BTreeSet<Uuid>,
    missing_rows: BTreeSet<Uuid>,
    granted: BTreeSet<(Uuid, Uuid)>,
    copy_refused: bool,
    /// Plain copies whose exclusive claim the set holds (no writer claimed them).
    plain_held: BTreeSet<String>,
    /// Each profile's or pending item's copy whose blob lock this acquisition took.
    blobs_taken: BTreeSet<(Uuid, String)>,
    /// Each plain copy whose lock this acquisition took, shared or exclusive.
    plains_taken: BTreeSet<String>,
}

impl Held {
    /// False for a profile of the set that no longer exists.
    pub fn has_profile(&self, id: Uuid) -> bool {
        !self.missing_profiles.contains(&id)
    }

    /// False for a row of the set (a document, an imaging upload, a candidate row, a source, a dataset,
    /// a study or a review item) that no longer exists.
    pub fn has_row(&self, id: Uuid) -> bool {
        !self.missing_rows.contains(&id)
    }

    /// Whether `user`'s grant on profile `id` exists (only for a profile locked with that grant).
    pub fn granted(&self, id: Uuid, user: Uuid) -> bool {
        self.granted.contains(&(id, user))
    }

    /// False when a backup copies the files and the set asked for [`CopyLock::Try`].
    pub fn copy_free(&self) -> bool {
        !self.copy_refused
    }

    /// Whether the set holds the exclusive claim of the plain copy of `sha256`: false while a writer of
    /// any owner claims those bytes, or when the set did not ask for it.
    pub fn plain_free(&self, sha256: &str) -> bool {
        self.plain_held.contains(&sha256.to_ascii_lowercase())
    }

    /// Whether this acquisition took the blob lock of `profile`'s (or a pending item's) copy of `sha256`.
    pub(crate) fn took_blob(&self, profile: Uuid, sha256: &str) -> bool {
        self.blobs_taken.contains(&(profile, sha256.to_ascii_lowercase()))
    }

    /// Whether this acquisition took the plain-copy lock of `sha256`, shared or exclusive.
    pub(crate) fn took_plain(&self, sha256: &str) -> bool {
        self.plains_taken.contains(&sha256.to_ascii_lowercase())
    }
}

/// What [`LockPlan::gather`] returns: the set and what the read learned, or None when the subject is
/// gone.
pub type Gathered<'a, T> = BoxFuture<'a, Result<Option<(LockSet, T)>>>;

/// What a write path will touch. [`lock_planned`] calls [`LockPlan::gather`] once without locks
/// (`held` is None) and then under the locks of the set it returned, until the set covers itself.
pub trait LockPlan: Send {
    type Out: Send;

    /// The rows the path touches and what it learned reading them; None when its subject is gone.
    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, held: Option<&'a Held>) -> Gathered<'a, Self::Out>;

    /// The error once the rows changed under every attempt.
    fn exhausted(&self) -> Error;
}

/// Lock what `plan` gathers, in `conn`'s open transaction, and return what its read under the locks
/// found. None, holding nothing, when the subject is gone. The locks of a covered attempt stay held
/// until the caller's transaction ends.
pub async fn lock_planned<P: LockPlan>(conn: &mut PgConnection, plan: &mut P) -> Result<Option<(P::Out, Held)>> {
    // Each attempt is a savepoint of the caller's transaction. A rollback to it releases every lock the
    // attempt took, row locks and transaction advisory locks alike (checked on PostgreSQL 17 by
    // `review_lock_order_a_savepoint_rollback_releases_its_advisory_locks`), so the next attempt starts
    // holding only what the caller held before. Outside a transaction an attempt would be a transaction
    // of its own, and its commit would release the locks before the caller writes: refused.
    require_transaction(conn)?;
    let Some((mut want, _)) = plan.gather(&mut *conn, None).await? else {
        return Ok(None);
    };
    for _ in 0..MAX_LOCK_ATTEMPTS {
        let mut attempt = conn.begin().await?;
        let held = want.acquire_checked(&mut attempt, Check::Plan).await?;
        if !held.copy_free() {
            // The set stopped at its copy lock and holds nothing after it: no read under these locks
            // can cover the plan. Its removal waits for the next request.
            attempt.rollback().await?;
            return Err(Error::Lifecycle(
                "a backup is copying the files; the removal runs again after it".into(),
            ));
        }
        match plan.gather(&mut attempt, Some(&held)).await? {
            None => {
                attempt.rollback().await?;
                return Ok(None);
            }
            Some((now, out)) if want.covers(&now) => {
                attempt.commit().await?;
                return Ok(Some((out, held)));
            }
            Some((now, _)) => {
                attempt.rollback().await?;
                want = now;
            }
        }
    }
    Err(plan.exhausted())
}

/// A lock of the review order lives until its transaction ends. Outside one, a row lock would end with
/// its statement, an advisory lock at once, and a plan's attempt would be a transaction of its own whose
/// commit releases everything before the caller writes: refuse instead of holding nothing.
fn require_transaction(conn: &PgConnection) -> Result<()> {
    if conn.is_in_transaction() {
        Ok(())
    } else {
        Err(Error::Lock(
            "locks of the review order are taken inside a transaction".into(),
        ))
    }
}

/// Take `documents` `FOR KEY SHARE` without waiting, in `conn`'s open transaction: the documents a path
/// finds only after it holds rows of a later step. A lock that never waits closes no cycle wherever it is
/// taken, so the order check records it without refusing it. A document that another transaction moves or
/// removes fails with `lock_not_available` (55P03): the caller's transaction ends and the request runs again.
pub(crate) async fn share_documents_now(conn: &mut PgConnection, documents: &[Uuid]) -> Result<()> {
    require_transaction(conn)?;
    let found: Vec<Uuid> =
        sqlx::query_scalar("select id from document where id = any($1) order by id for key share nowait")
            .bind(documents)
            .fetch_all(&mut *conn)
            .await?;
    if cfg!(debug_assertions) {
        let mut order = HeldOrder::read(&mut *conn, Check::Off).await?;
        for id in found {
            order.record(Rank::Row(Step::Document, id), RowMode::KeyShare as u8);
        }
        order.write(conn).await?;
    }
    Ok(())
}

/// Try a document row `FOR SHARE` without waiting, in `conn`'s open transaction: the pass over the expired leases
/// asks for the document of an import that may still be open, while it holds the job's row. A try never waits, so it
/// closes no cycle wherever it is taken, and the order check records it without refusing it. False, holding nothing,
/// when another transaction holds the row, and also when the document is gone: the caller's read tells the two apart.
pub(crate) async fn try_share_document(conn: &mut PgConnection, id: Uuid) -> Result<bool> {
    require_transaction(conn)?;
    let found: Option<Uuid> = sqlx::query_scalar("select id from document where id = $1 for share skip locked")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    if cfg!(debug_assertions) && found.is_some() {
        let mut order = HeldOrder::read(&mut *conn, Check::Off).await?;
        order.record(Rank::Row(Step::Document, id), RowMode::Share as u8);
        order.write(conn).await?;
    }
    Ok(found.is_some())
}

/// Try the shared write claims of `copies` (`(owner id, sha)`, None for a plain-only owner) without
/// waiting, in `conn`'s open transaction: the claim of a file a path writes after it holds rows (a PDF
/// import's word layers, written once it has read the document under its row lock). A try never waits,
/// so it closes no cycle wherever it is taken, and the order check records it without refusing it.
/// False, holding none of them, when another transaction holds or waits for an exclusive claim of one
/// (a removal of the same bytes): the caller fails and runs again.
pub(crate) async fn try_shared_claims(conn: &mut PgConnection, copies: &[(Option<Uuid>, String)]) -> Result<bool> {
    require_transaction(conn)?;
    let mut order = if cfg!(debug_assertions) {
        Some(HeldOrder::read(&mut *conn, Check::Off).await?)
    } else {
        None
    };
    let mut note = Note(order.as_mut());
    let mut keys: BTreeMap<Rank, String> = BTreeMap::new();
    for (owner, sha) in copies {
        let sha = sha.to_ascii_lowercase();
        if let Some(id) = owner {
            keys.insert(Rank::Blob(*id, sha.clone()), blob_key(*id, &sha));
        }
        keys.insert(Rank::Plain(sha.clone()), plain_key(&sha));
    }
    let mut attempt = conn.begin().await?;
    for (rank, key) in &keys {
        // any file claim (owned or plain-only) sets `CLAIM_SETTING` once taken, in the same statement
        let got: bool = sqlx::query_scalar(
            "select case when pg_try_advisory_xact_lock_shared(hashtextextended($1, 0)) \
             then pg_catalog.set_config($2, 'on', true) is not null \
             else false end",
        )
        .bind(key)
        .bind(CLAIM_SETTING)
        .fetch_one(&mut *attempt)
        .await?;
        if !got {
            // the savepoint's rollback lets go of the claims this try took
            attempt.rollback().await?;
            return Ok(false);
        }
        note.record(rank.clone(), BlobMode::Shared as u8);
    }
    attempt.commit().await?;
    if let Some(order) = order {
        order.write(&mut *conn).await?;
    }
    Ok(true)
}

/// A profile row alone, in `mode`: false when it no longer exists.
pub async fn lock_profile(conn: &mut PgConnection, id: Uuid, mode: RowMode) -> Result<bool> {
    let held = LockSet::new().profile(id, mode).acquire(conn).await?;
    Ok(held.has_profile(id))
}

/// A source row alone, in `mode`. A missing row takes no lock; the caller's read under it finds nothing.
pub async fn lock_source(conn: &mut PgConnection, id: Uuid, mode: RowMode) -> Result<()> {
    LockSet::new().source(id, mode).acquire(conn).await?;
    Ok(())
}

/// What a one-step row helper found: the row, locked, or no row at all. A caller cannot drop it
/// unread, so a path that waited for a row another transaction deleted stops instead of writing on.
#[must_use = "a row lock answers whether the row is still there"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowLock {
    Taken,
    Gone,
}

impl RowLock {
    fn of(held: &Held, id: Uuid) -> RowLock {
        if held.has_row(id) {
            RowLock::Taken
        } else {
            RowLock::Gone
        }
    }

    pub fn taken(self) -> bool {
        self == RowLock::Taken
    }
}

/// Profiles alone (step 1), each in its mode and, with `user`, with that user's grant on it `FOR SHARE`
/// ([`Held::granted`]), in UUID order. A deleted profile is reported by [`Held::has_profile`].
pub async fn lock_profiles(
    conn: &mut PgConnection,
    profiles: &BTreeMap<Uuid, RowMode>,
    user: Option<Uuid>,
) -> Result<Held> {
    let mut set = LockSet::new();
    for (&id, &mode) in profiles {
        match user {
            Some(user) => set.profile_with_grant(id, mode, user),
            None => set.profile(id, mode),
        };
    }
    set.acquire(conn).await
}

/// The rows of `set`, which must hold rows only (steps 3 to 7: documents, imaging uploads, candidate
/// rows, sources, datasets, studies, review items, held mails), in the lock order. A set with a profile, a key or a
/// file lock spans steps: it goes through a [`LockPlan`] instead, and this refuses it.
pub async fn lock_rows(conn: &mut PgConnection, set: &LockSet) -> Result<Held> {
    let rows_only = LockSet {
        documents: set.documents.clone(),
        imaging_imports: set.imaging_imports.clone(),
        candidate_rows: set.candidate_rows.clone(),
        sources: set.sources.clone(),
        datasets: set.datasets.clone(),
        studies: set.studies.clone(),
        review_items: set.review_items.clone(),
        quarantine_items: set.quarantine_items.clone(),
        ..LockSet::default()
    };
    if rows_only != *set {
        return Err(Error::Lock(
            "lock_rows takes rows only; a set with profiles, keys or file locks goes through lock_planned".into(),
        ));
    }
    set.acquire(conn).await
}

/// A document row alone, in `mode`.
pub async fn lock_document(conn: &mut PgConnection, id: Uuid, mode: RowMode) -> Result<RowLock> {
    let held = LockSet::new().document(id, mode).acquire(conn).await?;
    Ok(RowLock::of(&held, id))
}

/// An imaging study row alone, `FOR UPDATE`.
pub async fn lock_study(conn: &mut PgConnection, id: Uuid) -> Result<RowLock> {
    let held = LockSet::new().study(id).acquire(conn).await?;
    Ok(RowLock::of(&held, id))
}

/// An imaging upload (`imaging_import`) row alone, in `mode`.
pub async fn lock_imaging_upload(conn: &mut PgConnection, id: Uuid, mode: RowMode) -> Result<RowLock> {
    let held = LockSet::new().imaging_import(id, mode).acquire(conn).await?;
    Ok(RowLock::of(&held, id))
}

/// Serialize import, replay, retraction and move for a profile's exports of this kind.
pub async fn lock_exports(conn: &mut PgConnection, profile: Uuid, kind: &str) -> Result<()> {
    LockSet::new().export(profile, kind).acquire(conn).await?;
    Ok(())
}

/// Take the turn of these persons for a change to their ClinVar alerts, by person: a comparison and the check at the
/// start of the app take it before any other lock, and then hold the persons in share mode, so an upload or a decision
/// goes on beside them. A path that holds the person `FOR NO KEY UPDATE` (a retraction, a withdrawal, a restore, a new
/// age of majority) waits for that share lock and needs no turn. The unique index `clinvar_alert_one` is only a guard: a
/// run that it stops ends with the error.
pub async fn lock_clinvar_turn(conn: &mut PgConnection, persons: &[Uuid]) -> Result<()> {
    require_transaction(conn)?;
    for person in persons.iter().collect::<BTreeSet<_>>() {
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('ownhealth.clinvar_alerts:' || $1::uuid::text, 0))")
            .bind(person)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Take `profile`'s record-writer lock of each record table in `tables`, in name order: the turn of every
/// path that saves a new version of a record of that table (`records::add_record` and the care-plan
/// writers), and of a check that compares saved records and must see none appear before it commits (an
/// archive batch's citation links). The locks are the last advisory locks of the review order, before
/// only the saved record rows of step 9, and are held until the transaction ends. Outside a transaction the caller opens one: an advisory transaction lock taken
/// there would end with its own statement.
///
/// For `observation` only two paths take it: an import of a printed report, before it locks the first result that it
/// may cite or confirm, and the withdrawal of such a report (`retract.rs` in `ownhealth-ingest-structured`). Each locks
/// several results in an order of its own. A correction, an accept and an entry by hand take no turn here.
pub async fn lock_record_writers(conn: &mut PgConnection, profile: Uuid, tables: &[&str]) -> Result<()> {
    if tables.is_empty() {
        return Ok(());
    }
    let mut set = LockSet::new();
    for table in tables {
        set.writers.insert((profile, (*table).to_owned()));
    }
    set.acquire(conn).await?;
    Ok(())
}

/// Whether this transaction holds the export key of `profile`'s `kind` exports. Reads the server's
/// lock table, so it answers in release builds too, where no order is recorded.
pub async fn holds_export(conn: &mut PgConnection, profile: Uuid, kind: &str) -> Result<bool> {
    // An advisory lock on one bigint key shows its high half as `classid` and its low half as `objid`.
    let held = sqlx::query_scalar(
        "select exists (select 1 from pg_catalog.pg_locks where locktype = 'advisory' \
         and pid = pg_catalog.pg_backend_pid() and granted and mode = 'ExclusiveLock' and objsubid = 1 \
         and ((classid::bigint << 32) | objid::bigint) = pg_catalog.hashtextextended($1, 0))",
    )
    .bind(export_key(profile, kind))
    .fetch_one(conn)
    .await?;
    Ok(held)
}

/// The lock an upload of `sha256` for `profile` takes shared, as does a move that stores the bytes for
/// that profile; a removal of that profile's copy takes it exclusively (`blobs::claim`).
pub async fn lock_blob(conn: &mut PgConnection, profile: Uuid, sha256: &str, mode: BlobMode) -> Result<()> {
    LockSet::new().blob(profile, sha256, mode).acquire(conn).await?;
    Ok(())
}

/// The shared claim of a file taken after rows, out of the order, without waiting: false, holding
/// nothing more, when another transaction claims the file exclusively. Only for the imaging report
/// filing (`documents::create_document_on_locked_profile`), which holds its study row and then files a
/// report it has just read. A lock that never waits closes no cycle, so the order check is off; the
/// lock is still recorded, and like every claim it makes later profile and grant locks `NOWAIT` ones.
pub async fn try_shared_blob_out_of_order(conn: &mut PgConnection, profile: Uuid, sha256: &str) -> Result<bool> {
    require_transaction(conn)?;
    let order = if cfg!(debug_assertions) {
        Some(HeldOrder::read(&mut *conn, Check::Off).await?)
    } else {
        None
    };
    let taken: bool = sqlx::query_scalar(
        "select case when pg_try_advisory_xact_lock_shared(hashtextextended($1, 0)) \
         then pg_catalog.set_config($2, 'on', true) is not null else false end",
    )
    .bind(blob_key(profile, sha256))
    .bind(CLAIM_SETTING)
    .fetch_one(&mut *conn)
    .await?;
    if taken && let Some(mut order) = order {
        order.record(Rank::Blob(profile, sha256.to_ascii_lowercase()), BlobMode::Shared as u8);
        order.write(&mut *conn).await?;
    }
    Ok(taken)
}

const COPY_KEY: &str = "ownhealth.blob_copy";

async fn removal_side(conn: &mut PgConnection, wait: bool) -> Result<bool> {
    if wait {
        sqlx::query("select pg_catalog.pg_advisory_xact_lock_shared(pg_catalog.hashtext($1))")
            .bind(COPY_KEY)
            .execute(conn)
            .await?;
        return Ok(true);
    }
    Ok(
        sqlx::query_scalar("select pg_catalog.pg_try_advisory_xact_lock_shared(pg_catalog.hashtext($1))")
            .bind(COPY_KEY)
            .fetch_one(conn)
            .await?,
    )
}

/// The backup side of the copy lock, on `conn`'s session: it waits for the removals in progress, then
/// keeps every new one out until [`end_copy`] or until the session ends.
pub async fn hold_for_copy(conn: &mut PgConnection) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("select pg_catalog.pg_advisory_lock(pg_catalog.hashtext($1))")
        .bind(COPY_KEY)
        .execute(conn)
        .await?;
    Ok(())
}

/// Let removals run again after [`hold_for_copy`].
pub async fn end_copy(conn: &mut PgConnection) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("select pg_catalog.pg_advisory_unlock(pg_catalog.hashtext($1))")
        .bind(COPY_KEY)
        .execute(conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn a_set_covers_a_weaker_or_smaller_set_only() {
        let mut held = LockSet::new();
        held.profile(id(1), RowMode::NoKeyUpdate)
            .document(id(5), RowMode::Update)
            .blob(id(1), "AB", BlobMode::Exclusive);
        let mut weaker = LockSet::new();
        weaker
            .profile(id(1), RowMode::Share)
            .document(id(5), RowMode::KeyShare)
            .blob(id(1), "ab", BlobMode::Shared);
        assert!(held.covers(&weaker));
        assert!(!weaker.covers(&held));
        let mut grown = weaker.clone();
        grown.document(id(6), RowMode::KeyShare);
        assert!(!held.covers(&grown));
        held.merge(&grown);
        assert!(held.covers(&grown));
        assert_eq!(
            held.documents[&id(5)],
            RowMode::Update,
            "a merge keeps the stronger mode"
        );
    }

    #[test]
    fn grants_of_several_users_on_one_profile_all_stay_in_the_set() {
        let mut first = LockSet::new();
        first.profile_with_grant(id(1), RowMode::Share, id(8));
        let mut second = LockSet::new();
        second.profile_with_grant(id(1), RowMode::Share, id(9));
        let mut both = first.clone();
        both.merge(&second);
        assert!(both.covers(&first) && both.covers(&second));
        assert!(!first.covers(&second), "one user's grant does not cover another's");
        assert_eq!(both.profiles[&id(1)].grants, BTreeSet::from([id(8), id(9)]));
    }

    #[test]
    fn the_order_check_refuses_going_back_below_a_held_row_unless_the_lock_is_held() {
        let mut order = HeldOrder {
            held: BTreeMap::new(),
            changed: false,
            check: Check::Plan,
            refused: false,
        };
        // before any row, a profile and then a file
        order
            .take(Rank::Profile(id(2), None), RowMode::Share as u8)
            .expect("no row is held yet");
        order
            .take(Rank::Blob(id(5), "ff".into()), BlobMode::Shared as u8)
            .expect("a file after a profile");
        order
            .take(Rank::Row(Step::Document, id(1)), RowMode::Update as u8)
            .expect("the order allows it");
        // taken again, in the same or a weaker mode: held already
        order
            .take(Rank::Profile(id(2), None), RowMode::KeyShare as u8)
            .expect("the order allows it");
        order
            .take(Rank::Row(Step::Document, id(1)), RowMode::Share as u8)
            .expect("the order allows it");
        // after a document: another profile, a stronger mode of a held profile, a file
        for (rank, mode) in [
            (Rank::Profile(id(3), None), RowMode::Share),
            (Rank::Profile(id(2), None), RowMode::NoKeyUpdate),
            (Rank::Blob(id(2), "ab".into()), RowMode::KeyShare),
        ] {
            let refused = order.take(rank.clone(), mode as u8);
            assert!(refused.is_err(), "{rank:?} should be refused");
        }
        // another document, lower in id: the same kind, sorted by the plan that takes it
        order
            .take(Rank::Row(Step::Document, id(0)), RowMode::Update as u8)
            .expect("rows of one kind are left to their plan");
        order
            .take(Rank::Row(Step::CandidateRow, id(1)), RowMode::Update as u8)
            .expect("the order allows it");
        let refused = order.take(Rank::Row(Step::Document, id(9)), RowMode::Update as u8);
        assert!(refused.is_err(), "a document after a candidate row should be refused");
        order
            .take(Rank::Row(Step::ReviewItem, id(1)), RowMode::Update as u8)
            .expect("the order allows it");
        order
            .take(Rank::Row(Step::CandidateRow, id(0)), RowMode::Update as u8)
            .expect("a review item leaves what follows to the next decision");
        // a single helper after a row, in a transaction that claims no file: its file locks are refused,
        // its profile and export locks recorded
        order.held.remove(&Rank::Blob(id(5), "ff".into()));
        order.check = Check::Helper;
        let refused = order.take(Rank::Blob(id(7), "cd".into()), BlobMode::Shared as u8);
        assert!(refused.is_err(), "a helper's file lock after a row should be refused");
        assert!(order.take(Rank::Copy, 0).is_err(), "so should its copy lock");
        assert!(
            order.refused && !order.held.contains_key(&Rank::Copy),
            "a refused lock is marked refused and never recorded"
        );
        order
            .take(Rank::Profile(id(8), Some(id(9))), RowMode::Share as u8)
            .expect("a helper's grant lock is recorded, not refused");
        order
            .take(Rank::Export(id(8), "cgm_csv".into()), 0)
            .expect("a helper's export lock is recorded, not refused");
        // the profile gate: a file of a profile held for no key update passes after a row
        order
            .take(Rank::Profile(id(7), None), RowMode::NoKeyUpdate as u8)
            .expect("a helper's profile lock is recorded, not refused");
        order
            .take(Rank::Blob(id(7), "cd".into()), BlobMode::Shared as u8)
            .expect("the profile gate is open");
        order.check = Check::Off;
        order
            .take(Rank::Blob(id(6), "cd".into()), BlobMode::Shared as u8)
            .expect("an acquisition out of order on purpose is recorded");
        // an exclusive file lock: under its profile row in share mode or stronger, or bare and alone
        let fresh = |check| HeldOrder {
            held: BTreeMap::new(),
            changed: false,
            check,
            refused: false,
        };
        let mut bare = fresh(Check::Helper);
        bare.take(Rank::Copy, 0).expect("nothing is held yet");
        bare.take(Rank::Blob(id(4), "ee".into()), BlobMode::Exclusive as u8)
            .expect("a bare exclusive file lock after the copy lock alone");
        let refused = bare.take(Rank::Profile(id(4), None), RowMode::Share as u8);
        assert!(refused.is_err(), "no lock may follow a bare exclusive file lock");
        let mut keyed = fresh(Check::Helper);
        keyed
            .take(Rank::Profile(id(4), None), RowMode::KeyShare as u8)
            .expect("nothing is held yet");
        let refused = keyed.take(Rank::Blob(id(4), "ee".into()), BlobMode::Exclusive as u8);
        assert!(
            refused.is_err(),
            "a key-share profile row makes it neither gated nor alone"
        );
        keyed
            .take(Rank::Profile(id(4), None), RowMode::Share as u8)
            .expect("no row is held yet");
        keyed
            .take(Rank::Blob(id(4), "ee".into()), BlobMode::Exclusive as u8)
            .expect("its profile is held in share mode");
        keyed
            .take(Rank::Row(Step::Document, id(4)), RowMode::Update as u8)
            .expect("a gated exclusive file lock leaves the order open");
        for rank in order.held.keys() {
            assert_eq!(Rank::parse(&rank.key()).as_ref(), Some(rank), "{}", rank.key());
        }
        for rank in [
            Rank::Profile(id(2), Some(id(9))),
            Rank::Export(id(2), "cgm_csv".into()),
            Rank::Mail(id(4)),
            Rank::Copy,
            Rank::Blob(id(2), "ab".into()),
            Rank::Row(Step::QuarantineItem, id(3)),
            Rank::Writer(id(2), "medication_statement".into()),
        ] {
            assert_eq!(Rank::parse(&rank.key()), Some(rank));
        }
    }

    #[test]
    fn a_record_writer_lock_is_the_last_of_the_order() {
        for check in [Check::Plan, Check::Helper] {
            let mut order = HeldOrder {
                held: BTreeMap::new(),
                changed: false,
                check,
                refused: false,
            };
            order
                .take(Rank::Profile(id(1), None), RowMode::Share as u8)
                .expect("nothing is held yet");
            order
                .take(Rank::Row(Step::Document, id(5)), RowMode::Update as u8)
                .expect("a document after its profile");
            order
                .take(Rank::Row(Step::ReviewItem, id(6)), RowMode::Update as u8)
                .expect("a review item after the document");
            order
                .take(Rank::Writer(id(1), "condition".into()), 0)
                .expect("a record writer lock after every row");
            assert!(
                Rank::Writer(id(1), "condition".into()).tier() > Rank::Row(Step::QuarantineItem, id(1)).tier(),
                "the writer locks rank after every row"
            );
        }
    }

    #[test]
    fn a_file_claim_ranks_after_export_keys_and_mail_keys_and_lets_profiles_through() {
        let fresh = |check| HeldOrder {
            held: BTreeMap::new(),
            changed: false,
            check,
            refused: false,
        };
        for check in [Check::Plan, Check::Helper] {
            let mut order = fresh(check);
            order
                .take(Rank::Profile(id(1), None), RowMode::Share as u8)
                .expect("nothing is held yet");
            order
                .take(Rank::Export(id(1), "garmin".into()), 0)
                .expect("an export key after its profile");
            order
                .take(Rank::Blob(id(1), "aa".into()), BlobMode::Shared as u8)
                .expect("a file claim after the export key");
            // held already, in that mode or a stronger one: nothing to wait for
            order
                .take(Rank::Export(id(1), "garmin".into()), 0)
                .expect("the export key is held");
            order
                .take(Rank::Profile(id(1), None), RowMode::KeyShare as u8)
                .expect("the profile is held in a stronger mode");
            for (rank, mode) in [
                (Rank::Export(id(1), "strava".into()), 0),
                (Rank::Export(id(2), "garmin".into()), 0),
                (Rank::Mail(id(3)), 0),
                (Rank::Copy, CopyLock::Wait as u8),
            ] {
                let refused = order.take(rank.clone(), mode);
                assert!(
                    refused.is_err(),
                    "{check:?}: {rank:?} after a file claim should be refused"
                );
            }
            assert!(order.refused, "a refused lock marks the acquisition refused");
            order.refused = false;
            // a new profile, a stronger mode of a held one, or a grant after a claim: taken with NOWAIT, so
            // the order check lets each one through (`review_lock_order` checks that none waits)
            for (rank, mode) in [
                (Rank::Profile(id(2), None), RowMode::Share as u8),
                (Rank::Profile(id(1), None), RowMode::NoKeyUpdate as u8),
                (Rank::Profile(id(1), None), RowMode::Update as u8),
                (Rank::Profile(id(1), Some(id(9))), RowMode::Share as u8),
            ] {
                order
                    .take(rank.clone(), mode)
                    .unwrap_or_else(|e| panic!("{check:?}: {rank:?} after a file claim: {e}"));
            }
            assert!(!order.refused, "no lock of the second group was refused");
            order
                .take(Rank::Profile(id(1), None), RowMode::Share as u8)
                .expect("the profile is held in that mode already");
            order
                .take(Rank::Copy, CopyLock::Try as u8)
                .expect("a copy lock taken with a try never waits");
            order
                .take(Rank::Plain("aa".into()), BlobMode::Shared as u8)
                .expect("a plain-copy claim after the file claim");
            order
                .take(Rank::Blob(id(2), "bb".into()), BlobMode::Shared as u8)
                .expect("another file claim: one tier, sorted by the plan that takes it");
            order
                .take(Rank::Row(Step::Document, id(1)), RowMode::Update as u8)
                .expect("rows come after file claims");
        }
        let mut off = fresh(Check::Off);
        off.take(Rank::Blob(id(1), "aa".into()), BlobMode::Shared as u8)
            .expect("nothing is held yet");
        off.take(Rank::Export(id(1), "garmin".into()), 0)
            .expect("an acquisition out of order on purpose is recorded, never refused");
    }

    #[test]
    fn a_grant_or_a_waiting_copy_lock_is_covered_only_when_held() {
        let mut plain = LockSet::new();
        plain.profile(id(1), RowMode::Share).copy(CopyLock::Try);
        let mut granted = LockSet::new();
        granted
            .profile_with_grant(id(1), RowMode::Share, id(9))
            .copy(CopyLock::Wait);
        assert!(!plain.covers(&granted));
        assert!(granted.covers(&plain));
    }
}
