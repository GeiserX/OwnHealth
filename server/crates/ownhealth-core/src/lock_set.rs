//! The one way a write path takes the locks of the review lock order: gather the rows it will touch,
//! lock them in the global order, read them again under the locks, and retry with what that read found
//! when it changed. Only then does the path write. Every statement that takes one of these locks lives in
//! this file; `tests/review_lock_guard.rs` in the `ownhealth` crate fails when another file takes one.
//!
//! | Step | Lock |
//! | --- | --- |
//! | 0 | A path's own turn, first on paths that take it: the Orthanc study advisory lock by StudyInstanceUID (`orthanc.rs`), a connector pull's `source.pull` key, an Open Wearables user's key |
//! | 1 | Profiles in ascending UUID order, each in the strongest mode needed, then the callers' grants on it |
//! | 2 | Export advisory locks, by profile and kind, then the mail-move advisory locks of released mails, by mail id |
//! | 3 | The shared side of the blob copy lock, then blob advisory locks by profile and hash, then document rows by id |
//! | 4 | `imaging_import` rows, then `candidate_row` rows, by id |
//! | 5 | Dependent rows by id: `source`, `genome_dataset`, then `imaging_study` |
//! | 6 | Review items by id; a staged transfer after its proposal (`documents::import_transfer`) |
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
//! Profile deletion locks the profile exclusively before any dependent rows. Its foreign-key passes can
//! then visit those tables in another order.
//!
//! In a debug build, [`LockSet::acquire`] also checks the order across calls: it records each lock it
//! takes in a transaction-local setting (`ownhealth.held_locks`, which a rollback to a savepoint undoes
//! together with the locks). A plan's set ([`lock_planned`]) is refused when the transaction already
//! holds a document, an imaging import or a candidate row of a later kind than one of its locks, unless
//! it holds that lock already in at least the mode asked: a profile, an export key or a file lock after
//! a document, or a document after a candidate row. Rows of one table that two plans
//! take one after the other are not refused: each plan sorts its own, and a ClinVar diff locks the
//! earlier alerts of each variant in turn under its dataset lock. So a path that runs a second plan
//! after it locked rows fails its tests instead of deadlocking once in production. A single helper
//! lock (`lock_blob`, `lock_profile`, a set acquired directly) is recorded but not refused: filing
//! several documents in one transaction, or an import that files its readings document after it locked
//! its export, takes such locks one after another, an order older than this check that the plans do not
//! cover yet. Source, dataset, study and review-item rows do not close the order either (see
//! `Rank::closes_the_order`).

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
/// checks for a duplicate takes it exclusively.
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
    documents: BTreeMap<Uuid, RowMode>,
    imaging_imports: BTreeMap<Uuid, RowMode>,
    candidate_rows: BTreeSet<Uuid>,
    sources: BTreeMap<Uuid, RowMode>,
    datasets: BTreeSet<Uuid>,
    studies: BTreeSet<Uuid>,
    review_items: BTreeSet<Uuid>,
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

    pub fn blob(&mut self, profile: Uuid, sha256: &str, mode: BlobMode) -> &mut Self {
        stronger(&mut self.blobs, (profile, sha256.to_ascii_lowercase()), mode);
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

    /// The documents of the set, in lock order.
    pub fn documents(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.documents.keys().copied()
    }

    /// The blob locks of the set, by (profile, lowercase hash), in lock order.
    pub fn blobs(&self) -> impl Iterator<Item = (Uuid, &str)> + '_ {
        self.blobs.keys().map(|(profile, sha)| (*profile, sha.as_str()))
    }

    /// The imaging studies of the set, in lock order.
    pub fn studies(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.studies.iter().copied()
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
            && covered(&self.documents, &other.documents)
            && covered(&self.imaging_imports, &other.imaging_imports)
            && other.candidate_rows.is_subset(&self.candidate_rows)
            && covered(&self.sources, &other.sources)
            && other.datasets.is_subset(&self.datasets)
            && other.studies.is_subset(&self.studies)
            && other.review_items.is_subset(&self.review_items)
    }

    /// Take every lock of the set in the global order, in `conn`'s open transaction. Outside one, each
    /// lock ends with its statement. Locks this transaction already holds are taken again at once. Stops
    /// after a refused [`CopyLock::Try`] ([`Held::copy_free`]) and takes nothing after it. A debug build
    /// records the locks for the order check of later plans (see the module notes).
    pub async fn acquire(&self, conn: &mut PgConnection) -> Result<Held> {
        self.acquire_checked(conn, false).await
    }

    /// [`LockSet::acquire`] for a plan's attempt: a debug build refuses a set that goes back below a row
    /// the transaction holds.
    async fn acquire_checked(&self, conn: &mut PgConnection, enforce: bool) -> Result<Held> {
        let mut order = if cfg!(debug_assertions) {
            Some(HeldOrder::read(&mut *conn, enforce).await?)
        } else {
            None
        };
        let held = self.take(&mut *conn, order.as_mut()).await;
        if let Some(order) = order {
            // What was taken before an error stays held until the rollback that follows it.
            order.write(&mut *conn).await?;
        }
        held
    }

    async fn take(&self, conn: &mut PgConnection, mut order: Option<&mut HeldOrder>) -> Result<Held> {
        let mut note = |rank: Rank, mode: u8| match order.as_deref_mut() {
            Some(order) => order.take(rank, mode),
            None => Ok(()),
        };
        let mut held = Held::default();
        for (&id, lock) in &self.profiles {
            note(Rank::Profile(id, None), lock.mode as u8)?;
            let sql = match lock.mode {
                RowMode::KeyShare => "select id from profile where id = $1 for key share",
                RowMode::Share => "select id from profile where id = $1 for share",
                RowMode::NoKeyUpdate => "select id from profile where id = $1 for no key update",
                RowMode::Update => "select id from profile where id = $1 for update",
            };
            let found: Option<Uuid> = sqlx::query_scalar(sql).bind(id).fetch_optional(&mut *conn).await?;
            if found.is_none() {
                held.missing_profiles.insert(id);
                continue;
            }
            for &user in &lock.grants {
                note(Rank::Profile(id, Some(user)), 0)?;
                let grant: Option<i32> =
                    sqlx::query_scalar("select 1 from profile_grant where profile_id = $1 and user_id = $2 for share")
                        .bind(id)
                        .bind(user)
                        .fetch_optional(&mut *conn)
                        .await?;
                if grant.is_some() {
                    held.granted.insert((id, user));
                }
            }
        }
        for (profile, kind) in &self.exports {
            note(Rank::Export(*profile, kind.clone()), 0)?;
            sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(export_key(*profile, kind))
                .execute(&mut *conn)
                .await?;
        }
        for &mail in &self.mails {
            note(Rank::Mail(mail), 0)?;
            sqlx::query(
                "select pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtext('ownhealth.mail_move'), \
                 pg_catalog.hashtext($1::text))",
            )
            .bind(mail)
            .execute(&mut *conn)
            .await?;
        }
        if let Some(copy) = self.copy {
            if !removal_side(&mut *conn, copy == CopyLock::Wait).await? {
                held.copy_refused = true;
                return Ok(held);
            }
            note(Rank::Copy, 0)?;
        }
        for ((profile, sha), mode) in &self.blobs {
            note(Rank::Blob(*profile, sha.clone()), *mode as u8)?;
            let sql = match mode {
                BlobMode::Shared => "select pg_advisory_xact_lock_shared(hashtextextended($1, 0))",
                BlobMode::Exclusive => "select pg_advisory_xact_lock(hashtextextended($1, 0))",
            };
            sqlx::query(sql)
                .bind(blob_key(*profile, sha))
                .execute(&mut *conn)
                .await?;
        }
        let (candidates, datasets) = (updates(&self.candidate_rows), updates(&self.datasets));
        let (studies, items) = (updates(&self.studies), updates(&self.review_items));
        let rows: [(&'static str, Step, &BTreeMap<Uuid, RowMode>); 7] = [
            ("document", Step::Document, &self.documents),
            ("imaging_import", Step::ImagingImport, &self.imaging_imports),
            ("candidate_row", Step::CandidateRow, &candidates),
            ("source", Step::Source, &self.sources),
            ("genome_dataset", Step::Dataset, &datasets),
            ("imaging_study", Step::Study, &studies),
            ("review_item", Step::ReviewItem, &items),
        ];
        for (table, step, ids) in rows {
            for (&id, &mode) in ids {
                note(Rank::Row(step, id), mode as u8)?;
            }
            lock_rows(&mut *conn, table, ids).await?;
        }
        Ok(held)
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
    Row(Step, Uuid),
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
    /// blobs, then each row table in step order. Locks of one kind sort by id inside a plan.
    fn tier(&self) -> u8 {
        match self {
            Rank::Profile(..) => 0,
            Rank::Export(..) => 1,
            Rank::Mail(_) => 2,
            Rank::Copy => 3,
            Rank::Blob(..) => 4,
            Rank::Row(step, _) => 5 + *step as u8,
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
            Rank::Row(step, id) => format!("{step:?} {id}"),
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
            step => Rank::Row(
                match step {
                    "Document" => Step::Document,
                    "ImagingImport" => Step::ImagingImport,
                    "CandidateRow" => Step::CandidateRow,
                    "Source" => Step::Source,
                    "Dataset" => Step::Dataset,
                    "Study" => Step::Study,
                    "ReviewItem" => Step::ReviewItem,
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

/// The locks of the review order this transaction holds, as [`LockSet::acquire`] recorded them, with
/// the strength of each mode.
struct HeldOrder {
    held: BTreeMap<Rank, u8>,
    changed: bool,
    /// Refuse a lock that goes back below a held row (a plan's set), or only record it (a single helper).
    enforce: bool,
}

const HELD_SETTING: &str = "ownhealth.held_locks";

impl HeldOrder {
    async fn read(conn: &mut PgConnection, enforce: bool) -> Result<HeldOrder> {
        let text: Option<String> = sqlx::query_scalar("select pg_catalog.current_setting($1, true)")
            .bind(HELD_SETTING)
            .fetch_one(&mut *conn)
            .await?;
        let mut held = BTreeMap::new();
        for line in text.as_deref().unwrap_or_default().lines() {
            let parsed = line
                .rsplit_once('=')
                .and_then(|(key, mode)| Some((Rank::parse(key)?, mode.parse().ok()?)));
            let Some((rank, mode)) = parsed else {
                return Err(Error::Other(anyhow::anyhow!("unreadable held lock {line:?}")));
            };
            held.insert(rank, mode);
        }
        Ok(HeldOrder {
            held,
            changed: false,
            enforce,
        })
    }

    /// Record `rank` in `mode`, or refuse it when the transaction holds a row of a later kind and not this
    /// lock.
    fn take(&mut self, rank: Rank, mode: u8) -> Result<()> {
        if self.held.get(&rank).is_some_and(|held| *held >= mode) {
            return Ok(());
        }
        if self.enforce
            && let Some(last) = self.held.keys().rev().find(|held| held.closes_the_order())
            && last.tier() > rank.tier()
        {
            return Err(Error::Other(anyhow::anyhow!(
                "lock order: {} asked while this transaction holds {}",
                rank.key(),
                last.key()
            )));
        }
        self.held.insert(rank, mode);
        self.changed = true;
        Ok(())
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

/// Lock rows of `table` in id order, one statement for each run of rows that share a mode.
async fn lock_rows(conn: &mut PgConnection, table: &'static str, rows: &BTreeMap<Uuid, RowMode>) -> Result<()> {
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
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&run)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

fn blob_key(profile: Uuid, sha256: &str) -> String {
    format!("ownhealth.blob:{}:{}", profile.simple(), sha256.to_ascii_lowercase())
}

fn export_key(profile: Uuid, kind: &str) -> String {
    format!("ownhealth:exports:{kind}:{profile}")
}

/// What [`LockSet::acquire`] found while it locked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    missing_profiles: BTreeSet<Uuid>,
    granted: BTreeSet<(Uuid, Uuid)>,
    copy_refused: bool,
}

impl Held {
    /// False for a profile of the set that no longer exists.
    pub fn has_profile(&self, id: Uuid) -> bool {
        !self.missing_profiles.contains(&id)
    }

    /// Whether `user`'s grant on profile `id` exists (only for a profile locked with that grant).
    pub fn granted(&self, id: Uuid, user: Uuid) -> bool {
        self.granted.contains(&(id, user))
    }

    /// False when a backup copies the files and the set asked for [`CopyLock::Try`].
    pub fn copy_free(&self) -> bool {
        !self.copy_refused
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
    // holding only what the caller held before. Outside a transaction each attempt is a transaction of
    // its own and starts holding nothing; its locks end when it does.
    let Some((mut want, _)) = plan.gather(&mut *conn, None).await? else {
        return Ok(None);
    };
    for _ in 0..MAX_LOCK_ATTEMPTS {
        let mut attempt = conn.begin().await?;
        let held = want.acquire_checked(&mut attempt, true).await?;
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

/// Serialize import, replay, retraction and move for a profile's exports of this kind.
pub async fn lock_exports(conn: &mut PgConnection, profile: Uuid, kind: &str) -> Result<()> {
    LockSet::new().export(profile, kind).acquire(conn).await?;
    Ok(())
}

/// The lock an upload of `sha256` for `profile` takes shared, as does a move that stores the bytes for
/// that profile; a removal of that profile's copy takes it exclusively ([`lock_blob_removal`]).
pub async fn lock_blob(conn: &mut PgConnection, profile: Uuid, sha256: &str, mode: BlobMode) -> Result<()> {
    LockSet::new().blob(profile, sha256, mode).acquire(conn).await?;
    Ok(())
}

/// The locks a removal of `profile`'s copy of `sha256` takes, in the one order every removal uses: the
/// shared side of the copy lock (waiting while a backup copies the files), then the blob lock
/// exclusively. Taking them the other way round can wait in a cycle with a backup that waits for
/// another removal.
pub async fn lock_blob_removal(conn: &mut PgConnection, profile: Uuid, sha256: &str, wait: bool) -> Result<bool> {
    let held = LockSet::new()
        .copy(if wait { CopyLock::Wait } else { CopyLock::Try })
        .blob(profile, sha256, BlobMode::Exclusive)
        .acquire(conn)
        .await?;
    Ok(held.copy_free())
}

/// The shared side of the copy lock alone, for removals of whole folders.
pub async fn removal_lock(conn: &mut PgConnection, wait: bool) -> Result<bool> {
    let held = LockSet::new()
        .copy(if wait { CopyLock::Wait } else { CopyLock::Try })
        .acquire(conn)
        .await?;
    Ok(held.copy_free())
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
            enforce: true,
        };
        // before any row, files and profiles taken one after another are left to the plans
        order
            .take(Rank::Blob(id(5), "ff".into()), BlobMode::Shared as u8)
            .expect("no row is held yet");
        order
            .take(Rank::Profile(id(2), None), RowMode::Share as u8)
            .expect("no row is held yet");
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
        for rank in order.held.keys() {
            assert_eq!(Rank::parse(&rank.key()).as_ref(), Some(rank), "{}", rank.key());
        }
        for rank in [
            Rank::Profile(id(2), Some(id(9))),
            Rank::Export(id(2), "cgm_csv".into()),
            Rank::Mail(id(4)),
            Rank::Copy,
            Rank::Blob(id(2), "ab".into()),
        ] {
            assert_eq!(Rank::parse(&rank.key()), Some(rank));
        }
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
