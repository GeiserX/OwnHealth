//! Content-addressed immutable blob store on disk. The plaintext sha256 of the bytes is a blob's
//! identity everywhere (document rows, provenance, the export manifest, state_hash); where the bytes
//! sit is this module's business.
//!
//! Two layouts, read side by side:
//!
//! - plain: `blobs/sha256/ab/cd/<sha256 hex>`, the layout of `ownhealth/blobs.py`, so a 0.1.1 data
//!   directory is read as it is. Reference data stays here.
//! - sealed (slice 46): a profile's own files, `blobs/enc/<profile id>/ab/cd/<address>`, where the
//!   address is an HMAC of the sha256 under the profile's key and the file is encrypted under it
//!   (`keys.rs`), and a pending item's files (a held mail, a document with no profile yet) the same
//!   way under the item's own key, `blobs/pending/<item id>/ab/cd/<address>`. A store with a keyring
//!   writes every profile and pending blob this way.
//!
//! A read for a profile or an item tries its sealed copy first, then the plain one, so an install that
//! upgrades keeps every older file. A store that seals hashes such a plain file before it serves it
//! for a profile or an item (once per process while the file stays the same, and at each read in the
//! two seconds after a change), so a file planted at the plain path never stands in for a sealed one. A
//! sealed folder whose key is gone (a deleted profile, a settled item) is removed by
//! [`BlobStore::sweep_unkeyed`].
//!
//! A backup copies the files after its database snapshot, so a file a row of that snapshot names must
//! stay until the copy has it. The backup holds the copy lock ([`hold_for_copy`]) from before the
//! snapshot until its copy ends; every removal of a file that such a row may name takes the other side
//! of it with a try ([`claim`], [`claim_folders`]), and leaves the file for later while a backup holds
//! it. A file is unlinked only under its removal claim, and a writer claims the bytes it lands until
//! its rows commit ([`claim`]). The same bytes stored twice for one owner are kept once; two profiles
//! that store the same bytes each get their own sealed copy. A blob is never modified after it lands.
//! Access control lives on the rows that reference a hash (document, genome_dataset); a hash on its
//! own grants nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, ReadBuf};
use uuid::Uuid;

use crate::keys::{Dek, HEADER, Kek, KeyError, Keyring, RECORD, SealedReader, Sealer, Slot};
use crate::storage::Volume;

const CHUNK: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    /// The file is not stored. The error names no hash: a sealed file's name hides its sha256, and
    /// neither a person nor a log line should see it.
    #[error("a stored file is missing")]
    NotFound,
    #[error("not a sha256 hex digest")]
    BadHash,
    #[error("not a plain file name: {0:?}")]
    BadName(String),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// What a caller hears when a stored file is gone. The REST layer answers it with its own code,
/// `blob_missing` (HTTP 404), so a page says it in the person's language.
pub const MISSING_FILE: &str = "A stored file is missing.";

impl From<BlobError> for crate::Error {
    fn from(e: BlobError) -> Self {
        match e {
            BlobError::NotFound => crate::Error::NotFound(MISSING_FILE.into()),
            BlobError::BadHash => crate::Error::Invalid("not a sha256 hex digest".into()),
            BlobError::BadName(n) => crate::Error::Invalid(format!("not a plain file name: {n:?}")),
            BlobError::Key(k) => k.into(),
            BlobError::Io(e) => crate::Error::Io(e),
        }
    }
}

/// Whose bytes a read or a write is for. Every call names it, so the store can pick the key and the
/// S3 backend the prefix without changing a caller. `Profile` and `Pending` bytes are sealed, each
/// under its own key; `Reference` bytes use the plain layout. Access control stays on the rows that
/// reference a hash: an owner here grants nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BlobOwner {
    /// A profile's own data.
    Profile(Uuid),
    /// Bytes that arrived but have no profile yet, under the id of the item that holds them: a held
    /// mail's `quarantine_item.id`, a document's id while it has no profile.
    Pending(Uuid),
    /// Reference data nobody owns.
    Reference,
}

impl BlobOwner {
    /// The owner of a document's bytes: its profile, or the document itself while it has none.
    pub fn of_document(profile_id: Option<Uuid>, document_id: Uuid) -> BlobOwner {
        profile_id.map_or(BlobOwner::Pending(document_id), BlobOwner::Profile)
    }

    /// The owner of an inbox item's raw bytes (`source_item.blob_sha256`): the profile it was filed
    /// to, else the held mail it is, else nobody (rows from before slice 46, in the plain layout). The
    /// backup reads the owner of every referenced row this way (`ownhealth_ops` `referenced_blobs`).
    pub fn of_item(profile_id: Option<Uuid>, quarantine_id: Option<Uuid>) -> BlobOwner {
        match (profile_id, quarantine_id) {
            (Some(p), _) => BlobOwner::Profile(p),
            (None, Some(q)) => BlobOwner::Pending(q),
            (None, None) => BlobOwner::Reference,
        }
    }

    /// The key this owner's bytes are sealed under, if any.
    pub fn slot(self) -> Option<Slot> {
        match self {
            BlobOwner::Profile(p) => Some(Slot::Profile(p)),
            BlobOwner::Pending(i) => Some(Slot::Pending(i)),
            BlobOwner::Reference => None,
        }
    }

    /// The id this owner's files stand under in [`RestoreLosses`]: the profile, the item, or the nil
    /// id for a file nobody owns.
    pub fn loss_id(self) -> Uuid {
        self.slot().map_or(Uuid::nil(), Slot::id)
    }
}

/// A blob as a file on local disk, for readers that need a path (SQLite, zip). The path is good
/// while this value lives, so keep it for as long as any reader opened from the path is in use. In
/// the plain layout it is the stored file itself, in a store that seals a hard link to it in the
/// store's tmp folder (`ownhealth seal-legacy` may remove the stored file while a reader still opens
/// the path; the link keeps the bytes). A sealed blob is decrypted into a file of the tmp folder,
/// readable by this user only. A file in the tmp folder is removed when this drops (`sweep_tmp`
/// removes one a killed process left), and holds a lock on its file while it lives, so the sweep of
/// any process leaves it alone however long a reader takes.
#[derive(Debug)]
#[must_use = "the path is good only while the LocalCopy lives"]
pub struct LocalCopy(Arc<CopyFile>);

#[derive(Debug)]
struct CopyFile {
    path: PathBuf,
    temporary: bool,
    /// The copy's own handle, locked while the copy lives.
    held: Option<File>,
}

impl LocalCopy {
    pub fn path(&self) -> &Path {
        &self.0.path
    }
}

impl Drop for CopyFile {
    fn drop(&mut self) {
        if self.temporary {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The sha256 hex of `data`: the name its plaintext has in the store, for a writer that claims bytes
/// before it stages them.
pub fn sha256_of(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// A sha256 given as hex (any case) or as 32 raw bytes, normalised to lowercase hex.
pub fn sha256_hex(value: &str) -> Result<String, BlobError> {
    let v = value.to_ascii_lowercase();
    if v.len() != 64 || !v.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(BlobError::BadHash);
    }
    Ok(v)
}

/// The 32 bytes of a hex digest (the `bytea` columns hold these).
pub fn sha256_hex_to_bytes(h: &str) -> Result<Vec<u8>, BlobError> {
    hex::decode(sha256_hex(h)?).map_err(|_| BlobError::BadHash)
}

fn sha_array(h: &str) -> Result<[u8; 32], BlobError> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(sha256_hex(h)?, &mut out).map_err(|_| BlobError::BadHash)?;
    Ok(out)
}

/// The bytes of a blob, from either layout, with seeks.
#[derive(Debug)]
pub enum BlobReader {
    Plain(File),
    Sealed(Box<SealedReader<File>>),
}

impl BlobReader {
    /// The plaintext size.
    pub fn len(&self) -> io::Result<u64> {
        match self {
            BlobReader::Plain(f) => Ok(f.metadata()?.len()),
            BlobReader::Sealed(r) => Ok(r.len()),
        }
    }

    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }
}

impl Read for BlobReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            BlobReader::Plain(f) => f.read(buf),
            BlobReader::Sealed(r) => r.read(buf),
        }
    }
}

impl Seek for BlobReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match self {
            BlobReader::Plain(f) => f.seek(to),
            BlobReader::Sealed(r) => r.seek(to),
        }
    }
}

/// A sealed blob streamed to an async caller: a blocking task decrypts, this end hands the bytes on.
/// A record that fails its check ends the stream with that error, never with short bytes.
struct SealedStream {
    rx: tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>,
    buf: Vec<u8>,
    at: usize,
}

impl AsyncRead for SealedStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, out: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        loop {
            if self.at < self.buf.len() {
                let n = out.remaining().min(self.buf.len() - self.at);
                let at = self.at;
                out.put_slice(&self.buf[at..at + n]);
                self.at += n;
                return Poll::Ready(Ok(()));
            }
            match self.rx.poll_recv(cx) {
                Poll::Ready(Some(Ok(next))) => {
                    self.buf = next;
                    self.at = 0;
                }
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(e)),
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// The plaintext of one sealed file, fed in any pieces: hashes it and seals it record by record. A
/// full record is held back until more bytes come, so the last record is always the one sealed last.
struct Sealing {
    sealer: Sealer,
    digest: Sha256,
    size: u64,
    pending: Vec<u8>,
}

/// What [`Sealing::finish`] gives: the last record, the header, the plaintext's sha256 and size.
type Tail = (Vec<u8>, [u8; HEADER], [u8; 32], u64);

impl Sealing {
    fn new(dek: &Dek, profile: Uuid) -> Sealing {
        Sealing {
            sealer: Sealer::new(dek, profile),
            digest: Sha256::new(),
            size: 0,
            pending: Vec::with_capacity(2 * RECORD),
        }
    }

    /// Records ready to write after `data`.
    fn feed(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        self.digest.update(data);
        self.size += data.len() as u64;
        self.pending.extend_from_slice(data);
        let mut out = Vec::new();
        let mut used = 0;
        while self.pending.len() - used > RECORD {
            out.extend(self.sealer.seal(&self.pending[used..used + RECORD], false)?);
            used += RECORD;
        }
        self.pending.drain(..used);
        Ok(out)
    }

    /// The last record, the header to write at offset 0, and the sha256 and size of the plaintext.
    fn finish(mut self) -> io::Result<Tail> {
        let last = self.sealer.seal(&self.pending, true)?;
        let sha: [u8; 32] = self.digest.finalize().into();
        Ok((last, self.sealer.header(&sha), sha, self.size))
    }
}

/// Where blobs live is this module's business: no caller gets a raw path or the store's root, so the
/// S3 backend can change the layout without touching callers. `tests/blob_paths.rs` holds the rest of
/// the code to that.
#[derive(Debug, Clone)]
pub struct BlobStore {
    root: PathBuf,
    keys: Option<Arc<Keyring>>,
    /// Plain files this process read for a profile and found to hash to their name, by sha256 and by
    /// what changes when the file does ([`stamp`]).
    checked: Arc<Mutex<HashMap<String, Stamp>>>,
    /// Reuse a live link across readers of the same inode. The last reader still removes it.
    plain_links: Arc<Mutex<HashMap<PathBuf, Weak<CopyFile>>>>,
    #[cfg(any(test, feature = "testing"))]
    probe: Option<crate::storage::Probe>,
    #[cfg(any(test, feature = "testing"))]
    fault: Option<(Step, i32)>,
}

/// A step of the store that touches the disk, for a test that makes it fail
/// (`BlobStore::failing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Bytes go into the tmp folder.
    Stage,
    /// A staged file goes to its place.
    Land,
    /// A stored file is opened.
    Read,
}

/// What changes when a file is rewritten or replaced: device, inode, length, and the modification
/// and change times in nanoseconds (a change time cannot be set back by hand).
type Stamp = (u64, u64, u64, i128, i128);

#[cfg(unix)]
fn stamp(meta: &fs::Metadata) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let ns = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
    let changed = ns(meta.ctime(), meta.ctime_nsec());
    #[cfg(test)]
    let changed = FILE_CLOCK.with(std::cell::Cell::get).map_or(changed, |(at, _)| at);
    Some((
        meta.dev(),
        meta.ino(),
        meta.len(),
        ns(meta.mtime(), meta.mtime_nsec()),
        changed,
    ))
}

/// Without a change time, every read hashes the file again.
#[cfg(not(unix))]
fn stamp(_meta: &fs::Metadata) -> Option<Stamp> {
    None
}

/// How old the change time of a file must be, in nanoseconds, before its [`Stamp`] is kept. A file
/// system moves its clock in steps, of a few milliseconds up to two seconds. Two changes in one step
/// get the same change time, so the stamp of a file that changed just now can also be the stamp of its
/// next change.
const STAMP_SETTLES: i128 = 2_000_000_000;

/// True when a write from now on gives the file another stamp than `st`. Ask before the file is read.
/// This holds while the file system's clock follows the system clock. It does not hold for a server
/// whose clock runs more than two seconds behind, after a clock that was set back later, or for writes
/// through a memory map, which can leave the change time as it is.
fn settled(st: &Stamp) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i128::try_from(d.as_nanos()).ok());
    #[cfg(test)]
    let now = FILE_CLOCK.with(std::cell::Cell::get).map_or(now, |(_, now)| Some(now));
    now.is_some_and(|now| now - st.4 >= STAMP_SETTLES)
}

#[cfg(test)]
thread_local! {
    // Files on this thread have this change time, and the clock shows this time (both in nanoseconds).
    static FILE_CLOCK: std::cell::Cell<Option<(i128, i128)>> = const { std::cell::Cell::new(None) };
}

/// Test support: every plain file [`BlobStore::checked_plain`] hashed in this process, with the name of
/// the thread that hashed it.
#[cfg(any(test, feature = "testing"))]
static PLAIN_HASHED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Test support: the names of the threads that hashed the plain file `sha256` before serving it for an
/// owner, so a test shows the hash never ran on an async runtime's own thread.
#[cfg(any(test, feature = "testing"))]
pub fn plain_hashed_on(sha256: &str) -> Vec<String> {
    let h = sha256.to_ascii_lowercase();
    PLAIN_HASHED
        .lock()
        .map(|seen| seen.iter().filter(|(s, _)| *s == h).map(|(_, t)| t.clone()).collect())
        .unwrap_or_default()
}

/// Remove a spool directory only while holding its `.lock` file's exclusive lock (a directory without
/// one, left by a crash before it was locked, goes too), and only while it is still older than
/// `older_than`. A directory whose request still holds the lock stays.
fn remove_dir_if_unlocked(dir: &Path, older_than: std::time::Duration) -> io::Result<bool> {
    let lock_path = dir.join(".lock");
    let _lock = match File::open(&lock_path) {
        Ok(f) => match f.try_lock() {
            Ok(()) => Some(f),
            Err(fs::TryLockError::WouldBlock) => return Ok(false),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let now = std::time::SystemTime::now();
    let still_old = meta
        .modified()
        .ok()
        .and_then(|m| now.duration_since(m).ok())
        .is_some_and(|a| a > older_than);
    if !still_old {
        return Ok(false);
    }
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Remove a temporary file only while holding its exclusive lock, verifying after locking that the path
/// still refers to the same inode and remains older than `older_than`. A file another handle holds locked
/// stays.
fn remove_if_unlocked(path: &Path, older_than: std::time::Duration) -> io::Result<bool> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(false),
        Err(fs::TryLockError::Error(e)) => return Err(e),
    }
    let locked_meta = file.metadata()?;
    let path_meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if locked_meta.dev() != path_meta.dev() || locked_meta.ino() != path_meta.ino() {
            return Ok(false);
        }
    }
    let now = std::time::SystemTime::now();
    let still_old = locked_meta
        .modified()
        .ok()
        .and_then(|m| now.duration_since(m).ok())
        .is_some_and(|a| a > older_than);
    if !still_old {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn tmp_name() -> String {
    let mut b = [0u8; 16];
    rand::fill(&mut b);
    hex::encode(b)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// A folder of the store and the folders that lead to it, where they are missing: other users never may write
/// them, whatever the umask, because a restore refuses a store that others may write ([`check_loss_dir`]). A
/// folder that exists keeps its mode.
fn make_folder(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o755);
    }
    builder.create(dir)
}

/// Whether a name exists, a broken link included.
fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
thread_local! {
    // Tests on this thread see every hard link fail, as on a filesystem without them.
    static NO_LINKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    // ... and, with this too, the stored file is removed first, as a racing `seal-legacy` would
    // after the reader opened it and before the bytes are hashed and copied.
    static SEALED_MEANWHILE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn link_file(path: &Path, link: &Path) -> io::Result<()> {
    #[cfg(test)]
    if NO_LINKS.with(std::cell::Cell::get) {
        if SEALED_MEANWHILE.with(std::cell::Cell::get) {
            fs::remove_file(path)?;
        }
        return Err(io::Error::new(io::ErrorKind::Unsupported, "no hard links in this test"));
    }
    fs::hard_link(path, link)
}

/// Create a private (0600) file at `path` that is already exclusively locked before its final name
/// becomes visible to [`BlobStore::sweep_tmp`]. The file starts as a fresh `.init-*` sibling,
/// then gets locked and atomically renamed into place.
pub fn create_locked_private(path: &Path) -> io::Result<File> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "temp path has no parent directory"))?;
    let staging = dir.join(format!(".init-{}", tmp_name()));
    let file = create_private(&staging)?;
    if let Err(e) = file.lock().and_then(|()| fs::rename(&staging, path)) {
        drop(file);
        let _ = fs::remove_file(&staging);
        return Err(e);
    }
    Ok(file)
}

/// A new file only this user may read, for spools and decrypted copies.
pub fn create_private(path: &Path) -> io::Result<File> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// A new spool file at a [`BlobStore::staging_path`], readable by this user only: an upload sits
/// there as plaintext until the store takes it.
pub async fn create_spool(path: &Path) -> io::Result<tokio::fs::File> {
    let mut o = tokio::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    o.mode(0o600);
    o.open(path).await
}

/// Where a read finds a blob.
enum Found {
    Plain(PathBuf),
    Sealed {
        path: PathBuf,
        dek: Arc<Dek>,
        slot: Slot,
        sha: [u8; 32],
    },
}

/// The folder of a slot's sealed files, under a store or a backup's blob tree.
fn slot_rel(slot: Slot) -> PathBuf {
    match slot {
        Slot::Profile(p) => Path::new("enc").join(p.simple().to_string()),
        Slot::Pending(i) => Path::new("pending").join(i.simple().to_string()),
    }
}

/// The key in a blob tree of the file `sha256` sealed under `dek` in `slot`: what a backup lists
/// for it when the key comes from the backup's own snapshot instead of the live store.
pub fn sealed_key(slot: Slot, dek: &Dek, sha256: &str) -> Result<String, BlobError> {
    Ok(slot_key(slot, &dek.address(&sha_array(sha256)?)))
}

/// The [`tree_files`] key of a slot's sealed file at `address`.
fn slot_key(slot: Slot, address: &str) -> String {
    match slot {
        Slot::Profile(p) => format!("{}/{address}", p.simple()),
        Slot::Pending(i) => format!("pending/{}/{address}", i.simple()),
    }
}

fn lock_error(e: sqlx::Error) -> BlobError {
    BlobError::Io(io::Error::other(e))
}

/// Hold the copy lock on `conn`'s own session, for a backup: it waits for the removals in progress,
/// then keeps every new one out until [`end_copy`] or until the session ends. Take it before the
/// database snapshot and end it once the blob files are copied.
pub async fn hold_for_copy(conn: &mut sqlx::PgConnection) -> Result<(), BlobError> {
    crate::lock_set::hold_for_copy(conn).await.map_err(lock_error)
}

/// Let removals run again after [`hold_for_copy`].
pub async fn end_copy(conn: &mut sqlx::PgConnection) -> Result<(), BlobError> {
    crate::lock_set::end_copy(conn).await.map_err(lock_error)
}

/// What a claim of some bytes is for ([`claim`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimMode {
    /// A writer whose rows will name the bytes. Held from before the bytes land or are found
    /// ([`store_claimed`], [`crate::arrive::arrive`]) until the transaction ends, on the owner's copy
    /// and on the plain copy. Writers never wait for each other, only for a removal of the same copy.
    Write,
    /// `Write`, holding the owner's copy exclusively: an upload that files documents of the bytes keeps
    /// every other writer of that copy out until it commits (`review_locks::lock_upload_profiles`).
    WriteAlone,
    /// A removal of the owner's copy, and of the plain copy when no writer of any owner claims it.
    /// Never waits for a backup: while one copies the files the answer is [`Claim::BackupCopying`].
    Remove,
    /// A removal for a deleted profile, or of a legacy plain file (owner [`BlobOwner::Reference`]). A
    /// deleted profile has no writer to wait for: a profile's writer holds its row in share mode
    /// (`Write` above), which the deletion took exclusively. So its copy is unlinked without a claim of
    /// its own, and the plain copy is claimed as in `Remove`.
    RemoveForgotten,
}

/// What [`claim`] holds until the transaction ends.
#[derive(Debug)]
pub enum Claimed {
    /// The write claim: what every writer of the bytes passes to the store ([`Claim`]).
    Write(Claim),
    Remove(Removal),
    /// A backup copies the files: nothing is held, and the removal runs again after the copy.
    BackupCopying,
}

/// The proof that this transaction claims some bytes for writing: the only value a writer of blob
/// bytes accepts ([`Staged::land`], [`BlobStore::write_reader`], [`BlobStore::write_bytes`],
/// [`BlobStore::write_file`], [`BlobStore::write_async`], [`BlobStore::rekey_claimed`]). It names each owner's copy
/// it covers, and a writer refuses bytes it does not name, so a write without a claim does not
/// compile and a write under another file's claim fails.
///
/// Only a lock acquisition that took the claim makes one: [`claim`] and its landing helpers
/// ([`land_claimed`], [`land_all_claimed`], [`store_claimed`], `arrive::store_bytes`), and a lock plan
/// whose acquisition took the copies (`review_locks::DocumentState::claim`, `review_locks::lock_upload`,
/// `import_transfer::StagedOriginal::lock`), each through [`Claim::of_held`]. The
/// locks live until the transaction ends.
///
/// A claim is not `Clone`: one value per acquisition, moved into the landing that uses it
/// ([`land_held`], [`land_all_claimed`]), so no copy of it outlives that landing. It carries no lifetime of its transaction: the
/// transaction is a `&mut PgConnection` the caller keeps writing through while it holds the claim, and a
/// borrow of it would stop those writes, and landing runs on a blocking thread that needs an owned
/// value. So keep it in the transaction that made it: a retry claims again.
///
/// [`Claim::unclaimed`] is the audited escape for a writer that holds no claim, with its reason.
/// `tests/blob_claims.rs` in the `ownhealth` crate fails when a call of it outside a test is not on its
/// list.
#[must_use = "a write claim is what lands the bytes: pass it to the writer"]
#[derive(Debug)]
pub struct Claim {
    covers: Covers,
}

#[derive(Debug)]
enum Covers {
    /// Each owner's copy of the bytes (lowercase hex) that this transaction claimed for writing.
    Claimed(BTreeSet<(BlobOwner, String)>),
    /// An audited writer that holds no claim, and why.
    Unclaimed(&'static str),
}

impl Claim {
    /// The escape for a writer that cannot hold a claim: a test, a seed of rows only it can see, a
    /// restore into a store nothing reads yet, bytes no row names. `reason` says which; every call
    /// outside a test is on the audited list of `tests/blob_claims.rs`.
    pub const fn unclaimed(reason: &'static str) -> Claim {
        Claim {
            covers: Covers::Unclaimed(reason),
        }
    }

    /// The claim of `pairs` that `held`, what this transaction's acquisition actually took, covers: a
    /// blob lock of each profile's or pending item's copy, and the plain-copy lock of every hash. Only
    /// [`crate::lock_set::LockSet::acquire`] and a lock plan make a [`crate::lock_set::Held`] that took
    /// locks, so a set that was built but never acquired claims nothing. An error names the first copy
    /// the acquisition did not take.
    pub(crate) fn of_held<'s>(
        held: &crate::lock_set::Held,
        pairs: impl IntoIterator<Item = (BlobOwner, &'s str)>,
    ) -> crate::Result<Claim> {
        let mut covered = BTreeSet::new();
        for (owner, sha) in pairs {
            let sha = sha256_hex(sha)?;
            let copy = match owner {
                BlobOwner::Profile(id) | BlobOwner::Pending(id) => held.took_blob(id, &sha),
                BlobOwner::Reference => true,
            };
            if !copy || !held.took_plain(&sha) {
                return Err(crate::Error::Other(anyhow::anyhow!(
                    "no write claim of {owner:?}'s copy of {sha} in this acquisition"
                )));
            }
            covered.insert((owner, sha));
        }
        Ok(Claim {
            covers: Covers::Claimed(covered),
        })
    }

    /// Whether this claim lets `owner`'s copy of `sha256` be written.
    pub fn covers(&self, owner: BlobOwner, sha256: &str) -> bool {
        match &self.covers {
            Covers::Unclaimed(_) => true,
            Covers::Claimed(set) => set.contains(&(owner, sha256.to_ascii_lowercase())),
        }
    }

    /// The audited reason of an unclaimed write, None for a real claim.
    pub fn unclaimed_reason(&self) -> Option<&'static str> {
        match self.covers {
            Covers::Unclaimed(reason) => Some(reason),
            Covers::Claimed(_) => None,
        }
    }

    fn check(&self, owner: BlobOwner, sha256: &str) -> Result<(), BlobError> {
        if self.covers(owner, sha256) {
            return Ok(());
        }
        Err(BlobError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("no write claim of {owner:?}'s copy of {sha256}: claim the bytes before they land"),
        )))
    }
}

/// The claim of `owner`'s copy of `sha` and of the plain copy, held exclusively, in the transaction that
/// unlinks them. Only [`claim`] makes one, so a file is unlinked only under its claim
/// ([`BlobStore::unlink`]).
#[derive(Debug)]
pub struct Removal {
    owner: BlobOwner,
    sha: String,
    /// The owner's copy is claimed.
    owned: bool,
    /// The plain copy is claimed: no writer of any owner holds it.
    plain: bool,
}

impl Removal {
    /// Whether the plain copy may go: no writer of any owner claims those bytes.
    pub fn plain(&self) -> bool {
        self.plain
    }
}

/// The one entry point of blob lifetime. A file is unlinked only under an exclusive claim that covers
/// every path a row may read it from, and every writer whose rows name a file claims it shared from
/// before the bytes land (or are found) until its transaction commits, so a removal either commits
/// before the writer looks for the file (the writer lands it again) or waits for the writer and then
/// sees its rows ([`holders`] runs under the claim). A writer's claim is a value ([`Claim`]), and the
/// store writes no bytes without one.
///
/// The keys: the owner's copy is `(owner id, sha)` (a profile's or a pending item's sealed folder; the
/// lock order's blob step), the plain copy is `sha` alone (`blobs/sha256/..`, read by every owner of a
/// store that does not seal). Both are ranked locks of `lock_set`'s order, after the profiles, the
/// export keys and the copy lock, and before every row: a transaction that holds a claim asks for no
/// export or mail-move key after it (a debug build refuses it), and takes a profile or grant lock after
/// it only without waiting (`NOWAIT`, `lock_set`'s module notes). A shared claim holds both. An exclusive claim of the owner's
/// copy waits for its writers; one of the plain copy never waits: while any writer holds it, the plain
/// copy stays ([`Removal::plain`]), so a removal never waits on a writer of another owner while it
/// holds its own claim. A removal never waits for a backup either: it takes the copy lock with a try.
pub async fn claim(
    conn: &mut sqlx::PgConnection,
    owner: BlobOwner,
    sha: &str,
    mode: ClaimMode,
) -> crate::Result<Claimed> {
    sha256_hex(sha)?;
    let id = match owner {
        BlobOwner::Profile(id) | BlobOwner::Pending(id) => Some(id),
        BlobOwner::Reference => None,
    };
    if matches!(mode, ClaimMode::Write | ClaimMode::WriteAlone) {
        return Ok(Claimed::Write(claim_writes(conn, &[(owner, sha)], mode).await?));
    }
    let mut set = crate::lock_set::LockSet::new();
    match (mode, id) {
        (ClaimMode::Write | ClaimMode::WriteAlone, _) => unreachable!("claimed above"),
        (ClaimMode::Remove, Some(id)) => {
            set.copy(crate::lock_set::CopyLock::Try)
                .blob(id, sha, crate::lock_set::BlobMode::Exclusive)
                .plain(sha, crate::lock_set::BlobMode::Exclusive);
        }
        (ClaimMode::Remove | ClaimMode::RemoveForgotten, _) => {
            set.copy(crate::lock_set::CopyLock::Try)
                .plain(sha, crate::lock_set::BlobMode::Exclusive);
        }
    }
    let held = set.acquire(conn).await?;
    if !held.copy_free() {
        return Ok(Claimed::BackupCopying);
    }
    Ok(Claimed::Remove(Removal {
        owner,
        sha: sha.to_ascii_lowercase(),
        owned: match mode {
            ClaimMode::Remove => id.is_some(),
            _ => matches!(owner, BlobOwner::Profile(_)),
        },
        plain: held.plain_free(sha),
    }))
}

/// The write claim of each `(owner, sha)` of `pairs` (`mode`: [`ClaimMode::Write`] or
/// [`ClaimMode::WriteAlone`]), in one acquisition, so two writers of the same files take them in one
/// order. A profile owner's row is held in share mode too, as every upload holds it: the profile is not
/// deleted under the rows the writer is about to write.
pub async fn claim_writes(
    conn: &mut sqlx::PgConnection,
    pairs: &[(BlobOwner, &str)],
    mode: ClaimMode,
) -> crate::Result<Claim> {
    let blob_mode = match mode {
        ClaimMode::Write => crate::lock_set::BlobMode::Shared,
        ClaimMode::WriteAlone => crate::lock_set::BlobMode::Exclusive,
        ClaimMode::Remove | ClaimMode::RemoveForgotten => {
            return Err(crate::Error::Other(anyhow::anyhow!(
                "a write claim is Write or WriteAlone"
            )));
        }
    };
    let mut set = crate::lock_set::LockSet::new();
    for (owner, sha) in pairs {
        sha256_hex(sha)?;
        match *owner {
            BlobOwner::Profile(id) => set
                .profile(id, crate::lock_set::RowMode::Share)
                .blob(id, sha, blob_mode),
            BlobOwner::Pending(id) => set.blob(id, sha, blob_mode),
            BlobOwner::Reference => set.plain(sha, crate::lock_set::BlobMode::Shared),
        };
    }
    let held = set.acquire(conn).await?;
    for (owner, _) in pairs {
        if let BlobOwner::Profile(profile) = owner
            && !held.has_profile(*profile)
        {
            return Err(crate::Error::NotFound("The upload profile is unavailable.".into()));
        }
    }
    Claim::of_held(&held, pairs.iter().copied())
}

/// Land `staged` under its writer's claim, in the transaction whose rows will name it. Returns
/// `(sha256 hex, size)`.
pub async fn land_claimed(
    conn: &mut sqlx::PgConnection,
    owner: BlobOwner,
    staged: Staged,
) -> crate::Result<(String, u64)> {
    let mut landed = land_all_claimed(conn, owner, vec![staged], ClaimMode::Write).await?;
    Ok(landed.remove(0))
}

/// Land every staged file of `owner` under its writer's claims (`mode`: [`ClaimMode::Write`] or
/// [`ClaimMode::WriteAlone`]), all taken in one acquisition before the first file lands. Returns
/// `(sha256 hex, size)` of each, in order.
pub async fn land_all_claimed(
    conn: &mut sqlx::PgConnection,
    owner: BlobOwner,
    staged: Vec<Staged>,
    mode: ClaimMode,
) -> crate::Result<Vec<(String, u64)>> {
    let shas: Vec<String> = staged.iter().map(|s| s.sha.clone()).collect();
    let pairs: Vec<(BlobOwner, &str)> = shas.iter().map(|sha| (owner, sha.as_str())).collect();
    let claim = claim_writes(conn, &pairs, mode).await?;
    land_all(claim, staged)
}

/// Land pre-staged files under `claim`, in `conn`, the transaction whose rows will name them, while
/// `hold` keeps them ([`hold_files`]). Returns `(sha256 hex, size)` of each, in order, or `None`
/// (leaving `staged` intact for a retry with a fresh hold) when the hold's time already came.
///
/// Publication runs in place on this thread so the transaction and its locks stay live until
/// publication stops, and `hold` ends in this transaction ([`Hold::release`]): on rollback or drop,
/// the hold remains and removes any file nobody holds.
pub async fn land_staged_held(
    conn: &mut sqlx::PgConnection,
    claim: Claim,
    hold: &Hold,
    staged: &mut Vec<Staged>,
) -> crate::Result<Option<Vec<(String, u64)>>> {
    if !hold.lock_waiting(conn).await? {
        return Ok(None);
    }
    for s in staged.iter() {
        if !hold.covers(s.owner, &s.sha) {
            return Err(crate::Error::Other(anyhow::anyhow!(
                "no hold of {:?}'s copy of {}: hold the files before they land",
                s.owner,
                s.sha
            )));
        }
    }
    let out: Vec<(String, u64)> = staged.iter().map(|s| (s.sha.clone(), s.size)).collect();
    in_place(|| staged.drain(..).try_for_each(|s| s.land(&claim)))?;
    hold.release(conn).await?;
    Ok(Some(out))
}

/// Land the spooled files at `sources` under `claim`, in `conn`, the transaction whose rows will name
/// them, while `hold` keeps them ([`hold_files`]). Each file is staged as it lands, so a batch keeps one
/// open file of its own at a time beside its spools. Returns `(sha256 hex, size)` of each, in order, or
/// None, with nothing landed, when the hold's time already came: its job removes, or removed, what
/// nobody holds, so roll back and hold the files again before the next try.
///
/// The hold's jobs are locked in this transaction while they still wait, and the files land in place on
/// this thread, never on one of their own: no job of the hold can start until this transaction ends, and
/// no file lands after it ends (a request dropped mid-landing drops the landing with it). The hold ends
/// in this transaction ([`Hold::release`]): when it commits, its rows hold the files; when it does not
/// (an error, a rollback, a request dropped while the files land), the hold stays and removes them at
/// its time.
pub async fn land_held(
    conn: &mut sqlx::PgConnection,
    blobs: &BlobStore,
    claim: Claim,
    hold: &Hold,
    sources: &[&Path],
) -> crate::Result<Option<Vec<(String, u64)>>> {
    if !hold.lock_waiting(conn).await? {
        return Ok(None);
    }
    let owner = BlobOwner::Profile(hold.profile);
    let landed = in_place(|| -> crate::Result<Vec<(String, u64)>> {
        let mut out = Vec::with_capacity(sources.len());
        for source in sources {
            let staged = blobs.stage(owner, File::open(source)?)?;
            if !hold.covers(owner, &staged.sha) {
                return Err(crate::Error::Other(anyhow::anyhow!(
                    "no hold of {owner:?}'s copy of {}: hold the files before they land",
                    staged.sha
                )));
            }
            out.push((staged.sha.clone(), staged.size));
            staged.land(&claim)?;
        }
        Ok(out)
    })?;
    // Yield once so a cancellation that arrived while `in_place` blocked on disk I/O takes effect
    // before `hold.release` or the caller's transaction commit can write to Postgres.
    tokio::task::yield_now().await;
    hold.release(conn).await?;
    Ok(Some(landed))
}

/// Run the blocking `f` on this task's own thread, with no await inside it: a caller dropped meanwhile
/// cannot leave it running on its own, as a `spawn_blocking` task would be left. On the server's
/// multi-threaded runtime the other tasks move off this thread while `f` runs.
fn in_place<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// The sha256 hex of the file at `path`, read in chunks: what a spool will land as, known before its
/// hold is committed ([`hold_files`]).
pub fn sha256_file(path: &Path) -> Result<String, BlobError> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(hex::encode(digest.finalize()))
}

/// Land every staged file under `claim`, in place on this thread so the caller's transaction cannot
/// roll back before publication stops. Returns `(sha256 hex, size)` of each.
fn land_all(claim: Claim, staged: Vec<Staged>) -> crate::Result<Vec<(String, u64)>> {
    let out: Vec<(String, u64)> = staged.iter().map(|s| (s.sha.clone(), s.size)).collect();
    in_place(|| staged.into_iter().try_for_each(|s| s.land(&claim)))?;
    Ok(out)
}

/// Land a report file of a DICOM import under its claim. The import job holds its upload's and its
/// study's rows and only then learns the report's bytes, so this claim comes after rows, out of the
/// order. Waiting there could close a cycle (an upload holding this file exclusively can wait for a
/// document that a retraction holds while the retraction waits for the study), so the claim is tried,
/// never waited for, as `documents::create_document_on_locked_profile` takes the file lock for the
/// document that names the report: a removal or a write that holds the file sends the import to run
/// again.
pub async fn land_imaging_report(
    conn: &mut sqlx::PgConnection,
    profile: Uuid,
    staged: Staged,
) -> crate::Result<(String, u64)> {
    let owner = BlobOwner::Profile(profile);
    let Some(claim) = try_claim_writes(conn, owner, std::slice::from_ref(&staged.sha)).await? else {
        return Err(crate::Error::Lifecycle(
            "another write holds the report's file; the import runs again".into(),
        ));
    };
    let mut landed = land_all(claim, vec![staged])?;
    Ok(landed.remove(0))
}

/// The write claims of `owner`'s copies of `shas`, tried without waiting: for a file a path writes after
/// it holds rows (a PDF import's word layers), where a claim that waits could close a cycle. None, holding
/// nothing, while a removal of one of them holds or waits for its exclusive claim: the caller fails, and
/// its job runs again.
pub async fn try_claim_writes(
    conn: &mut sqlx::PgConnection,
    owner: BlobOwner,
    shas: &[String],
) -> crate::Result<Option<Claim>> {
    let id = match owner {
        BlobOwner::Profile(id) | BlobOwner::Pending(id) => Some(id),
        BlobOwner::Reference => None,
    };
    let mut copies = Vec::with_capacity(shas.len());
    let mut covered = BTreeSet::new();
    for sha in shas {
        let sha = sha256_hex(sha)?;
        copies.push((id, sha.clone()));
        covered.insert((owner, sha));
    }
    if !crate::lock_set::try_shared_claims(conn, &copies).await? {
        return Ok(None);
    }
    Ok(Some(Claim {
        covers: Covers::Claimed(covered),
    }))
}

/// Stage `reader` off the async runtime and land it under its writer's claim ([`land_claimed`]).
pub async fn store_claimed(
    conn: &mut sqlx::PgConnection,
    blobs: &BlobStore,
    owner: BlobOwner,
    reader: impl Read + Send + 'static,
) -> crate::Result<(String, u64)> {
    let store = blobs.clone();
    let staged = tokio::task::spawn_blocking(move || store.stage(owner, reader))
        .await
        .map_err(|e| crate::Error::Other(anyhow::anyhow!("blob write task failed: {e}")))??;
    land_claimed(conn, owner, staged).await
}

/// The removal side of the copy lock alone, in `conn`'s open transaction, for removals of whole sealed
/// folders (a settled key, a deleted profile): false at once while a backup copies the files, and the
/// folders stay for a later try. Never waits: a removal that has to wait does it in a transaction
/// that holds nothing ([`wait_for_copy`]).
pub async fn claim_folders(conn: &mut sqlx::PgConnection) -> crate::Result<bool> {
    let held = crate::lock_set::LockSet::new()
        .copy(crate::lock_set::CopyLock::Try)
        .acquire(conn)
        .await?;
    Ok(held.copy_free())
}

/// Wait until no backup copies the files, in a transaction of its own that holds nothing else, then
/// let go. For a command run by hand (`ownhealth seal-legacy`); a job queues itself again instead.
pub async fn wait_for_copy(conn: &mut sqlx::PgConnection) -> crate::Result<()> {
    use sqlx::Connection;
    let mut tx = conn.begin().await?;
    crate::lock_set::LockSet::new()
        .copy(crate::lock_set::CopyLock::Wait)
        .acquire(&mut tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Remove unreferenced blobs and pending folders through the auth worker.
pub const UNLINK_JOB: &str = "blobs.unlink";

/// One table's columns that name a blob by its sha256, and how a row of it holds the file.
#[derive(Clone, Copy, Debug)]
pub struct BlobColumns {
    pub table: &'static str,
    pub columns: &'static [&'static str],
    /// The profile whose key a row's file is under, as text (null when no one profile owns the row): the
    /// owner whose copy the row reads.
    pub owner: &'static str,
    /// Which of the table's rows still read the file.
    pub live: &'static str,
    /// The rows profile `$1` owns, which a profile delete collects the files of
    /// (`ownhealth_auth::household::delete_profile`).
    pub owned: &'static str,
}

/// Every column that names a blob. The one list of who holds a file: [`holders`] is built from it and
/// from [`JOB_BLOBS`], and every removal of a file reads it there, under its claim. The same columns as
/// `ownhealth_ops::seal::COLUMNS` (ownhealth-ops `tests/seal_legacy.rs` compares them), and
/// `ownhealth-auth`'s `tests/blob_columns_mirror.rs` fails when the schema has a blob column missing here
/// and in `household::HOUSEHOLD_BLOB_COLUMNS`.
pub const BLOB_COLUMNS: &[BlobColumns] = &[
    BlobColumns {
        table: "document",
        columns: &["blob_sha256"],
        owner: "profile_id::text",
        live: "true",
        owned: "profile_id = $1",
    },
    BlobColumns {
        table: "family_ancestor_document",
        columns: &["blob_sha256"],
        owner: "null::text",
        live: "revoked_at is null",
        owned: "staged_profile_id = $1 and revoked_at is null",
    },
    BlobColumns {
        table: "document_page",
        columns: &["words_blob", "image_blob"],
        owner: "(select d.profile_id::text from document d where d.id = document_id)",
        live: "true",
        owned: "document_id in (select id from document where profile_id = $1)",
    },
    BlobColumns {
        table: "genome_dataset",
        columns: &[
            "facts_blob",
            "vcf_blob",
            "tbi_blob",
            "coverage_blob",
            "gvcf_blob",
            "gvcf_tbi_blob",
            "sites_blob",
            "sites_tbi_blob",
        ],
        owner: "profile_id::text",
        live: "true",
        owned: "profile_id = $1",
    },
    // the zip of a DICOM upload (a CD or a zip), kept so Orthanc can be rebuilt from it
    BlobColumns {
        table: "imaging_import",
        columns: &["zip_blob"],
        owner: "profile_id::text",
        live: "true",
        owned: "profile_id = $1",
    },
    BlobColumns {
        table: "ocr_run",
        columns: &["words_blob"],
        owner: "(select d.profile_id::text from document d where d.id = document_id)",
        live: "true",
        owned: "document_id in (select id from document where profile_id = $1)",
    },
    // The raw bytes an inbox handed us. The owner matches the legacy ownership order in
    // ownhealth_ops::seal: held or deleted mail with no explicit profile has no profile owner, and
    // released raw bytes have no holder. A document move re-keys the raw file of a row whose owner
    // changes with it (documents::rekey_document). A profile owns a push or export of its own source
    // (Health Auto Export, Gadgetbridge), and what a household inbox (a shared mailbox, Paperless, the
    // scanner folder) filed to it: an item the inbox routed to it (a mail with nothing to import keeps its
    // .eml and no document), the item of one of its documents, the whole .eml of a mail released to it, a
    // structured file of its household's inboxes whose document the importer made (only for an item that
    // names no profile: rows older than migration 1249; an item that names someone else is theirs), and a
    // file in the profile's folder of a scanner folder.
    BlobColumns {
        table: "source_item",
        columns: &["blob_sha256"],
        owner: "coalesce(profile_id, (select case when source_item.quarantine_id is null or q.status = 'released' then \
            coalesce((select d.profile_id from document d where d.id = source_item.document_id), \
                     (select case when count(distinct r.profile_id) = 1 then (array_agg(r.profile_id))[1] end \
                      from document r where r.id = any(q.released_document_ids) and r.profile_id is not null), \
                     s.profile_id) end \
          from source s left join quarantine_item q on q.id = source_item.quarantine_id \
          where s.id = source_item.source_id))::text",
        live: "raw_released_at is null",
        owned: "profile_id = $1 \
         or source_id in (select id from source where profile_id = $1) \
         or document_id in (select id from document where profile_id = $1) \
         or quarantine_id in (select id from quarantine_item where released_document_ids \
            && array(select id from document where profile_id = $1)) \
         or (document_id is null and profile_id is null \
            and blob_sha256 in (select blob_sha256 from document where profile_id = $1 \
               and (doc_type is not distinct from 'cycle') = false) \
            and source_id in (select s.id from source s join profile p on p.household_id = s.household_id \
            where p.id = $1 and s.profile_id is null)) \
         or (source_id in (select s.id from source s join profile p on p.household_id = s.household_id \
            where p.id = $1 and s.kind = 'folder') \
            and starts_with(external_id, (select slug from profile where id = $1) || '/'))",
    },
    // mail held on a profile's own mailbox, and mail a person released into the profile (its documents,
    // or its item when nothing in it became a document)
    BlobColumns {
        table: "quarantine_item",
        columns: &["raw_blob"],
        owner: "null::text",
        live: "true",
        owned: "source_id in (select id from source where profile_id = $1) \
         or released_document_ids && array(select id from document where profile_id = $1) \
         or id in (select quarantine_id from source_item where profile_id = $1 and quarantine_id is not null)",
    },
];

/// Where a live job's payload names a file it will read, before any row names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobBlob {
    /// A hex sha256 at this key: every structured import (`documents::dispatch_classified_uploads`,
    /// `arrive`).
    Field(&'static str),
    /// An object whose values are hex sha256s, at this key: the attached VCF and index of a genome
    /// import (`{"<filename>": "<sha256>"}`).
    ObjectValues(&'static str),
}

/// Every shape in which a job payload names a file it reads ([`holders`] checks each one). A job that
/// set `upload_released` in its payload has let its file go.
pub const JOB_BLOB_SHAPES: &[JobBlob] = &[JobBlob::Field("blob_sha256"), JobBlob::ObjectValues("files")];

/// Every job kind whose payload names a file it reads, with the shapes it uses: what [`holders`] must
/// see while such a job is queued or running. The `ownhealth` crate's `tests/blob_claims.rs` lists every
/// registered job kind and fails when one is in neither this list nor [`JOBS_WITHOUT_BLOBS`], and it
/// queues each of these and fails when [`holders`] does not see its file.
pub const JOB_BLOBS: &[(&str, &[JobBlob])] = &[
    ("import.apple_health", &[JobBlob::Field("blob_sha256")]),
    ("import.ccda", &[JobBlob::Field("blob_sha256")]),
    ("import.cgm_csv", &[JobBlob::Field("blob_sha256")]),
    ("import.fhir_bundle", &[JobBlob::Field("blob_sha256")]),
    ("import.fit", &[JobBlob::Field("blob_sha256")]),
    ("import.fitbit_takeout", &[JobBlob::Field("blob_sha256")]),
    ("import.gadgetbridge", &[JobBlob::Field("blob_sha256")]),
    ("import.garmin_zip", &[JobBlob::Field("blob_sha256")]),
    (
        "import.genome_facts",
        &[JobBlob::Field("blob_sha256"), JobBlob::ObjectValues("files")],
    ),
    ("import.strava_zip", &[JobBlob::Field("blob_sha256")]),
    // a hold of a file until its time, which then removes what nobody holds ([`Hold`])
    ("blobs.hold", &[JobBlob::Field("blob_sha256")]),
];

/// Every job kind whose payload names no file it reads, and why: a document or an import row it names
/// holds the files, or the job removes files rather than reading them.
pub const JOBS_WITHOUT_BLOBS: &[(&str, &str)] = &[
    ("blobs.drop_moved", "removes a moved document's old copies"),
    ("blobs.remove_upload", "removes an upload's copy"),
    (
        "blobs.settle_reviewed",
        "settles a staged approval's reviewed copy; its document holds the file",
    ),
    ("blobs.unlink", "removes a deleted profile's files"),
    ("folder.forget", "forgets folder keys; names no file"),
    ("import.dicom", "names its imaging_import row, which holds the zip"),
    ("import.pdf", "names its document, which holds the file"),
    ("imaging.rebuild", "reads the imaging_import rows, which hold the zips"),
    ("imaging.release_upload", "removes an imaging upload's zip"),
    ("imaging.sweep", "reads the imaging_import rows, which hold the zips"),
    ("normalize.rederive", "derives rows; names no file"),
    ("ocr.document", "names its document, which holds the file"),
    ("openwearables.reconcile", "pulls from a vendor; names no file"),
    ("source.poll", "polls a source; names no file"),
    ("state.rebuild", "rebuilds state; names no file"),
];

/// The holders query: whether a live row or job of profile `$3` names the bytes `$1` (hex `$2`), and
/// whether any live row or job does. Built once from [`BLOB_COLUMNS`] and [`JOB_BLOB_SHAPES`].
fn holders_query() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        let mut rows: Vec<String> = BLOB_COLUMNS
            .iter()
            .map(|c| {
                let names: Vec<String> = c.columns.iter().map(|col| format!("{col} = $1")).collect();
                format!(
                    "select {} as owner from {} where ({}) and ({})",
                    c.owner,
                    c.table,
                    names.join(" or "),
                    c.live
                )
            })
            .collect();
        let shapes: Vec<String> = JOB_BLOB_SHAPES
            .iter()
            .map(|shape| match shape {
                JobBlob::Field(key) => format!("lower(payload->>'{key}') = $2"),
                JobBlob::ObjectValues(key) => format!(
                    "(jsonb_typeof(payload->'{key}') = 'object' \
                     and exists (select 1 from jsonb_each_text(payload->'{key}') f where lower(f.value) = $2))"
                ),
            })
            .collect();
        rows.push(format!(
            "select payload->>'profile_id' from job where state in ('queued', 'running') \
             and payload->'upload_released' is null and ({})",
            shapes.join(" or ")
        ));
        format!(
            "with holders as ({}) select coalesce(bool_or(owner = $3), false), count(*) > 0 from holders",
            rows.join(" union all ")
        )
    })
}

/// Who holds a file ([`holders`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Holders {
    /// A live row or job of the profile asked about names the bytes: its copy stays.
    pub mine: bool,
    /// Any live row or job names the bytes: the plain copy stays.
    pub any: bool,
}

/// Who holds the bytes `sha`: a live row of any column of [`BLOB_COLUMNS`] or a live job of any shape of
/// [`JOB_BLOB_SHAPES`], and whether one of them is `profile`'s (None: nobody's in particular). The one
/// definition every removal reads, under its removal claim ([`claim`]), so a writer that claimed the
/// bytes first is waited for and its rows are seen.
pub async fn holders(conn: &mut sqlx::PgConnection, profile: Option<Uuid>, sha: &str) -> crate::Result<Holders> {
    let hex = sha256_hex(sha)?;
    let hash = sha256_hex_to_bytes(&hex)?;
    let (mine, any): (bool, bool) = sqlx::query_as(sqlx::AssertSqlSafe(holders_query()))
        .bind(hash)
        .bind(&hex)
        .bind(profile.map(|p| p.to_string()))
        .fetch_one(conn)
        .await?;
    Ok(Holders { mine, any })
}

/// The removal [`queue_removal`] leaves to a job.
pub const REMOVE_UPLOAD_JOB: &str = "blobs.remove_upload";

/// Queue the removal of `profile`'s copy of an upload whose reference the caller just released (a
/// duplicate arrival, a FIT import that stored its own copy, an old push body). The removal runs in a
/// job of its own ([`remove_queued_upload`]): the caller may hold a write claim of the same bytes, and a
/// transaction never removes what it claims to write (the lock order refuses it).
///
/// One job per profile and file waits in the queue (its dedupe key), a backup copy included. A request
/// that finds that job already queued or running holds the job's row until the caller commits, so the
/// job reads the holders only after the caller's changes: it frees its key under its claim, before it
/// reads them ([`remove_queued_upload`]), and that update waits for the row. The insert and the fold are
/// one statement (`on conflict do update`), so a request never falls between a job that frees its key
/// and the next one: either it folds into a job that has not read the holders yet, or it is a job of
/// its own.
pub async fn queue_removal(
    conn: &mut sqlx::PgConnection,
    household: Uuid,
    profile: Uuid,
    sha: &str,
) -> crate::Result<()> {
    let sha = sha256_hex(sha)?;
    let key = format!("{REMOVE_UPLOAD_JOB}:{profile}:{sha}");
    let inserted: bool = sqlx::query_scalar(
        "insert into job (queue, kind, payload, dedupe_key, priority, run_after, max_attempts) \
         values ('core', $1, $2, $3, 5, now(), 5) \
         on conflict (dedupe_key) where state in ('queued', 'running') \
         do update set run_after = least(job.run_after, clock_timestamp()) \
         returning xmax = 0",
    )
    .bind(REMOVE_UPLOAD_JOB)
    .bind(serde_json::json!({"household_id": household, "profile_id": profile, "blob": sha}))
    .bind(&key)
    .fetch_one(&mut *conn)
    .await?;
    if inserted {
        sqlx::query("select pg_notify('ownhealth_job', 'core')")
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// [`queue_removal`] of each `(profile, sha)` of `removals`, once each, in one order: by profile, then by
/// hash. A request folds into a queued removal by taking that job's row until it commits, so two
/// transactions that queue the same removals in opposite orders would wait on each other; in one order,
/// the second waits for the first and then goes on.
pub async fn queue_removals(
    conn: &mut sqlx::PgConnection,
    household: Uuid,
    removals: impl IntoIterator<Item = (Uuid, String)>,
) -> crate::Result<()> {
    let mut keys = BTreeSet::new();
    for (profile, sha) in removals {
        keys.insert((profile, sha256_hex(&sha)?));
    }
    for (profile, sha) in keys {
        queue_removal(&mut *conn, household, profile, &sha).await?;
    }
    Ok(())
}

/// Every file the payload of `job` names, in the shapes of [`JOB_BLOB_SHAPES`]: what it held while it
/// waited or ran.
pub fn job_files(payload: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    for shape in JOB_BLOB_SHAPES {
        match shape {
            JobBlob::Field(key) => out.extend(payload.get(*key).and_then(|v| v.as_str()).map(str::to_string)),
            JobBlob::ObjectValues(key) => out.extend(
                payload
                    .get(*key)
                    .and_then(|v| v.as_object())
                    .into_iter()
                    .flat_map(|files| files.values())
                    .filter_map(|v| v.as_str().map(str::to_string)),
            ),
        }
    }
    out.retain(|sha| sha256_hex(sha).is_ok());
    out
}

/// A job that names files ([`JOB_BLOB_SHAPES`]) died before any row of its own named them: queue the
/// removal of each, in `conn`'s transaction, the one that ends the job. While the job waited, it kept the
/// files from every removal ([`holders`]), and a removal that skipped them then (a profile deletion, an
/// earlier release) does not come back. The removal reads the holders again, so a file a row names
/// stays.
pub async fn queue_dead_job_removals(
    conn: &mut sqlx::PgConnection,
    household: Uuid,
    profile: Uuid,
    payload: &serde_json::Value,
) -> crate::Result<()> {
    queue_removals(
        conn,
        household,
        job_files(payload).into_iter().map(|sha| (profile, sha)),
    )
    .await
}

/// A hold of some files ([`Hold`]): it names its file as `blob_sha256`, so [`holders`] counts it while it
/// waits, and it runs as a removal of that file ([`remove_queued_upload`]).
pub const HOLD_JOB: &str = "blobs.hold";

/// How long a request's files are held while they land ([`hold_files`]): far longer than a request
/// takes from its landing to its commit.
pub const REQUEST_HOLD: std::time::Duration = std::time::Duration::from_secs(3600);

/// A committed hold of some of `profile`'s copies, from before they land until `until`
/// ([`hold_files`]). Each is a [`HOLD_JOB`] that names its file (`blob_sha256`), queued to run
/// at `until`: [`holders`] counts it as a holder while it waits, so every removal keeps the file, and
/// when it runs it ends itself under its removal claim, reads the holders again and removes what nobody
/// holds. A writer whose rows name the files ends the hold in their transaction ([`Hold::release`]).
///
/// This is the one owner of a file between its landing and the commit of the rows that name it: a
/// request dropped while its files land, a rollback, a crash, or bytes kept for a round trip with the
/// person (a Smart Health Link's files) all leave the hold, never a file nobody will remove.
#[must_use = "a hold keeps the files until its time; land under it (land_held)"]
#[derive(Debug)]
pub struct Hold {
    profile: Uuid,
    jobs: Vec<i64>,
    shas: BTreeSet<String>,
}

impl Hold {
    /// Whether this hold keeps `owner`'s copy of `sha256`.
    pub fn covers(&self, owner: BlobOwner, sha256: &str) -> bool {
        owner == BlobOwner::Profile(self.profile) && self.shas.contains(&sha256.to_ascii_lowercase())
    }

    /// Lock this hold's jobs in `conn`'s transaction while every one of them still waits: true when they
    /// do, and then none of them starts until the transaction ends (a worker skips a locked job). False
    /// when one already ran or runs: its time came, so it may have removed the files already, or be about
    /// to, and a file landed under it now could outlive it with nothing left to remove it.
    pub async fn lock_waiting(&self, conn: &mut sqlx::PgConnection) -> crate::Result<bool> {
        let waiting: Vec<i64> = sqlx::query_scalar(
            "select id from job where id = any($1) and kind = $2 and state = 'queued' order by id for update",
        )
        .bind(&self.jobs)
        .bind(HOLD_JOB)
        .fetch_all(conn)
        .await?;
        Ok(waiting.len() == self.jobs.len())
    }

    /// End the hold in `conn`'s transaction, the one whose rows name the files: if it commits, the rows
    /// hold them; if not, the hold stays. The retry error of a wait it met (a backup that was copying)
    /// goes with it, as a finished job's does (`jobs::complete`).
    pub async fn release(&self, conn: &mut sqlx::PgConnection) -> crate::Result<()> {
        sqlx::query(
            "update job set state = 'done', finished_at = now(), result = '{\"released\": true}', \
             last_error = null where id = any($1) and kind = $2 and state = 'queued'",
        )
        .bind(&self.jobs)
        .bind(HOLD_JOB)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Bring this hold's time forward to now, once its writer gave up: its jobs remove what nobody holds
    /// without waiting for the time they were given. A hold that was released stays so.
    pub async fn give_up(&self, conn: &mut sqlx::PgConnection) -> crate::Result<()> {
        sqlx::query("update job set run_after = now() where id = any($1) and kind = $2 and state = 'queued'")
            .bind(&self.jobs)
            .bind(HOLD_JOB)
            .execute(conn)
            .await?;
        Ok(())
    }
}

/// Hold `profile`'s copies of `shas` until `until`, committed before this returns, in a transaction of
/// its own on `conn` (a savepoint when `conn` is in one): call it before the files land ([`Hold`]). One
/// hold per call, never folded into another, so each keeps its files for its own time: a later hold of
/// the same file, or an earlier removal request, never cuts it short.
pub async fn hold_files(
    conn: &mut sqlx::PgConnection,
    household: Uuid,
    profile: Uuid,
    shas: &[&str],
    until: chrono::DateTime<chrono::Utc>,
) -> crate::Result<Hold> {
    use sqlx::Connection;
    let mut held = BTreeSet::new();
    for sha in shas {
        held.insert(sha256_hex(sha)?);
    }
    let mut tx = conn.begin().await?;
    let mut jobs = Vec::with_capacity(held.len());
    for sha in &held {
        let id = crate::jobs::enqueue(
            &mut tx,
            HOLD_JOB,
            &serde_json::json!({"household_id": household, "profile_id": profile, "blob_sha256": sha}),
            crate::jobs::EnqueueOptions {
                run_after: Some(until),
                ..Default::default()
            },
        )
        .await?
        .ok_or_else(|| crate::Error::Other(anyhow::anyhow!("a hold without a dedupe key was not queued")))?;
        jobs.push(id);
    }
    tx.commit().await?;
    Ok(Hold {
        profile,
        jobs,
        shas: held,
    })
}

/// [`hold_files`] for [`REQUEST_HOLD`] from now.
pub async fn hold_request_files(
    conn: &mut sqlx::PgConnection,
    household: Uuid,
    profile: Uuid,
    shas: &[&str],
) -> crate::Result<Hold> {
    let until = chrono::Utc::now()
        + chrono::Duration::from_std(REQUEST_HOLD).map_err(|e| crate::Error::Other(anyhow::anyhow!(e)))?;
    hold_files(conn, household, profile, shas, until).await
}

/// Keeps the files that an import stores beside its upload until its rows commit: a file lands before the row that
/// names it, and an import that stops after that leaves the file to nobody else. The import of a stored document
/// takes one too when it stores such files, as an Apple Health export's recordings: no later run is sure to come.
#[must_use = "end it after every outcome of the import"]
pub struct ImportHold<'a> {
    pool: &'a sqlx::PgPool,
    hold: Option<Hold>,
}

impl<'a> ImportHold<'a> {
    pub fn new(pool: &'a sqlx::PgPool) -> ImportHold<'a> {
        ImportHold { pool, hold: None }
    }

    /// Hold `profile`'s copies of `shas`, committed on a connection of its own before any of them lands.
    pub async fn cover(&mut self, household: Uuid, profile: Uuid, shas: &[&str]) -> crate::Result<()> {
        if !shas.is_empty() {
            let mut conn = self.pool.acquire().await?;
            self.hold = Some(hold_request_files(&mut conn, household, profile, shas).await?);
        }
        Ok(())
    }

    pub fn held(&self) -> Option<&Hold> {
        self.hold.as_ref()
    }

    /// The import ended. A committed one released the hold; after any other its files go now, not when
    /// the hold's time comes, so the next run finds their space free.
    pub async fn end(self) {
        let Some(hold) = self.hold else { return };
        let ended: crate::Result<()> = async {
            let mut conn = self.pool.acquire().await?;
            hold.give_up(&mut conn).await
        }
        .await;
        if let Err(error) = ended {
            tracing::warn!(%error, "the files of an import that failed stay until their hold ends");
        }
    }
}

/// Put dead [`REMOVE_UPLOAD_JOB`]s and [`HOLD_JOB`]s back in the queue (for `profile`, or across all
/// profiles when `None`), each at most once a day. A removal whose unlink kept failing (a disk fault)
/// ends `dead` with a `job_failed` review item, and its job row is then the only record of a file no
/// row names any more: without this the file would stay once the disk works again. One that is still `failed`,
/// because its item cannot be filed, goes back too, and files its item when it ends again. The reaper that
/// files the items skips a row this holds, and takes only a job that is still `failed`. Obsolete dedupe keys
/// are cleared on revival so a revived job never collides with a newly queued replacement. The removal
/// reads the holders again before it unlinks, so a file that a row holds by then stays. Answers how
/// many went back.
pub async fn requeue_dead_upload_removals(conn: &mut sqlx::PgConnection, profile: Option<Uuid>) -> crate::Result<u64> {
    let profile = profile.map(|id| id.to_string());
    let revived = sqlx::query(
        "update job set state = 'queued', attempts = 0, run_after = now(), finished_at = null, \
         locked_by = null, locked_until = null, dedupe_key = null \
         where kind in ($1, $3) and state in ('dead', 'failed') \
         and ($2::text is null or payload->>'profile_id' = $2) \
         and finished_at < now() - interval '1 day'",
    )
    .bind(REMOVE_UPLOAD_JOB)
    .bind(profile)
    .bind(HOLD_JOB)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if revived > 0 {
        sqlx::query("select pg_notify('ownhealth_job', 'core')")
            .execute(conn)
            .await?;
    }
    Ok(revived)
}

/// What a removal of an upload's copy did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removed {
    /// The copies no row names went, or none was left to go: whether a file went.
    Done(bool),
    /// Nothing went: a backup copies the files. Run again after the copy.
    BackupCopying,
    /// The owner's copy is settled, but the plain copy that no row names stays for now: a writer of
    /// another owner, or another removal, holds its claim. That writer may roll back, and that removal
    /// may have seen a row that is gone now, so run again later: the plain copy goes then, never
    /// orphaned.
    PlainBusy,
}

/// Drop an upload's bytes after every caller released its reference, in `conn`'s open transaction,
/// which must hold nothing else. Other consumers and backup snapshots can still hold the file, so it
/// checks them first, under the removal claim ([`claim`]): [`holders`]. A holder of `profile` keeps both
/// copies; a holder of another profile, or of none, keeps the plain copy only, and so does a writer of
/// any owner that claims the bytes now. A writer of `profile` that claimed the bytes first is waited
/// for, and its rows are seen. It never waits for a backup, so cleanup jobs never hold the workers for
/// the length of a copy.
pub async fn remove_unheld_upload(
    conn: &mut sqlx::PgConnection,
    blobs: &BlobStore,
    profile: Uuid,
    sha: &str,
) -> crate::Result<Removed> {
    remove_upload(conn, blobs, profile, sha, None).await
}

/// [`remove_unheld_upload`] for the queued job `job` ([`REMOVE_UPLOAD_JOB`], [`HOLD_JOB`]): under the claim, before it
/// reads the holders, it frees the job's dedupe key, which waits for any request [`queue_removal`]
/// folded into this job until that request commits, and ends the job's own hold ([`Hold`]), so the
/// holders it reads are everyone else's.
pub async fn remove_queued_upload(
    conn: &mut sqlx::PgConnection,
    blobs: &BlobStore,
    job: i64,
    profile: Uuid,
    sha: &str,
) -> crate::Result<Removed> {
    remove_upload(conn, blobs, profile, sha, Some(job)).await
}

async fn remove_upload(
    conn: &mut sqlx::PgConnection,
    blobs: &BlobStore,
    profile: Uuid,
    sha: &str,
    job: Option<i64>,
) -> crate::Result<Removed> {
    let removal = match claim(conn, BlobOwner::Profile(profile), sha, ClaimMode::Remove).await? {
        Claimed::Remove(removal) => removal,
        Claimed::BackupCopying => return Ok(Removed::BackupCopying),
        Claimed::Write(_) => unreachable!("a removal claim"),
    };
    if let Some(job) = job {
        sqlx::query(
            "update job set dedupe_key = null, payload = payload || '{\"upload_released\": true}' where id = $1",
        )
        .bind(job)
        .execute(&mut *conn)
        .await?;
    }
    let unlinked = unlink_unheld(conn, blobs, &removal).await?;
    if unlinked.plain_busy {
        return Ok(Removed::PlainBusy);
    }
    Ok(Removed::Done(unlinked.gone))
}

/// What [`unlink_unheld`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unlinked {
    /// A file went.
    pub gone: bool,
    /// Nobody holds the bytes, but another transaction claims their plain copy (a writer, or a removal
    /// that saw a row which may be gone by now), so it stays: the caller comes back for it, or the copy
    /// is orphaned.
    pub plain_busy: bool,
}

/// The one way a file of the store goes once its rows are gone: under the removal claim `removal`,
/// read the holders ([`holders`]) and unlink what nobody holds. While nobody holds the bytes, the
/// owner's copy goes, and the plain copy too when the claim got it; while only other profiles hold
/// them, the owner's copy; while the owner's profile holds them, nothing.
///
/// A pending item's copy is refused: no holder names a pending owner, so the holders could never keep
/// it while its item is live. A pending folder goes whole once its key is shredded
/// ([`BlobStore::forget_pending`]).
pub async fn unlink_unheld(
    conn: &mut sqlx::PgConnection,
    blobs: &BlobStore,
    removal: &Removal,
) -> crate::Result<Unlinked> {
    let profile = match removal.owner {
        BlobOwner::Profile(id) => Some(id),
        BlobOwner::Pending(_) => {
            return Err(crate::Error::Other(anyhow::anyhow!(
                "a pending item's copy goes with its folder (forget_pending), never through the holders"
            )));
        }
        BlobOwner::Reference => None,
    };
    let held = holders(conn, profile, &removal.sha).await?;
    if !held.any {
        let gone = blobs.unlink(removal)?;
        let plain_busy = !removal.plain && blobs.has_plain(&removal.sha)?;
        return Ok(Unlinked { gone, plain_busy });
    }
    let gone = profile.is_some() && !held.mine && blobs.unlink_owned(removal)?;
    Ok(Unlinked {
        gone,
        plain_busy: false,
    })
}

// Run after the sealed lookup and before the plain lookup, in this test thread only.
#[cfg(test)]
thread_local! {
    static BETWEEN_LOOKUPS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    // Signal after settle opens the path so the test can replace it without a timer.
    static BEFORE_REVIEWED_LOCK: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> =
        const { std::cell::RefCell::new(None) };
    static NO_NOCLOBBER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A file of the store's tmp folder that this process owns. It is created locked
/// ([`create_locked_private`]) and keeps its lock while it lives, so the spool sweep of any process leaves
/// it alone however long its owner waits ([`BlobStore::sweep_tmp`]); dropped, it goes. Cleanup stays with
/// this value until the file is published: [`BlobStore::land_at`] takes it whole, so an early failure
/// (a folder that cannot be made) still removes it.
#[derive(Debug)]
pub struct TmpFile {
    // dropped first: the name goes while the lock is still held
    path: tempfile::TempPath,
    file: File,
}

impl TmpFile {
    /// A new private, locked file at `path` (in the store's tmp folder).
    pub fn create(path: PathBuf) -> io::Result<TmpFile> {
        let file = create_locked_private(&path)?;
        match tempfile::TempPath::try_from_path(&path) {
            Ok(path) => Ok(TmpFile { path, file }),
            Err(e) => {
                let _ = fs::remove_file(&path);
                Err(e)
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The open, locked handle.
    pub fn file(&self) -> &File {
        &self.file
    }
}

/// A request-owned directory under the store's `tmp/` folder, protected from [`BlobStore::sweep_tmp`]
/// by one locked `.lock` file. Files written inside it close their descriptors right away, so a large
/// batch (up to 1,000 parts) holds O(1) open descriptors while staying protected from the sweep.
/// Dropping the last clone removes the directory while the lock is still held.
#[derive(Clone, Debug)]
pub struct SpoolDir(Arc<SpoolDirInner>);

#[derive(Debug)]
struct SpoolDirInner {
    path: PathBuf,
    // kept open and exclusively locked until Drop finishes removing `path`
    _lock: File,
}

impl Drop for SpoolDirInner {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl SpoolDir {
    /// A new private, sweep-protected directory under `tmp_root`.
    fn create(tmp_root: &Path) -> io::Result<SpoolDir> {
        fs::create_dir_all(tmp_root)?;
        let token = tmp_name();
        let init = tmp_root.join(format!(".init-dir-{token}"));
        let final_path = tmp_root.join(format!("batch-{token}"));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&init)?;
        let lock = match create_private(&init.join(".lock")).and_then(|f| {
            f.lock()?;
            Ok(f)
        }) {
            Ok(f) => f,
            Err(e) => {
                let _ = fs::remove_dir_all(&init);
                return Err(e);
            }
        };
        if let Err(e) = fs::rename(&init, &final_path) {
            drop(lock);
            let _ = fs::remove_dir_all(&init);
            return Err(e);
        }
        Ok(SpoolDir(Arc::new(SpoolDirInner {
            path: final_path,
            _lock: lock,
        })))
    }

    /// The directory path on disk.
    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// A validated child path inside this directory (single normal component, never `.lock`).
    pub fn file_path(&self, name: &str) -> io::Result<PathBuf> {
        let p = Path::new(name);
        let mut comps = p.components();
        match (comps.next(), comps.next()) {
            (Some(std::path::Component::Normal(_)), None) if name != ".lock" => Ok(self.0.path.join(name)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid spool file name")),
        }
    }

    /// Create a new private file inside this directory. Drop the returned handle once written to
    /// release its descriptor while keeping the file protected by this directory's lock.
    pub fn create_file(&self, name: &str) -> io::Result<(PathBuf, File)> {
        let path = self.file_path(name)?;
        let file = create_private(&path)?;
        Ok((path, file))
    }

    /// Async version of [`SpoolDir::create_file`].
    pub fn create_async_file(&self, name: &str) -> io::Result<(PathBuf, tokio::fs::File)> {
        let (path, file) = self.create_file(name)?;
        Ok((path, tokio::fs::File::from_std(file)))
    }
}

#[derive(Debug)]
enum StagedTmp {
    File(TmpFile),
    InDir { path: tempfile::TempPath, _dir: SpoolDir },
}

#[allow(dead_code)]
#[derive(Debug)]
enum StagedGuard {
    File(File),
    Dir(SpoolDir),
}

impl StagedTmp {
    fn path(&self) -> &Path {
        match self {
            StagedTmp::File(t) => t.path(),
            StagedTmp::InDir { path, .. } => path,
        }
    }

    #[cfg(test)]
    fn file(&self) -> &File {
        match self {
            StagedTmp::File(t) => t.file(),
            StagedTmp::InDir { .. } => panic!("InDir has no open file handle"),
        }
    }

    fn into_parts(self) -> (tempfile::TempPath, StagedGuard) {
        match self {
            StagedTmp::File(TmpFile { path, file }) => (path, StagedGuard::File(file)),
            StagedTmp::InDir { path, _dir } => (path, StagedGuard::Dir(_dir)),
        }
    }
}

/// Bytes in the store's tmp folder, hashed and not yet in place ([`BlobStore::stage`]). Dropped without
/// [`Staged::land`], the tmp file goes; while it lives, its lock keeps the spool sweep away from it.
#[must_use = "staged bytes land only through Staged::land"]
#[derive(Debug)]
pub struct Staged {
    store: BlobStore,
    owner: BlobOwner,
    tmp: StagedTmp,
    target: PathBuf,
    sha: String,
    size: u64,
}

impl Staged {
    /// The sha256 hex of the plaintext.
    pub fn sha256(&self) -> &str {
        &self.sha
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Whose copy these bytes become.
    pub fn owner(&self) -> BlobOwner {
        self.owner
    }

    /// The staged plaintext, read back from the tmp file: the exact bytes [`Staged::land`] puts in
    /// place, whatever the source they came from does meanwhile.
    pub fn reader(&self) -> Result<BlobReader, BlobError> {
        let file = File::open(self.tmp.path())?;
        match self.store.sealing(self.owner)? {
            Some((slot, dek)) => Ok(BlobReader::Sealed(Box::new(SealedReader::open(
                file,
                &dek,
                slot.id(),
                &sha_array(&self.sha)?,
            )?))),
            None => Ok(BlobReader::Plain(file)),
        }
    }

    /// Put the bytes in place, or keep the copy already there, under `claim`, which must cover this
    /// owner's copy of these bytes ([`Claim`]). The tmp file stays locked until it is published.
    pub fn land(self, claim: &Claim) -> Result<(), BlobError> {
        claim.check(self.owner, &self.sha)?;
        let Staged { store, tmp, target, .. } = self;
        store.land_at(tmp, &target, false).map(|_| ())
    }
}

fn persist_noclobber(tmp: tempfile::TempPath, target: &Path) -> Result<(), tempfile::PathPersistError> {
    #[cfg(test)]
    if NO_NOCLOBBER.with(std::cell::Cell::get) {
        return Err(tempfile::PathPersistError {
            error: io::Error::new(io::ErrorKind::Unsupported, "no no-clobber publication in this test"),
            path: tmp,
        });
    }
    tmp.persist_noclobber(target)
}

impl BlobStore {
    /// Opens (and creates) a store at `root` that writes the plain layout for every owner: tests and
    /// tools. The app builds its store with [`BlobStore::with_keys`].
    pub fn new(root: impl Into<PathBuf>) -> io::Result<BlobStore> {
        let root = root.into();
        make_folder(&root.join("tmp"))?;
        make_folder(&root.join("sha256"))?;
        flush_store_names(&root)?;
        Ok(BlobStore {
            root,
            keys: None,
            checked: Arc::default(),
            plain_links: Arc::default(),
            #[cfg(any(test, feature = "testing"))]
            probe: None,
            #[cfg(any(test, feature = "testing"))]
            fault: None,
        })
    }

    /// A store that seals every profile's blobs under that profile's key, and reads both layouts.
    pub fn with_keys(root: impl Into<PathBuf>, keys: Arc<Keyring>) -> io::Result<BlobStore> {
        let mut store = BlobStore::new(root)?;
        store.keys = Some(keys);
        Ok(store)
    }

    /// The store the app runs on: sealed under `OWNHEALTH_SECRETS_KEY` when it is set, plain when it
    /// is not (the binary refuses to start without it, see `Settings::require_secrets_key`).
    pub fn for_settings(settings: &crate::config::Settings) -> Result<BlobStore, BlobError> {
        Ok(match settings.secrets_key {
            Some(_) => {
                let kek = Kek::from_settings(settings)?;
                let store = BlobStore::with_keys(
                    settings.blobs_path(),
                    Arc::new(Keyring::new(kek, settings.sqlx_url()).with_keyring_file(crate::keyfile::path(settings))),
                )?;
                if let Some(kek) = store.kek() {
                    crate::family::intake::install_version_secret(kek);
                }
                store
            }
            None => BlobStore::new(settings.blobs_path())?,
        })
    }

    /// Whether profile blobs are written sealed.
    pub fn seals(&self) -> bool {
        self.keys.is_some()
    }

    /// The key-encryption key this store seals under, when it seals: what a start checks the stored
    /// profile keys against (`keys::check_start`).
    pub fn kek(&self) -> Option<&Kek> {
        self.keys.as_deref().map(Keyring::kek)
    }

    fn path(&self, sha256: &str) -> Result<PathBuf, BlobError> {
        let h = sha256_hex(sha256)?;
        Ok(self.root.join("sha256").join(&h[0..2]).join(&h[2..4]).join(&h))
    }

    fn slot_dir(&self, slot: Slot) -> PathBuf {
        self.root.join(slot_rel(slot))
    }

    fn sealed_path(&self, slot: Slot, address: &str) -> PathBuf {
        self.slot_dir(slot)
            .join(&address[0..2])
            .join(&address[2..4])
            .join(address)
    }

    /// The keyring this store seals with, for the secrets a profile's key seals (`secrets.rs`).
    pub fn keyring(&self) -> Option<Arc<Keyring>> {
        self.keys.clone()
    }

    /// The key a write for `owner` seals with: a profile's or a pending item's, when this store seals.
    fn sealing(&self, owner: BlobOwner) -> Result<Option<(Slot, Arc<Dek>)>, BlobError> {
        match (owner.slot(), &self.keys) {
            (Some(slot), Some(keys)) => {
                // never fall back to a plain write for a profile or an item when its key could not be had
                let dek = keys
                    .dek_for(slot, true)?
                    .ok_or_else(|| KeyError::new("no key to store the file under"))?;
                Ok(Some((slot, dek)))
            }
            _ => Ok(None),
        }
    }

    /// `file`, the plain copy of `sha256` read for `owner`, once its bytes hash to `sha256`, for a
    /// profile or a pending item in a store that seals: there every new file of theirs is sealed, so a
    /// plain one is a legacy file or a planted one. Checked once per process while the file stays the
    /// same, except that a file which changed in the last moments is hashed at each read ([`settled`]).
    fn checked_plain(&self, owner: BlobOwner, sha256: &str, mut file: File) -> Result<File, BlobError> {
        if !(owner.slot().is_some() && self.keys.is_some()) {
            return Ok(file);
        }
        let h = sha256_hex(sha256)?;
        let before = stamp(&file.metadata()?);
        let known = |st: Stamp| self.checked.lock().is_ok_and(|c| c.get(&h) == Some(&st));
        if before.is_some_and(known) {
            return Ok(file);
        }
        let keep = before.filter(settled);
        #[cfg(any(test, feature = "testing"))]
        if let Ok(mut seen) = PLAIN_HASHED.lock() {
            seen.push((h.clone(), std::thread::current().name().unwrap_or_default().to_string()));
        }
        if sha256_reader(&mut file)? != h {
            return Err(BlobError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "a stored file does not match its sha256: it was changed or replaced",
            )));
        }
        file.seek(SeekFrom::Start(0))?;
        if let Some(st) = keep
            && stamp(&file.metadata()?) == keep
            && let Ok(mut c) = self.checked.lock()
        {
            c.insert(h, st);
        }
        Ok(file)
    }

    /// Where `owner`'s blob is: its sealed copy first, then the plain one. An owner with no sealed
    /// folder has never had a sealed blob, so no key is looked up for it.
    fn find(&self, owner: BlobOwner, sha256: &str) -> Result<Option<Found>, BlobError> {
        let plain = self.path(sha256)?;
        if let (Some(slot), Some(keys)) = (owner.slot(), &self.keys)
            && self.slot_dir(slot).is_dir()
            && let Some(dek) = keys.dek_for(slot, false)?
        {
            let sha = sha_array(sha256)?;
            let path = self.sealed_path(slot, &dek.address(&sha));
            if path.is_file() {
                return Ok(Some(Found::Sealed { path, dek, slot, sha }));
            }
        }
        #[cfg(test)]
        if let Some(publish) = BETWEEN_LOOKUPS.with(|hook| hook.borrow_mut().take()) {
            publish();
        }
        Ok(plain.is_file().then_some(Found::Plain(plain)))
    }

    /// Ok while the store can serve; otherwise the directory that is missing, for the operator.
    pub fn health(&self) -> Result<(), String> {
        if self.root.is_dir() {
            Ok(())
        } else {
            Err(self.root.display().to_string())
        }
    }

    /// A path in the store's own tmp directory for a spool or a download, under `name` (one file
    /// name, no directory, refused otherwise). `sweep_tmp` removes leftovers named `upload-*` or
    /// `push-*`; a name reused on every run (`clinvar-<source>.vcf.gz`) is overwritten instead.
    pub fn staging_path(&self, name: &str) -> Result<PathBuf, BlobError> {
        if Path::new(name).file_name() != Some(std::ffi::OsStr::new(name)) {
            return Err(BlobError::BadName(name.to_string()));
        }
        Ok(self.root.join("tmp").join(name))
    }

    /// The free space where this store writes: its tmp folder, and the folder its files end in.
    pub fn spaces(&self) -> io::Result<crate::storage::Spaces> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(probe) = &self.probe {
            return Ok((probe.0)());
        }
        let sealed = self.root.join("enc");
        let documents = if sealed.is_dir() {
            sealed
        } else {
            self.root.join("sha256")
        };
        Ok(crate::storage::Spaces {
            temporary: crate::storage::Space::of(&self.root.join("tmp"))?,
            documents: crate::storage::Space::of(&documents)?,
        })
    }

    /// Test support: this store with the free space `read` gives, whatever the disk has.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_spaces(mut self, read: impl Fn() -> crate::storage::Spaces + Send + Sync + 'static) -> BlobStore {
        self.probe = Some(crate::storage::Probe(Arc::new(read)));
        self
    }

    /// Test support: this store with every `step` failing as the system reports error `code`.
    #[cfg(any(test, feature = "testing"))]
    pub fn failing(mut self, step: Step, code: i32) -> BlobStore {
        self.fault = Some((step, code));
        self
    }

    #[cfg(any(test, feature = "testing"))]
    fn fault(&self, step: Step) -> io::Result<()> {
        match self.fault {
            Some((failing, code)) if failing == step => Err(io::Error::from_raw_os_error(code)),
            _ => Ok(()),
        }
    }

    #[cfg(not(any(test, feature = "testing")))]
    fn fault(&self, _step: Step) -> io::Result<()> {
        Ok(())
    }

    /// `error` of a write to this store, naming the disk that is full: `volume`, or the documents' disk
    /// when it holds the temporary files too.
    pub fn name_full(&self, volume: Volume, error: io::Error) -> io::Error {
        if !crate::storage::Full::unnamed(&error) {
            return error;
        }
        self.spaces().map_or(volume, |spaces| spaces.role(volume)).tag(error)
    }

    fn writing(&self, volume: Volume, error: BlobError) -> BlobError {
        match error {
            BlobError::Io(e) => BlobError::Io(self.name_full(volume, e)),
            other => other,
        }
    }

    /// Where a reviewed approval announces the provisional file it publishes at `target`, in the
    /// store's tmp folder: backups never copy it and the spool sweep leaves it. While the marker is
    /// there, rollback cleanup may remove the file. An ordinary writer that reuses the file removes
    /// the marker under the file's lock, and the file is then permanent like any other.
    fn provisional_marker(&self, target: &Path) -> PathBuf {
        let name = target.strip_prefix(&self.root).unwrap_or(target);
        let key = Sha256::digest(name.as_os_str().as_encoded_bytes());
        self.root.join("tmp").join(format!(".provisional-{}", hex::encode(key)))
    }

    /// On a volume without no-clobber publication, every writer checks the target and renames
    /// under this lock, so no rename replaces a file another writer just published. The lock file
    /// stays for the life of the store, beside the staging folder and not in it: unlinking it after
    /// a write would let a writer that opened the old file and one that creates a new file both
    /// hold "the" lock.
    fn publish_lock(&self) -> io::Result<File> {
        let mut o = fs::OpenOptions::new();
        o.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let file = o.open(self.root.join(".publish.lock"))?;
        file.lock()?;
        Ok(file)
    }

    /// Publish `tmp` at `target`, read-only. True when this file landed, false when an existing
    /// file already holds the name and is kept. A provisional file is announced by its marker
    /// before it can appear, and only a reviewed approval holding the profile's blob lock publishes
    /// one.
    fn land_at(&self, tmp: StagedTmp, target: &Path, provisional: bool) -> Result<bool, BlobError> {
        self.publish(tmp, target, provisional)
            .map_err(|e| self.writing(Volume::Documents, e))
    }

    fn publish(&self, tmp: StagedTmp, target: &Path, provisional: bool) -> Result<bool, BlobError> {
        self.fault(Step::Land)?;
        // The tmp file is this call's from here on: any failure below removes it, and its lock holds
        // until the function returns, past the publication.
        let (mut tmp, _held) = tmp.into_parts();
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        set_mode(&tmp, 0o440)?;
        let marker = if provisional {
            if exists(target)? {
                return Ok(false);
            }
            let marker = self.provisional_marker(target);
            // A marker left by an earlier publication of this name stays until that one settles.
            let created = match create_private(&marker) {
                Ok(_) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error.into()),
            };
            Some((marker, created))
        } else {
            None
        };
        let landed = loop {
            match persist_noclobber(tmp, target) {
                Ok(()) => break Ok(true),
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                    tmp = error.path;
                    if provisional {
                        break Ok(false);
                    }
                    match self.adopt_existing(target) {
                        Ok(true) => break Ok(false),
                        // The name went away or now holds another file: try again. A link that
                        // names nothing keeps the name taken, so stop instead of trying forever.
                        Ok(false) => match fs::symlink_metadata(target) {
                            Ok(meta) if meta.file_type().is_symlink() => {
                                break Err(io::Error::other(format!(
                                    "a link that names nothing holds {}",
                                    target.display()
                                ))
                                .into());
                            }
                            Ok(_) => {}
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => break Err(error.into()),
                        },
                        Err(error) => break Err(error.into()),
                    }
                }
                Err(error)
                    if error.error.kind() == io::ErrorKind::Unsupported
                        || (cfg!(unix) && error.error.raw_os_error() == Some(libc::EPERM)) =>
                {
                    // Some volumes cannot publish without replacing an existing name. A plain
                    // rename is safe once the target is checked under the publication lock.
                    break self.land_by_rename(error.path, target, provisional);
                }
                Err(error) => break Err(error.error.into()),
            }
        };
        if let Some((marker, true)) = &marker
            && !matches!(landed, Ok(true))
        {
            // The file at this name is not this approval's, so it is not provisional.
            remove_if_present(marker)?;
        }
        landed
    }

    fn land_by_rename(&self, tmp: tempfile::TempPath, target: &Path, provisional: bool) -> Result<bool, BlobError> {
        let _publishing = self.publish_lock()?;
        let taken = if provisional {
            exists(target)?
        } else {
            self.adopt_existing(target)?
        };
        if taken {
            return Ok(false);
        }
        // Nothing else renames here while this lock is held, so an entry still at the name is one
        // the file could not be opened through: a link that names nothing. The rename would replace
        // it, which the no-clobber branch refuses too.
        if exists(target)? {
            return Err(io::Error::other(format!("a link that names nothing holds {}", target.display())).into());
        }
        tmp.persist(target).map_err(|error| error.error)?;
        Ok(true)
    }

    /// Reuse the file at `path` for an ordinary write of the same bytes. A provisional file is
    /// claimed by removing its marker under the file's lock, so rollback cleanup keeps it. False
    /// when the name no longer holds the file that was opened.
    fn adopt_existing(&self, path: &Path) -> io::Result<bool> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let marker = self.provisional_marker(path);
        // A provisional publisher creates its marker before its file appears, so a file opened
        // before the marker is checked and still named by the path afterwards is permanent.
        let claim = exists(&marker)?;
        if claim {
            file.lock()?;
        }
        let meta = match path.metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if stamp(&meta) != stamp(&file.metadata()?) {
            return Ok(false);
        }
        if claim {
            remove_if_present(&marker)?;
        }
        Ok(true)
    }

    /// Publish a spool already sealed and synced for this slot, read-only. Only its name changes.
    /// The approval holds the blob lock. Until it settles, its marker leaves the file to rollback
    /// cleanup ([`BlobStore::settle_reviewed`]).
    pub(crate) fn land_reviewed(
        &self,
        claim: &Claim,
        tmp: &Path,
        slot: Slot,
        dek: &Dek,
        sha: &[u8; 32],
    ) -> Result<(), BlobError> {
        let owner = match slot {
            Slot::Profile(p) => BlobOwner::Profile(p),
            Slot::Pending(i) => BlobOwner::Pending(i),
        };
        claim.check(owner, &hex::encode(sha))?;
        let target = self.sealed_path(slot, &dek.address(sha));
        let tmp = TmpFile {
            file: File::open(tmp)?,
            path: tempfile::TempPath::try_from_path(tmp)?,
        };
        if !self.land_at(StagedTmp::File(tmp), &target, true)? {
            // A duplicate already owns this address. Check its binding before using it.
            SealedReader::open(File::open(target)?, dek, slot.id(), sha)?;
        }
        Ok(())
    }

    /// Finish or remove the exact provisional copy that the approval attempted to publish: keep it
    /// by removing its marker, or remove the file and then the marker. A copy an ordinary writer
    /// claimed has no marker and stays. Rollback removal runs under the profile's blob lock, which
    /// every other removal of the name takes too.
    pub(crate) fn settle_reviewed(
        &self,
        owner: BlobOwner,
        sha: &str,
        seal: &[u8; 32],
        keep: bool,
    ) -> Result<(), BlobError> {
        let Some(Found::Sealed { path, .. }) = self.find(owner, sha)? else {
            return self.clear_stale_marker(owner, sha);
        };
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return self.clear_stale_marker(owner, sha),
            Err(error) => return Err(error.into()),
        };
        #[cfg(test)]
        if let Some(opened) = BEFORE_REVIEWED_LOCK.with(|hook| hook.borrow_mut().take()) {
            let _ = opened.send(());
        }
        file.lock()?;
        let current = match path.metadata() {
            Ok(current) => current,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return self.clear_stale_marker(owner, sha),
            Err(error) => return Err(error.into()),
        };
        let marker = self.provisional_marker(&path);
        if stamp(&current) != stamp(&file.metadata()?) || !exists(&marker)? {
            return Ok(());
        }
        let mut header = [0; HEADER];
        file.read_exact(&mut header)?;
        let fingerprint: [u8; 32] = Sha256::digest(header).into();
        if &fingerprint == seal {
            if !keep {
                fs::remove_file(&path)?;
            }
            remove_if_present(&marker)?;
        }
        Ok(())
    }

    /// A settle that finds no file at the sealed name: an earlier settle removed the file and then
    /// failed to remove the marker. Remove it now, or the spool sweep keeps it forever. The caller
    /// holds the profile's claim of the file, which every provisional publication of the name holds
    /// too, so no newer publication of this name is between its marker and its file.
    fn clear_stale_marker(&self, owner: BlobOwner, sha: &str) -> Result<(), BlobError> {
        let (Some(slot), Some(keys)) = (owner.slot(), &self.keys) else {
            return Ok(());
        };
        let Some(dek) = keys.dek_for(slot, false)? else {
            return Ok(());
        };
        let path = self.sealed_path(slot, &dek.address(&sha_array(sha)?));
        if !exists(&path)? {
            remove_if_present(&self.provisional_marker(&path))?;
        }
        Ok(())
    }

    /// Stream into the store for `owner`, under `claim`, which must cover the bytes ([`Claim`]): bytes
    /// it does not name are refused and nothing lands. Returns (sha256 hex of the plaintext, size). Same
    /// bytes twice for one owner: one file.
    pub fn write_reader(&self, claim: &Claim, owner: BlobOwner, reader: impl Read) -> Result<(String, u64), BlobError> {
        self.put_expecting(claim, owner, reader, None)
    }

    /// `write_reader`, and with `expect` the bytes must hash to it: otherwise only the staging file goes
    /// and nothing lands, so a copy whose source holds other bytes never replaces or removes a file.
    fn put_expecting(
        &self,
        claim: &Claim,
        owner: BlobOwner,
        reader: impl Read,
        expect: Option<&str>,
    ) -> Result<(String, u64), BlobError> {
        let staged = self
            .stage_expecting(owner, reader, expect, None)
            .map_err(|e| self.writing(Volume::Temporary, e))?;
        let out = (staged.sha.clone(), staged.size);
        staged.land(claim)?;
        Ok(out)
    }

    /// A request-owned, sweep-protected directory under `root/tmp` ([`SpoolDir`]).
    pub fn spool_dir(&self) -> io::Result<SpoolDir> {
        SpoolDir::create(&self.root.join("tmp")).map_err(|e| self.name_full(Volume::Temporary, e))
    }

    /// Write `owner`'s bytes into the tmp folder and hash them, without putting them in place:
    /// [`Staged::land`] does. A writer whose rows will name the bytes lands them under its claim
    /// ([`store_claimed`]), so no removal can run between the file landing (or being found) and the
    /// rows committing.
    pub fn stage(&self, owner: BlobOwner, reader: impl Read) -> Result<Staged, BlobError> {
        self.stage_expecting(owner, reader, None, None)
            .map_err(|e| self.writing(Volume::Temporary, e))
    }

    /// Like [`BlobStore::stage`], but writes into `dir` and closes the file descriptor after
    /// `sync_all()` so large batches hold O(1) open descriptors while staying sweep-protected.
    pub fn stage_in(&self, dir: &SpoolDir, owner: BlobOwner, reader: impl Read) -> Result<Staged, BlobError> {
        self.stage_expecting(owner, reader, None, Some(dir))
            .map_err(|e| self.writing(Volume::Temporary, e))
    }

    fn stage_expecting(
        &self,
        owner: BlobOwner,
        mut reader: impl Read,
        expect: Option<&str>,
        dir: Option<&SpoolDir>,
    ) -> Result<Staged, BlobError> {
        self.fault(Step::Stage)?;
        let mismatch = |h: &str| {
            expect.is_some_and(|e| e != h).then(|| {
                BlobError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a blob read back with other bytes than its sha256",
                ))
            })
        };
        let sealing = self.sealing(owner)?;
        let (staged_tmp, mut out) = if let Some(dir) = dir {
            let (path, file) = dir.create_file(&format!("staged-{}", tmp_name()))?;
            let temp_path = match tempfile::TempPath::try_from_path(&path) {
                Ok(p) => p,
                Err(e) => {
                    let _ = fs::remove_file(&path);
                    return Err(e.into());
                }
            };
            (
                StagedTmp::InDir {
                    path: temp_path,
                    _dir: dir.clone(),
                },
                Some(file),
            )
        } else {
            let tmp = TmpFile::create(self.root.join("tmp").join(tmp_name()))?;
            (StagedTmp::File(tmp), None)
        };
        let result = (|| -> Result<(String, u64, PathBuf), BlobError> {
            let mut out_ref: &File = match (&staged_tmp, &out) {
                (StagedTmp::File(t), None) => t.file(),
                (_, Some(f)) => f,
                _ => unreachable!(),
            };
            let mut buf = vec![0u8; CHUNK];
            let (h, size, target) = if let Some((slot, dek)) = &sealing {
                let mut s = Sealing::new(dek, slot.id());
                out_ref.write_all(&[0u8; HEADER])?;
                loop {
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    out_ref.write_all(&s.feed(&buf[..n])?)?;
                }
                let (last, header, sha, size) = s.finish()?;
                if let Some(e) = mismatch(&hex::encode(sha)) {
                    return Err(e);
                }
                out_ref.write_all(&last)?;
                out_ref.seek(SeekFrom::Start(0))?;
                out_ref.write_all(&header)?;
                out_ref.flush()?;
                out_ref.sync_all()?;
                (hex::encode(sha), size, self.sealed_path(*slot, &dek.address(&sha)))
            } else {
                let mut digest = Sha256::new();
                let mut size = 0u64;
                loop {
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    digest.update(&buf[..n]);
                    out_ref.write_all(&buf[..n])?;
                    size += n as u64;
                }
                out_ref.flush()?;
                out_ref.sync_all()?;
                let h = hex::encode(digest.finalize());
                if let Some(e) = mismatch(&h) {
                    return Err(e);
                }
                let target = self.path(&h)?;
                (h, size, target)
            };
            Ok((h, size, target))
        })();
        // Close the InDir file handle immediately after sync_all so it holds 0 extra descriptors.
        drop(out.take());
        // on an error the tmp file drops here, and goes
        let (sha, size, target) = result?;
        Ok(Staged {
            store: self.clone(),
            owner,
            tmp: staged_tmp,
            target,
            sha,
            size,
        })
    }

    /// The async twin of `write_reader`, for request bodies.
    pub async fn write_async(
        &self,
        claim: &Claim,
        owner: BlobOwner,
        reader: impl AsyncRead + Unpin,
    ) -> Result<(String, u64), BlobError> {
        let staged = self.stage_async(owner, reader).await?;
        let out = (staged.sha.clone(), staged.size);
        staged.land(claim)?;
        Ok(out)
    }

    /// The async twin of [`BlobStore::stage`], for request bodies.
    pub async fn stage_async(&self, owner: BlobOwner, reader: impl AsyncRead + Unpin) -> Result<Staged, BlobError> {
        self.stage_stream(owner, reader)
            .await
            .map_err(|e| self.writing(Volume::Temporary, e))
    }

    async fn stage_stream(&self, owner: BlobOwner, mut reader: impl AsyncRead + Unpin) -> Result<Staged, BlobError> {
        self.fault(Step::Stage)?;
        let sealing = {
            let (store, owner) = (self.clone(), owner);
            // a key lookup may reach the database on a thread of its own
            tokio::task::spawn_blocking(move || store.sealing(owner))
                .await
                .map_err(|e| BlobError::Io(io::Error::other(e)))??
        };
        let tmp = TmpFile::create(self.root.join("tmp").join(tmp_name()))?;
        let result: Result<(String, u64, PathBuf), BlobError> = async {
            // a second handle of the locked file: the lock lives with `tmp`, after this one closes
            let mut out = tokio::fs::File::from_std(tmp.file().try_clone()?);
            let mut buf = vec![0u8; CHUNK];
            if let Some((slot, dek)) = &sealing {
                let mut s = Sealing::new(dek, slot.id());
                out.write_all(&[0u8; HEADER]).await?;
                loop {
                    let n = reader.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&s.feed(&buf[..n])?).await?;
                }
                let (last, header, sha, size) = s.finish()?;
                out.write_all(&last).await?;
                out.seek(SeekFrom::Start(0)).await?;
                out.write_all(&header).await?;
                out.flush().await?;
                out.sync_all().await?;
                return Ok((hex::encode(sha), size, self.sealed_path(*slot, &dek.address(&sha))));
            }
            let mut digest = Sha256::new();
            let mut size = 0u64;
            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                digest.update(&buf[..n]);
                out.write_all(&buf[..n]).await?;
                size += n as u64;
            }
            out.flush().await?;
            out.sync_all().await?;
            let h = hex::encode(digest.finalize());
            let target = self.path(&h)?;
            Ok((h, size, target))
        }
        .await;
        // on an error the tmp file drops here, and goes
        let (sha, size, target) = result?;
        Ok(Staged {
            store: self.clone(),
            owner,
            tmp: StagedTmp::File(tmp),
            target,
            sha,
            size,
        })
    }

    /// [`BlobStore::write_reader`] of bytes in memory, under `claim`.
    pub fn write_bytes(&self, claim: &Claim, owner: BlobOwner, data: &[u8]) -> Result<String, BlobError> {
        Ok(self.write_reader(claim, owner, data)?.0)
    }

    /// [`BlobStore::write_reader`] of a file, under `claim`.
    pub fn write_file(&self, claim: &Claim, owner: BlobOwner, path: &Path) -> Result<(String, u64), BlobError> {
        self.write_reader(claim, owner, File::open(path)?)
    }

    /// Whether `owner`'s blob is stored.
    pub fn exists(&self, owner: BlobOwner, sha256: &str) -> bool {
        matches!(self.find(owner, sha256), Ok(Some(_)))
    }

    /// The bytes of `owner`'s blob as a reader that can seek.
    pub fn open_seek(&self, owner: BlobOwner, sha256: &str) -> Result<BlobReader, BlobError> {
        self.fault(Step::Read)?;
        let open = |p: &Path| {
            File::open(p).map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => BlobError::NotFound,
                _ => BlobError::Io(e),
            })
        };
        // A seal can land between the path checks, or remove the plain file before we open it.
        for last in [false, true] {
            return match self.find(owner, sha256)? {
                None if !last => continue,
                None => Err(BlobError::NotFound),
                Some(Found::Plain(p)) => match open(&p) {
                    Err(BlobError::NotFound) if !last => continue,
                    file => Ok(BlobReader::Plain(self.checked_plain(owner, sha256, file?)?)),
                },
                Some(Found::Sealed { path, dek, slot, sha }) => Ok(BlobReader::Sealed(Box::new(SealedReader::open(
                    open(&path)?,
                    &dek,
                    slot.id(),
                    &sha,
                )?))),
            };
        }
        Err(BlobError::NotFound)
    }

    /// The bytes of `owner`'s blob as an async reader, with their size, for streaming a response. A
    /// sealed file's header, first record and last record are checked before this returns, so a file
    /// that does not open is an error here, while a route can still answer with an error status; a
    /// later record that fails ends the stream with an error.
    pub async fn open_async(
        &self,
        owner: BlobOwner,
        sha256: &str,
    ) -> Result<(impl AsyncRead + Send + Unpin + 'static, u64), BlobError> {
        let (store, sha) = (self.clone(), sha256.to_string());
        let (reader, first) = tokio::task::spawn_blocking(move || -> Result<_, BlobError> {
            let mut reader = store.open_seek(owner, &sha)?;
            let mut first = Vec::new();
            if matches!(reader, BlobReader::Sealed(_)) {
                first.resize(RECORD, 0);
                let n = reader.read(&mut first)?;
                first.truncate(n);
            }
            Ok((reader, first))
        })
        .await
        .map_err(|e| BlobError::Io(io::Error::other(e)))??;
        let size = reader.len()?;
        let stream: Box<dyn AsyncRead + Send + Unpin> = match reader {
            BlobReader::Plain(f) => Box::new(tokio::fs::File::from_std(f)),
            sealed @ BlobReader::Sealed(_) => {
                let (tx, rx) = tokio::sync::mpsc::channel(4);
                tokio::task::spawn_blocking(move || {
                    let mut r = sealed;
                    loop {
                        let mut buf = vec![0u8; RECORD];
                        let sent = match r.read(&mut buf) {
                            Ok(0) => return,
                            Ok(n) => {
                                buf.truncate(n);
                                tx.blocking_send(Ok(buf))
                            }
                            Err(e) => {
                                let _ = tx.blocking_send(Err(e));
                                return;
                            }
                        };
                        if sent.is_err() {
                            return; // the response was dropped
                        }
                    }
                });
                Box::new(SealedStream { rx, buf: first, at: 0 })
            }
        };
        Ok((stream, size))
    }

    /// `owner`'s blob as a file on local disk, for readers that need a path. Prefer `open_seek`: a
    /// sealed blob is decrypted whole into a temporary file here.
    pub fn with_local_copy(&self, owner: BlobOwner, sha256: &str) -> Result<LocalCopy, BlobError> {
        self.copy_locally(owner, sha256)
            .map_err(|e| self.writing(Volume::Temporary, e))
    }

    fn copy_locally(&self, owner: BlobOwner, sha256: &str) -> Result<LocalCopy, BlobError> {
        for last in [false, true] {
            match self.find(owner, sha256)? {
                None if !last => continue,
                None => return Err(BlobError::NotFound),
                Some(Found::Plain(path)) if self.keys.is_some() => match self.link_plain(owner, sha256, &path) {
                    // sealed and removed since the lookup (`seal-legacy`): look once more
                    Err(BlobError::NotFound) if !last => continue,
                    copy => return copy,
                },
                Some(found) => return self.local_copy(owner, sha256, found),
            }
        }
        Err(BlobError::NotFound)
    }

    /// A [`LocalCopy`] of the plain file at `path` as a hard link in the tmp folder, locked (shared)
    /// before the link exists, so the sweep leaves it alone from the start.
    fn link_plain(&self, owner: BlobOwner, sha256: &str, path: &Path) -> Result<LocalCopy, BlobError> {
        let not_found = |e: io::Error| match e.kind() {
            io::ErrorKind::NotFound => BlobError::NotFound,
            _ => BlobError::Io(e),
        };
        let file = File::open(path).map_err(not_found)?;
        let mut links = self
            .plain_links
            .lock()
            .map_err(|_| io::Error::other("plain link cache is unavailable"))?;
        if let Some(copy) = links.get(path).and_then(Weak::upgrade)
            && let Some(held) = &copy.held
            && let Some((dev, ino, ..)) = stamp(&held.metadata()?)
            && stamp(&file.metadata()?).is_some_and(|s| (s.0, s.1) == (dev, ino))
        {
            drop(links);
            self.checked_plain(owner, sha256, file)?;
            return Ok(LocalCopy(copy));
        }

        file.lock_shared()?;
        let link = self.root.join("tmp").join(format!("copy-{}", tmp_name()));
        if let Err(e) = link_file(path, &link) {
            if e.kind() == io::ErrorKind::NotFound {
                return Err(BlobError::NotFound);
            }
            // No link here (EPERM from protected_hardlinks, EXDEV when tmp is on another mount, a
            // filesystem without hard links): copy the bytes from the file opened above instead.
            // `drop_plain` removes the stored path without waiting for readers, and the open file
            // keeps its bytes after that, so the copy never depends on the stored path.
            drop(links);
            let bytes = file.metadata()?.len();
            self.spaces()?.check(bytes, 0).map_err(io::Error::from)?;
            let mut reader = self.checked_plain(owner, sha256, file)?;
            let mut copy = CopyFile {
                path: link,
                temporary: true,
                held: None,
            };
            let mut out = create_locked_private(&copy.path)?;
            io::copy(&mut reader, &mut out)?;
            out.flush()?;
            copy.held = Some(out);
            return Ok(LocalCopy(Arc::new(copy)));
        }
        let mut copy = CopyFile {
            path: link,
            temporary: true,
            held: None,
        };
        // Use the inode at the link even if the stored path was replaced before hard_link.
        let linked = File::open(&copy.path).map_err(not_found)?;
        linked.lock_shared()?;
        let reader = linked.try_clone()?;
        copy.held = Some(linked);
        let copy = Arc::new(copy);
        links.retain(|_, link| link.strong_count() != 0);
        links.insert(path.to_path_buf(), Arc::downgrade(&copy));
        drop(links);
        // Link creation can change ctime. Cache the stamp of the inode after that change.
        self.checked_plain(owner, sha256, reader)?;
        Ok(LocalCopy(copy))
    }

    fn local_copy(&self, owner: BlobOwner, sha256: &str, found: Found) -> Result<LocalCopy, BlobError> {
        let copy = match found {
            Found::Plain(path) => {
                self.checked_plain(owner, sha256, File::open(&path)?)?;
                CopyFile {
                    path,
                    temporary: false,
                    held: None,
                }
            }
            Found::Sealed { .. } => {
                let mut reader = self.open_seek(owner, sha256)?;
                let mut copy = CopyFile {
                    path: self.root.join("tmp").join(format!("copy-{}", tmp_name())),
                    temporary: true,
                    held: None,
                };
                let mut out = create_locked_private(&copy.path)?;
                io::copy(&mut reader, &mut out)?;
                out.flush()?;
                copy.held = Some(out);
                copy
            }
        };
        Ok(LocalCopy(Arc::new(copy)))
    }

    /// The bytes of `owner`'s blob, all in memory.
    pub fn get_bytes(&self, owner: BlobOwner, sha256: &str) -> Result<Vec<u8>, BlobError> {
        let mut out = Vec::new();
        self.open_seek(owner, sha256)?.read_to_end(&mut out)?;
        Ok(out)
    }

    /// The size of `owner`'s blob as its reader returns it.
    pub fn size(&self, owner: BlobOwner, sha256: &str) -> Result<u64, BlobError> {
        Ok(self.open_seek(owner, sha256)?.len()?)
    }

    /// Store `from`'s blob for `to` as well, for a document that moved to another profile or a held
    /// item that got one: read under `from`, written under `to`, the bytes checked against their sha256
    /// before anything lands. The `from` copy stays (the move's drop job removes it). True when a copy
    /// was made; false when `to` already holds it: a sealed copy for an owner this store seals, any copy
    /// otherwise (a plain file of the same bytes is no copy under the profile's key).
    /// `claim` must cover `to`'s copy of the bytes.
    pub fn rekey_claimed(
        &self,
        claim: &Claim,
        from: BlobOwner,
        to: BlobOwner,
        sha256: &str,
    ) -> Result<bool, BlobError> {
        if from == to {
            return Ok(false);
        }
        claim.check(to, sha256)?;
        let seals_to = to.slot().is_some() && self.keys.is_some();
        match self.find(to, sha256)? {
            Some(Found::Sealed { .. }) => return Ok(false),
            Some(Found::Plain(_)) if !seals_to => return Ok(false),
            _ => {}
        }
        let h = sha256_hex(sha256)?;
        self.put_expecting(claim, to, self.open_seek(from, sha256)?, Some(&h))?;
        Ok(true)
    }

    /// Unlink what `removal` claims: the owner's sealed copy, and the plain copy when no writer of any
    /// owner claims it. True when a file went. A file already gone is no error: two removals of one
    /// plain file may race.
    fn unlink(&self, removal: &Removal) -> Result<bool, BlobError> {
        let mut gone = self.unlink_owned(removal)?;
        if removal.plain {
            gone |= self.remove_plain(&removal.sha)?;
        }
        Ok(gone)
    }

    /// Unlink the owner's sealed copy that `removal` claims, never the plain copy: a moved document's
    /// file under the profile it left, a copy whose bytes another owner still reads. True when a file
    /// went.
    fn unlink_owned(&self, removal: &Removal) -> Result<bool, BlobError> {
        if !removal.owned {
            return Ok(false);
        }
        self.remove_sealed(removal.owner, &removal.sha)
    }

    /// The seal job's last step for one legacy plain file (`ownhealth-ops` `seal`): its plain copy, once
    /// every profile that names the bytes got a sealed copy of its own. The plain copy is held, so the
    /// holders query would keep it; what makes it free is that no holder reads it any more. `removal` is
    /// the removal claim of the plain copy (an owner of [`BlobOwner::Reference`]).
    pub fn retire_plain(&self, removal: &Removal) -> Result<bool, BlobError> {
        if removal.owner != BlobOwner::Reference {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "only a plain copy retires").into());
        }
        self.unlink(removal)
    }

    fn remove_sealed(&self, owner: BlobOwner, sha256: &str) -> Result<bool, BlobError> {
        let Some(Found::Sealed { path, .. }) = self.find(owner, sha256)? else {
            return Ok(false);
        };
        // no chmod first: a backup's hard link shares the inode and keeps its 0440
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Whether the plain copy of `sha256` is on disk.
    pub fn has_plain(&self, sha256: &str) -> Result<bool, BlobError> {
        Ok(exists(&self.path(sha256)?)?)
    }

    fn remove_plain(&self, sha256: &str) -> Result<bool, BlobError> {
        // no chmod first: a backup's hard link shares the inode and keeps its 0440
        match fs::remove_file(self.path(sha256)?) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// A test's stand-in for a lost file: `owner`'s sealed copy, with no claim.
    #[cfg(any(test, feature = "testing"))]
    pub fn drop_sealed(&self, owner: BlobOwner, sha256: &str) -> Result<bool, BlobError> {
        self.remove_sealed(owner, sha256)
    }

    /// A test's stand-in for a lost file: the plain copy, with no claim.
    #[cfg(any(test, feature = "testing"))]
    pub fn drop_plain(&self, sha256: &str) -> Result<bool, BlobError> {
        self.remove_plain(sha256)
    }

    /// A test's stand-in for lost files: `owner`'s sealed copy and the plain copy, with no claim.
    #[cfg(any(test, feature = "testing"))]
    pub fn delete(&self, owner: BlobOwner, sha256: &str) -> Result<bool, BlobError> {
        Ok(self.remove_sealed(owner, sha256)? | self.remove_plain(sha256)?)
    }

    /// Whether `owner` holds a sealed copy of `sha256` (never makes a key).
    pub fn is_sealed(&self, owner: BlobOwner, sha256: &str) -> Result<bool, BlobError> {
        Ok(matches!(self.find(owner, sha256)?, Some(Found::Sealed { .. })))
    }

    /// The sha256 of every file in the plain layout, where its name puts it, in name order.
    pub fn plain_files(&self) -> io::Result<Vec<String>> {
        Ok(self.files()?.into_keys().filter(|k| !k.contains('/')).collect())
    }

    /// After a profile delete: every sealed blob of `profile` and the key this process kept for it.
    /// The key row went with the profile, so a sealed file left behind no longer opens. True when the
    /// folder was there.
    pub fn forget_profile(&self, profile: Uuid) -> io::Result<bool> {
        self.forget_slot(Slot::Profile(profile))
    }

    /// After a pending item's key was shredded (its mail released or deleted, its document assigned):
    /// every sealed blob of the item and the key this process kept for it. True when the folder was
    /// there.
    pub fn forget_pending(&self, item: Uuid) -> io::Result<bool> {
        self.forget_slot(Slot::Pending(item))
    }

    /// Forget the key of `slot` in this process, and remove its sealed folder.
    pub fn forget_slot(&self, slot: Slot) -> io::Result<bool> {
        if let Some(keys) = &self.keys {
            keys.forget_slot(slot);
        }
        match fs::remove_dir_all(self.slot_dir(slot)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// [`BlobStore::forget_slot`] for a slot whose key is gone (a deleted profile, a settled item),
    /// unless a backup is copying the files: the key leaves this process either way, and the folder
    /// stays for the sweep, which removes it once the copy is done. `Some(true)` when the folder went,
    /// `Some(false)` when there was none, `None` when it stays.
    pub async fn forget_settled(&self, conn: &mut sqlx::PgConnection, slot: Slot) -> Result<Option<bool>, BlobError> {
        use sqlx::Connection;
        if let Some(keys) = &self.keys {
            keys.forget_slot(slot);
        }
        let mut tx = conn.begin().await.map_err(lock_error)?;
        if !claim_folders(&mut tx)
            .await
            .map_err(|e| BlobError::Io(io::Error::other(e.to_string())))?
        {
            return Ok(None);
        }
        let store = self.clone();
        let gone = tokio::task::spawn_blocking(move || store.forget_slot(slot))
            .await
            .map_err(|e| BlobError::Io(io::Error::other(e)))??;
        tx.commit().await.map_err(lock_error)?;
        Ok(Some(gone))
    }

    /// Every slot with a sealed folder in this store: `enc/<profile>` and `pending/<item>`. A folder
    /// whose name is no id is left out (and stays: nothing here made it).
    pub fn sealed_slots(&self) -> io::Result<Vec<Slot>> {
        let mut out = Vec::new();
        for (part, make) in [("enc", Slot::Profile as fn(Uuid) -> Slot), ("pending", Slot::Pending)] {
            let entries = match fs::read_dir(self.root.join(part)) {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let simple = name.len() == 32 && name.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
                if simple
                    && entry.file_type()?.is_dir()
                    && let Ok(id) = Uuid::parse_str(&name)
                {
                    out.push(make(id));
                }
            }
        }
        out.sort_by_key(|s| (matches!(s, Slot::Pending(_)), s.id()));
        Ok(out)
    }

    /// Remove every sealed folder whose key is not stored or was shredded: a process that still held
    /// a deleted profile's key (the OCR worker) can land a file after the delete removed the folder,
    /// and a released or deleted held mail and an assigned document leave their item's folder. Such a
    /// file never opens again; this removes it. A folder is made only after its key is stored
    /// (`Keyring::dek_for` commits the key first), and a shredded key never comes back, so a live
    /// folder is never removed. Keys of pending items that no longer wait are shredded first
    /// (`keys::shred_pending_orphans`). While a backup copies the files, the sweep removes nothing
    /// ([`claim_folders`]): the next one does. Only a store whose keys live in the database sweeps.
    /// Returns how many folders went, or the first folder that could not go, after it tried them all.
    pub async fn sweep_unkeyed(&self, conn: &mut sqlx::PgConnection) -> Result<usize, BlobError> {
        use sqlx::Connection;
        let Some(keys) = self.keys.as_ref().filter(|k| k.stored()) else {
            return Ok(0);
        };
        crate::keys::shred_pending_orphans(&mut *conn).await?;
        let mut tx = conn.begin().await.map_err(lock_error)?;
        if !claim_folders(&mut tx)
            .await
            .map_err(|e| BlobError::Io(io::Error::other(e.to_string())))?
        {
            return Ok(0);
        }
        let store = self.clone();
        let slots = tokio::task::spawn_blocking(move || store.sealed_slots())
            .await
            .map_err(|e| BlobError::Io(io::Error::other(e)))??;
        if slots.is_empty() {
            return Ok(0);
        }
        let live = crate::keys::live(&mut tx, &slots).await?;
        let gone: Vec<Slot> = slots.into_iter().filter(|s| !live.contains(s)).collect();
        for slot in &gone {
            keys.forget_slot(*slot);
        }
        // every folder gets its try: one that cannot go does not keep the others; the first failure
        // is the answer once all were tried
        let store = self.clone();
        let (removed, failed) = tokio::task::spawn_blocking(move || {
            let (mut removed, mut failed) = (0, None);
            for slot in gone {
                match store.forget_slot(slot) {
                    Ok(true) => removed += 1,
                    Ok(false) => {}
                    Err(e) => {
                        // a Slot prints its ids only, never a hash or a key
                        tracing::warn!(error = %e, ?slot, "a sealed folder whose key is gone could not be removed");
                        failed.get_or_insert(e);
                    }
                }
            }
            (removed, failed)
        })
        .await
        .map_err(|e| BlobError::Io(io::Error::other(e)))?;
        tx.commit().await.map_err(lock_error)?;
        match failed {
            Some(e) => Err(BlobError::Io(e)),
            None => Ok(removed),
        }
    }

    /// Remove temporary files last modified more than `older_than` ago under `root/tmp`.
    /// This covers uploads, inbox pushes, decrypted copies, brand downloads, blob spools, and
    /// `.init-*` staging files. A file whose owner holds its lock stays until the owner closes it
    /// ([`TmpFile`], [`LocalCopy`]), whatever its name.
    /// Returns how many files were removed.
    pub fn sweep_tmp(&self, older_than: std::time::Duration) -> io::Result<usize> {
        let dir = self.root.join("tmp");
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let now = std::time::SystemTime::now();
        let mut removed = 0;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if meta.is_dir() {
                if name.starts_with("batch-") || name.starts_with(".init-dir-") {
                    let age = meta.modified().ok().and_then(|m| now.duration_since(m).ok());
                    if age.is_some_and(|a| a > older_than) && remove_dir_if_unlocked(&entry.path(), older_than)? {
                        removed += 1;
                    }
                }
                continue;
            }
            let spool = ["upload-", "push-", "copy-", "brands-", ".init-"]
                .iter()
                .any(|p| name.starts_with(p));
            let ours = spool || (name.len() == 32 && name.bytes().all(|c| c.is_ascii_hexdigit()));
            if !ours || !meta.is_file() {
                continue;
            }
            let age = meta.modified().ok().and_then(|m| now.duration_since(m).ok());
            // a file whose owner still holds its lock (a stage waiting for its claim, a decrypted copy
            // in use) stays however old it is; one whose handle closed goes
            if age.is_some_and(|a| a > older_than) && remove_if_unlocked(&entry.path(), older_than)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Every blob file of this store, keyed as [`tree_files`] keys them.
    pub fn files(&self) -> io::Result<BTreeMap<String, PathBuf>> {
        tree_files(&self.root)
    }

    /// Hard-link (or copy, across disks) every blob file of this store into the blob tree at `dest`,
    /// in the same layout: a backup's `blobs/`. Blobs never change, so a link is a copy.
    pub fn copy_into(&self, dest: &Path) -> io::Result<()> {
        for part in TREE_PARTS {
            let src = self.root.join(part);
            if src.is_dir() {
                copy_tree(&src, &dest.join(part))?;
            }
        }
        Ok(())
    }

    /// The [`tree_files`] key of `owner`'s copy of `sha256`: `<profile>/<address>` or
    /// `pending/<item>/<address>` for a sealed copy, else the sha256 itself (also when no copy is
    /// there, so a check reports it missing).
    pub fn key_of(&self, owner: BlobOwner, sha256: &str) -> Result<String, BlobError> {
        Ok(match self.find(owner, sha256)? {
            Some(Found::Sealed { slot, dek, sha, .. }) => slot_key(slot, &dek.address(&sha)),
            _ => sha256_hex(sha256)?,
        })
    }

    /// Put the file `from` of a backup's blob tree where its `key` says, copied whole, flushed to
    /// disk, made read-only and then renamed, so a blob is never there half or writable; every folder
    /// from its own up to the root is flushed after the rename. A key that is not one
    /// ([`tree_files`]) is refused. False when the file is there already: a resumed restore checked
    /// its bytes first ([`check_restore_target`]), and it is made read-only and its folders flushed
    /// too, in case an older placement stopped between its rename and those steps. An error names
    /// the destination. A restore writes a store that nothing reads yet, outside any transaction, so
    /// `claim` is the audited escape ([`Claim::unclaimed`]); a transaction's claim names no backup key.
    pub fn place(&self, claim: &Claim, key: &str, from: &Path) -> Result<bool, BlobError> {
        if claim.unclaimed_reason().is_none() {
            return Err(BlobError::Io(io::Error::other(
                "a restore places its files under the audited escape, never a transaction's claim",
            )));
        }
        let target = self
            .root
            .join(tree_rel(key).ok_or_else(|| BlobError::BadName(key.to_string()))?);
        let named = |e: io::Error| {
            BlobError::Io(io::Error::new(
                e.kind(),
                format!("cannot place blob {key} at {}: {e}", target.display()),
            ))
        };
        let parent = target.parent().unwrap_or(&self.root);
        if target.exists() {
            set_mode(&target, 0o440).map_err(named)?;
            // An older placement may have stopped after its rename and before these flushes, and one
            // from before this check flushed its bytes may have renamed them unflushed.
            sync_file(&target).map_err(named)?;
            sync_folders_up_to(parent, &self.root).map_err(named)?;
            return Ok(false);
        }
        fs::create_dir_all(parent).map_err(named)?;
        let part = restore_part_path(&target, key);
        let placed = fs::copy(from, &part)
            .and_then(|_| sync_file(&part))
            .and_then(|_| set_mode(&part, 0o440))
            .and_then(|_| rename_part(&part, &target));
        if let Err(e) = placed {
            let _ = fs::remove_file(&part);
            return Err(named(e));
        }
        // The new name, and every folder up to the root, are on disk before the restore goes on: a
        // power cut after the restore returns leaves no empty or missing file that the database
        // names. A folder that is there already may be one an earlier place made and never flushed.
        sync_folders_up_to(parent, &self.root).map_err(named)?;
        Ok(true)
    }
}

#[cfg(test)]
type PartHook = Box<dyn FnOnce(&Path)>;

// Run with the `.part` path right before [`BlobStore::place`] renames it, in this test thread only.
#[cfg(test)]
thread_local! {
    static BEFORE_PLACE_RENAME: std::cell::RefCell<Option<PartHook>> = const { std::cell::RefCell::new(None) };
}

// Every path [`sync_file`] or [`sync_folder`] made durable, in this test thread only.
#[cfg(test)]
thread_local! {
    static SYNCED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Flush the file at `path` to disk.
fn sync_file(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()?;
    #[cfg(test)]
    SYNCED.with(|synced| synced.borrow_mut().push(path.to_path_buf()));
    Ok(())
}

/// Flush the folder at `path` to disk: the names in it, of files and folders made or renamed there.
fn sync_folder(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(test)]
    SYNCED.with(|synced| synced.borrow_mut().push(path.to_path_buf()));
    Ok(())
}

/// Flush `folder` and every folder above it up to and including `root`, which holds it.
fn sync_folders_up_to(folder: &Path, root: &Path) -> io::Result<()> {
    for f in folder.ancestors() {
        sync_folder(f)?;
        if f == root {
            break;
        }
    }
    Ok(())
}

/// Flush the store's root, which holds `tmp` and `sha256`, and every folder above it, so the names
/// that lead to the store survive a power cut. It runs on every open: a folder that is there already
/// may be one an earlier open made and stopped before it flushed. A relative root is taken from the
/// current folder. A folder above the root that this user may not read is skipped, so a store below
/// such a folder still opens.
fn flush_store_names(root: &Path) -> io::Result<()> {
    let root = std::path::absolute(root)?;
    for f in root.ancestors() {
        match sync_folder(f) {
            Err(e) if f != root && e.kind() == io::ErrorKind::PermissionDenied => {}
            done => done?,
        }
    }
    Ok(())
}

/// The last step of [`BlobStore::place`]: the `.part` file takes the blob's name.
fn rename_part(part: &Path, target: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(observe) = BEFORE_PLACE_RENAME.with(|hook| hook.borrow_mut().take()) {
        observe(part);
    }
    fs::rename(part, target)
}

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let (from, to) = (entry.path(), dst.join(entry.file_name()));
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else if fs::hard_link(&from, &to).is_err() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            walk(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

/// The folders of a blob tree, plain then sealed.
const TREE_PARTS: [&str; 3] = ["sha256", "enc", "pending"];

/// Where a [`tree_files`] key sits inside a blob tree; None for a string that is not a key.
fn tree_rel(key: &str) -> Option<PathBuf> {
    let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    let sealed = |part: &str, id: &str, a: &str| Path::new(part).join(id).join(&a[..2]).join(&a[2..4]).join(a);
    if let Some(rest) = key.strip_prefix("pending/") {
        return match rest.split_once('/') {
            Some((i, a)) if hex(i, 32) && hex(a, 64) => Some(sealed("pending", i, a)),
            _ => None,
        };
    }
    match key.split_once('/') {
        None if hex(key, 64) => Some(Path::new("sha256").join(&key[..2]).join(&key[2..4]).join(key)),
        Some((p, a)) if hex(p, 32) && hex(a, 64) => Some(sealed("enc", p, a)),
        _ => None,
    }
}

/// Temporary sibling used by blob placement and recognized by a checkpointed retry.
fn restore_part_path(target: &Path, key: &str) -> PathBuf {
    target.with_file_name(format!(".{}.part", key.replace('/', "-")))
}

/// References a restore could not recover, by [`BlobOwner::loss_id`]. The file lives outside
/// `TREE_PARTS`, so only the omissions in the manifest travel with an archive.
pub type RestoreLosses = BTreeMap<Uuid, BTreeSet<String>>;

const RESTORE_LOSSES: &str = ".restore-losses.json";

/// Random bytes in the name of a staged loss record.
const STAGED_LOSSES_TOKEN: usize = 8;

/// The name [`write_restore_losses`] stages the loss record under, at the store root.
fn staged_loss_record() -> String {
    format!("{RESTORE_LOSSES}.{}.tmp", crate::ids::token_hex(STAGED_LOSSES_TOKEN))
}

fn is_staged_loss_record(rel: &Path) -> bool {
    rel.to_str()
        .and_then(|name| {
            name.strip_prefix(RESTORE_LOSSES)?
                .strip_prefix('.')?
                .strip_suffix(".tmp")
        })
        .is_some_and(|token| {
            token.len() == 2 * STAGED_LOSSES_TOKEN && token.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        })
}

fn sha256_reader(mut reader: impl Read) -> io::Result<String> {
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(hex::encode(digest.finalize()))
}

/// A fresh restore needs a store without files. A checkpointed retry may find the
/// loss record and complete blobs from the same archive. Discard interrupted copies
/// of those blobs, and a loss record staged by an interrupted write, after the store
/// passes inspection.
pub fn check_restore_target(
    settings: &crate::config::Settings,
    expected: &BTreeMap<&str, &str>,
    resuming: bool,
) -> io::Result<()> {
    let root = settings.blobs_path();
    match restore_files_match(&root, expected, resuming) {
        Ok(None) => Ok(()),
        Ok(Some(path)) => {
            let action = if resuming {
                "contains files outside this restore or files that differ from the backup"
            } else {
                "is not empty"
            };
            let remedy = if resuming {
                "Use the blob store for this restore"
            } else {
                "Start a new restore with an empty blob store"
            };
            Err(io::Error::other(format!(
                "the target blob store {} {action}. Found {}. {remedy}",
                root.display(),
                path.display()
            )))
        }
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("cannot inspect the target blob store {}: {error}", root.display()),
        )),
    }
}

fn restore_files_match(root: &Path, expected: &BTreeMap<&str, &str>, resuming: bool) -> io::Result<Option<PathBuf>> {
    let mut expected_paths = BTreeMap::new();
    let mut expected_parts = BTreeSet::new();
    for (&key, &digest) in expected {
        if let Some(path) = tree_rel(key) {
            if resuming {
                expected_parts.insert(restore_part_path(&path, key));
            }
            expected_paths.insert(path, digest);
        }
    }
    let mut parts = Vec::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(dir) = directories.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if dir == root && e.kind() == io::ErrorKind::NotFound && !root.is_symlink() => return Ok(None),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            let rel = path.strip_prefix(root).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} is outside the blob root", path.display()),
                )
            })?;
            let loss_record = rel == Path::new(RESTORE_LOSSES);
            if kind.is_dir() {
                if loss_record || expected_paths.contains_key(rel) || expected_parts.contains(rel) {
                    return Ok(Some(path));
                }
                directories.push(path);
                continue;
            }
            if !resuming || !kind.is_file() {
                return Ok(Some(path));
            }
            if loss_record {
                continue;
            }
            if expected_parts.contains(rel) || is_staged_loss_record(rel) {
                parts.push(path);
                continue;
            }
            let Some(&digest) = expected_paths.get(rel) else {
                return Ok(Some(path));
            };
            if sha256_reader(File::open(&path)?)? != digest {
                return Ok(Some(path));
            }
        }
    }
    for part in parts {
        fs::remove_file(&part)
            .map_err(|error| io::Error::new(error.kind(), format!("cannot remove {}: {error}", part.display())))?;
    }
    Ok(None)
}

/// Read the omissions accepted in this store by a restore.
pub fn read_restore_losses(settings: &crate::config::Settings) -> io::Result<RestoreLosses> {
    let dir = settings.blobs_path();
    let file = dir.join(RESTORE_LOSSES);
    let read = || -> io::Result<RestoreLosses> {
        if !crate::keyfile::owner_writes_only(&file, false, "restore losses").map_err(io::Error::other)? {
            return Ok(RestoreLosses::new());
        }
        check_loss_dir(&dir)?;
        Ok(serde_json::from_reader(File::open(&file)?)?)
    };
    read().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("cannot read restore losses from {}: {e}", file.display()),
        )
    })
}

/// Record this restore's expected omissions. A matching record may already exist on retry.
pub fn record_restore_losses(settings: &crate::config::Settings, expected: &RestoreLosses) -> io::Result<()> {
    let stored = read_restore_losses(settings)?;
    if !stored.is_empty() && stored != *expected {
        return Err(io::Error::other(format!(
            "the loss record in the target blob store {} differs from the losses for this restore",
            settings.blobs_path().display()
        )));
    }
    if stored != *expected {
        write_restore_losses(settings, expected)?;
    }
    Ok(())
}

fn check_loss_dir(dir: &Path) -> io::Result<()> {
    crate::keyfile::owner_writes_only(&fs::canonicalize(dir)?, true, "blob store").map_err(io::Error::other)?;
    Ok(())
}

/// Replace the loss record while holding the keyring lock. A crash leaves the old or new record.
pub fn write_restore_losses(settings: &crate::config::Settings, losses: &RestoreLosses) -> io::Result<()> {
    let dir = settings.blobs_path();
    let staged = dir.join(staged_loss_record());
    let write = || -> io::Result<()> {
        make_folder(&dir)?;
        check_loss_dir(&dir)?;
        let mut f = create_private(&staged)?;
        serde_json::to_writer(&mut f, losses)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&staged, dir.join(RESTORE_LOSSES))?;
        #[cfg(unix)]
        File::open(&dir)?.sync_all()?;
        Ok(())
    };
    write().map_err(|e| {
        let _ = fs::remove_file(staged);
        io::Error::new(
            e.kind(),
            format!("cannot write restore losses in {}: {e}", dir.display()),
        )
    })
}

/// Whether `path` lies in the configured blob folder: the keyring folder must not, or every backup
/// would copy it (`keyfile::check_folder`).
pub fn in_blob_folder(settings: &crate::config::Settings, path: &Path) -> Result<bool, crate::keys::KeyError> {
    crate::keyfile::inside(path, &settings.blobs_path())
}

/// Every blob file of the tree at `root` (a store, or a backup's `blobs/`), in path order, keyed the
/// way a backup manifest lists it: a plain blob by its file name (its sha256), a profile's sealed one
/// as `<profile>/<file name>` (its address), a pending item's as `pending/<item>/<file name>`. A file
/// that is not where its key puts it (another shard, a name that is no key, a file elsewhere under
/// `enc/` or `pending/`) is keyed `?/<its path in the tree>`: no manifest lists that key and no restore
/// places it, and it never replaces the file its name stands for.
pub fn tree_files(root: &Path) -> io::Result<BTreeMap<String, PathBuf>> {
    let mut out = BTreeMap::new();
    for part in TREE_PARTS {
        let dir = root.join(part);
        let mut files = Vec::new();
        if dir.is_dir() {
            walk(&dir, &mut files)?;
        }
        files.sort();
        for p in files {
            let rel = p.strip_prefix(root).unwrap_or(&p).to_path_buf();
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let key = match part {
                "sha256" => name,
                _ => {
                    let lead = if part == "pending" { "pending/" } else { "" };
                    match p.strip_prefix(&dir).ok().and_then(|r| r.components().next()) {
                        Some(id) => format!("{lead}{}/{name}", id.as_os_str().to_string_lossy()),
                        None => name,
                    }
                }
            };
            let key = match tree_rel(&key) {
                Some(at) if at == rel => key,
                _ => format!("?/{}", rel.to_string_lossy()),
            };
            out.insert(key, p);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> BlobOwner {
        BlobOwner::Profile(uuid::Uuid::nil())
    }

    /// Whether `T` is `Clone`, read at compile time: the method of `Probe<T>` exists only when it is,
    /// and the one of `&Probe<T>` is found after it otherwise.
    struct Probe<T>(std::marker::PhantomData<T>);

    trait CloneProbe {
        fn is_clone(&self) -> bool {
            true
        }
    }

    impl<T: Clone> CloneProbe for Probe<T> {}

    trait AnyProbe {
        fn is_clone(&self) -> bool {
            false
        }
    }

    impl<T> AnyProbe for &Probe<T> {}

    /// A claim is one value per acquisition: no copy of it outlives the landing it was moved into.
    #[test]
    #[allow(
        clippy::needless_borrow,
        reason = "the probe resolves on `&Probe<T>`: without the borrow a type that is not Clone has no method"
    )]
    fn a_claim_cannot_be_copied() {
        assert!(
            (&Probe::<BlobOwner>(std::marker::PhantomData)).is_clone(),
            "the probe sees a Clone type"
        );
        assert!(
            !(&Probe::<Claim>(std::marker::PhantomData)).is_clone(),
            "a claim can be cloned"
        );
    }

    #[test]
    fn resumed_restore_refuses_other_bytes_at_an_expected_path() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let settings = crate::config::Settings {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let original = b"original backup bytes";
        let digest = sha256_reader(&original[..])?;
        let expected = BTreeMap::from([(digest.as_str(), digest.as_str())]);
        let relative = tree_rel(&digest).expect("a SHA-256 digest is a plain blob key");
        let target = settings.blobs_path().join(relative);
        fs::create_dir_all(target.parent().expect("a blob path has a shard directory"))?;
        fs::write(&target, b"unrelated blob bytes")?;
        check_restore_target(&settings, &expected, true).expect_err("resume must compare the digest");
        assert_eq!(fs::read(&target)?, b"unrelated blob bytes");
        fs::write(&target, original)?;
        check_restore_target(&settings, &expected, true)?;
        Ok(())
    }

    /// A stop inside `write_restore_losses` leaves its staged record in the store root. A resumed
    /// restore removes that file and still refuses any other name.
    #[test]
    fn resumed_restore_removes_only_a_staged_loss_record() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let settings = crate::config::Settings {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let root = settings.blobs_path();
        fs::create_dir_all(&root)?;
        let expected = BTreeMap::new();
        // The name and mode that write_restore_losses gives the file before the rename.
        let staged_name = staged_loss_record();
        let staged = root.join(&staged_name);
        drop(create_private(&staged)?);
        let strays = [
            root.join(format!("{RESTORE_LOSSES}.tmp")),
            root.join(format!("{RESTORE_LOSSES}.not-a-token.tmp")),
            root.join("sha256").join(&staged_name),
        ];
        for stray in strays {
            fs::create_dir_all(stray.parent().expect("a stray file has a folder"))?;
            fs::write(&stray, b"{}")?;
            let error = check_restore_target(&settings, &expected, true).expect_err("a stray file is refused");
            assert!(error.to_string().contains(&stray.display().to_string()), "{error}");
            assert!(staged.exists() && stray.exists());
            fs::remove_file(&stray)?;
        }
        check_restore_target(&settings, &expected, false).expect_err("a new restore needs an empty store");
        check_restore_target(&settings, &expected, true)?;
        assert!(!staged.exists(), "the staged loss record was left behind");
        Ok(())
    }

    /// A directory where a resumed restore expects an interrupted copy (`.part`) is refused by its
    /// path: placement could never write the copy there.
    #[test]
    fn resumed_restore_refuses_a_directory_at_an_expected_part_path() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let settings = crate::config::Settings {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let digest = sha256_reader(&b"backup bytes"[..])?;
        let expected = BTreeMap::from([(digest.as_str(), digest.as_str())]);
        let relative = tree_rel(&digest).expect("a SHA-256 digest is a plain blob key");
        let part = settings.blobs_path().join(restore_part_path(&relative, &digest));
        fs::create_dir_all(&part)?;
        let error = check_restore_target(&settings, &expected, true).expect_err("a directory at a .part path");
        assert!(error.to_string().contains(&part.display().to_string()), "{error}");
        assert!(part.is_dir());
        Ok(())
    }

    #[test]
    fn resumed_restore_refuses_a_different_nonempty_loss_record() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let settings = crate::config::Settings {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let profile = Uuid::new_v4();
        let expected = RestoreLosses::from([(profile, BTreeSet::from(["a".repeat(64)]))]);
        let stored = RestoreLosses::from([(profile, BTreeSet::from(["b".repeat(64)]))]);
        write_restore_losses(&settings, &stored)?;

        let error = record_restore_losses(&settings, &expected).expect_err("resume must refuse a different record");
        assert!(
            error.to_string().contains("differs from the losses for this restore"),
            "{error}"
        );
        assert_eq!(read_restore_losses(&settings)?, stored);
        record_restore_losses(&settings, &stored)?;
        Ok(())
    }

    #[test]
    fn open_seek_reads_from_any_offset() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let h = store.write_bytes(&Claim::unclaimed("test"), owner(), b"Carmen Ortega, LabNorte")?;
        let mut r = store.open_seek(owner(), &h)?;
        r.seek(io::SeekFrom::Start(15))?;
        let mut tail = String::new();
        r.read_to_string(&mut tail)?;
        assert_eq!(tail, "LabNorte");
        assert!(matches!(
            store.open_seek(owner(), &"0".repeat(64)),
            Err(BlobError::NotFound)
        ));
        assert!(matches!(
            store.open_seek(owner(), "../etc/passwd"),
            Err(BlobError::BadHash)
        ));
        Ok(())
    }

    #[test]
    fn local_copy_holds_the_bytes() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let data = b"SQLite format 3\0 synthetic Rivera family export";
        let h = store.write_bytes(&Claim::unclaimed("test"), owner(), data)?;
        let copy = store.with_local_copy(BlobOwner::Reference, &h.to_uppercase())?;
        assert_eq!(fs::read(copy.path())?, data);
        assert!(matches!(
            store.with_local_copy(owner(), &"0".repeat(64)),
            Err(BlobError::NotFound)
        ));
        assert!(matches!(
            store.with_local_copy(owner(), "nope"),
            Err(BlobError::BadHash)
        ));
        Ok(())
    }

    #[test]
    fn dropping_a_local_copy_leaves_the_stored_blob() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let data = b"##fileformat=VCFv4.2 synthetic Rivera calls";
        let h = store.write_bytes(&Claim::unclaimed("test"), owner(), data)?;
        let copy = store.with_local_copy(owner(), &h)?;
        assert_eq!(fs::read(copy.path())?, data);
        drop(copy);
        assert_eq!(store.get_bytes(owner(), &h)?, data);
        assert!(store.exists(owner(), &h));
        let again = store.with_local_copy(owner(), &h)?;
        assert_eq!(fs::read(again.path())?, data);
        Ok(())
    }

    #[test]
    fn staging_paths_sit_in_tmp_under_their_own_name() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let p = store.staging_path("upload-0123abcd")?;
        assert_eq!(p, dir.path().join("tmp").join("upload-0123abcd"));
        File::create(&p)?.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))?;
        assert_eq!(store.sweep_tmp(std::time::Duration::from_secs(3600))?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn an_upload_spool_is_readable_by_its_user_only() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let p = store.staging_path("upload-0123abcd")?;
        let mut f = create_spool(&p).await?;
        f.write_all(b"Carmen Ortega, LabNorte").await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&p)?.permissions().mode() & 0o777, 0o600);
        }
        assert!(create_spool(&p).await.is_err(), "an existing spool opened again");
        Ok(())
    }

    #[test]
    fn staging_path_takes_one_plain_file_name_only() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        for bad in ["../x", "/x", "a/b", "", ".", "..", "x/"] {
            assert!(matches!(store.staging_path(bad), Err(BlobError::BadName(_))), "{bad:?}");
        }
        assert_eq!(
            store.staging_path("push-ab12")?,
            dir.path().join("tmp").join("push-ab12")
        );
        Ok(())
    }

    #[test]
    fn health_names_the_missing_directory() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("blobs");
        let store = BlobStore::new(&root)?;
        assert_eq!(store.health(), Ok(()));
        fs::remove_dir_all(&root)?;
        assert_eq!(store.health(), Err(root.display().to_string()));
        Ok(())
    }

    #[tokio::test]
    async fn open_async_streams_the_bytes_with_their_size() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let h = store.write_bytes(&Claim::unclaimed("test"), owner(), b"LabNorte lipid panel")?;
        let (mut r, size) = store.open_async(owner(), &h).await?;
        let mut out = Vec::new();
        r.read_to_end(&mut out).await?;
        assert_eq!((out.as_slice(), size), (&b"LabNorte lipid panel"[..], 20));
        assert!(matches!(
            store.open_async(owner(), &"0".repeat(64)).await,
            Err(BlobError::NotFound)
        ));
        Ok(())
    }

    #[test]
    fn sweep_tmp_removes_only_old_spools() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let tmp = dir.path().join("tmp");
        fs::create_dir_all(&tmp)?;
        let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        for (name, old) in [
            ("upload-0123abcd".to_string(), true),
            ("push-0123abcd".to_string(), true),
            ("a".repeat(32), true),
            ("copy-0123abcd".to_string(), true),
            ("brands-0123abcd-epic.json".to_string(), true),
            (".init-0123abcd".to_string(), true),
            (".init-abcdef12".to_string(), false),
            ("upload-fresh".to_string(), false),
            ("brands-0123abcd-oracle.json".to_string(), false),
            ("notes.txt".to_string(), true),
        ] {
            let f = File::create(tmp.join(name))?;
            if old {
                f.set_modified(two_hours_ago)?;
            }
        }
        let one_hour = std::time::Duration::from_secs(3600);
        assert_eq!(store.sweep_tmp(one_hour)?, 6);
        let mut left = Vec::new();
        for e in fs::read_dir(&tmp)? {
            left.push(e?.file_name().to_string_lossy().into_owned());
        }
        left.sort();
        assert_eq!(
            left,
            [
                ".init-abcdef12",
                "brands-0123abcd-oracle.json",
                "notes.txt",
                "upload-fresh"
            ]
        );
        assert_eq!(store.sweep_tmp(one_hour)?, 0);
        Ok(())
    }

    /// A stage that waits (for its claim, for a lock plan) keeps its tmp file locked, so the sweep leaves
    /// it however old it is, while an old file of the same kind of name that no handle holds goes.
    #[test]
    fn the_spool_sweep_leaves_a_live_stage_and_takes_an_abandoned_one() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let staged = store.stage(BlobOwner::Reference, &b"synthetic staged bytes"[..])?;
        let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        staged.tmp.file().set_modified(two_hours_ago)?;
        let abandoned = dir.path().join("tmp").join("b".repeat(32));
        File::create(&abandoned)?.set_modified(two_hours_ago)?;
        assert_eq!(store.sweep_tmp(std::time::Duration::from_secs(3600))?, 1);
        assert!(staged.tmp.path().exists(), "the sweep removed a live stage");
        assert!(!abandoned.exists(), "the sweep left an abandoned stage");
        let path = staged.tmp.path().to_path_buf();
        staged.land(&Claim::unclaimed("test"))?;
        assert!(!path.exists());
        assert_eq!(
            store.get_bytes(BlobOwner::Reference, &sha256_of(b"synthetic staged bytes"))?,
            b"synthetic staged bytes"
        );
        Ok(())
    }

    /// A landing that fails before it publishes (a file where the shard folder must go) still removes its
    /// tmp file: cleanup stays with the staged bytes until they are in place.
    #[test]
    fn a_landing_that_fails_before_it_publishes_removes_its_tmp_file() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let bytes = b"synthetic bytes whose folder cannot be made";
        let sha = sha256_of(bytes);
        fs::create_dir_all(dir.path().join("sha256"))?;
        File::create(dir.path().join("sha256").join(&sha[..2]))?;
        let staged = store.stage(BlobOwner::Reference, &bytes[..])?;
        let tmp = staged.tmp.path().to_path_buf();
        assert!(tmp.exists());
        assert!(
            staged.land(&Claim::unclaimed("test")).is_err(),
            "the landing published under a file"
        );
        assert!(!tmp.exists(), "a failed landing left its tmp file behind");
        Ok(())
    }

    /// The staged copy reads back the bytes it will land, sealed or not, whatever the source does after.
    #[test]
    fn a_stage_reads_back_its_own_bytes() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        for store in [
            BlobStore::new(dir.path().join("plain"))?,
            sealing_store(&dir.path().join("sealed"))?,
        ] {
            let owner = BlobOwner::Profile(Uuid::from_u128(7));
            let staged = store.stage(owner, &b"PK synthetic export"[..])?;
            let mut read = Vec::new();
            staged.reader()?.read_to_end(&mut read)?;
            assert_eq!(read, b"PK synthetic export");
        }
        Ok(())
    }

    #[test]
    fn the_spool_sweep_leaves_an_old_locked_init_file() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let path = store.staging_path(".init-held")?;
        let file = create_private(&path)?;
        file.lock()?;
        let hour = std::time::Duration::from_secs(3600);
        file.set_modified(std::time::SystemTime::now() - 2 * hour)?;
        assert_eq!(store.sweep_tmp(hour)?, 0);
        assert!(path.exists());
        drop(file);
        assert_eq!(store.sweep_tmp(hour)?, 1);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn spool_dir_is_sweep_protected_while_live_and_swept_when_abandoned() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let spool = store.spool_dir()?;
        let (part, mut f) = spool.create_file("part-1.pdf")?;
        f.write_all(b"%PDF-1.4 synthetic spool dir part")?;
        drop(f);
        let staged = store.stage_in(&spool, BlobOwner::Reference, File::open(&part)?)?;
        let staged_path = staged.tmp.path().to_path_buf();
        assert!(part.exists() && staged_path.exists());
        let hour = std::time::Duration::from_secs(3600);
        // Age the spool directory past one hour: while SpoolDir lives, sweep_tmp leaves it alone.
        let old = std::time::SystemTime::now() - 2 * hour;
        File::open(spool.path())?.set_modified(old)?;
        assert_eq!(store.sweep_tmp(hour)?, 0, "live SpoolDir must not be swept");
        assert!(part.exists() && staged_path.exists());
        staged.land(&Claim::unclaimed("test"))?;
        assert!(store.exists(BlobOwner::Reference, &sha256_of(b"%PDF-1.4 synthetic spool dir part")));
        // Dropping SpoolDir cleans up the directory immediately.
        let live_path = spool.path().to_path_buf();
        drop(spool);
        assert!(!live_path.exists());
        // An abandoned (unlocked) batch-* directory older than an hour IS swept.
        let abandoned = dir.path().join("tmp").join("batch-abandoned");
        fs::create_dir_all(&abandoned)?;
        create_private(&abandoned.join(".lock"))?;
        create_private(&abandoned.join("leftover"))?;
        File::open(&abandoned)?.set_modified(old)?;
        assert_eq!(store.sweep_tmp(hour)?, 1, "abandoned SpoolDir must be swept");
        assert!(!abandoned.exists());
        Ok(())
    }

    /// A decrypted local copy that a long import still reads (an Apple Health export, a Gadgetbridge
    /// database) outlives the sweep's age bound: the sweep leaves it while its LocalCopy lives, in
    /// this process or another, and removes it once that is gone and the copy is old.
    #[test]
    fn the_spool_sweep_leaves_a_local_copy_that_is_still_read() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let p = BlobOwner::Profile(Uuid::new_v4());
        let h = store.write_bytes(&Claim::unclaimed("test"), p, b"Apple Health export of Alex Rivera")?;
        let copy = store.with_local_copy(p, &h)?;
        let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        File::options()
            .write(true)
            .open(copy.path())?
            .set_modified(two_hours_ago)?;
        let one_hour = std::time::Duration::from_secs(3600);
        assert_eq!(store.sweep_tmp(one_hour)?, 0, "the sweep removed a copy still in use");
        assert_eq!(fs::read(copy.path())?, b"Apple Health export of Alex Rivera");
        // a copy a killed process left holds no lock: it goes
        let left = copy.path().to_path_buf();
        fs::copy(copy.path(), dir.path().join("tmp").join("copy-killed"))?;
        File::options()
            .write(true)
            .open(dir.path().join("tmp").join("copy-killed"))?
            .set_modified(two_hours_ago)?;
        assert_eq!(store.sweep_tmp(one_hour)?, 1);
        drop(copy);
        assert!(!left.exists());
        Ok(())
    }

    #[test]
    fn every_read_names_its_owner() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        let h = store.write_bytes(&Claim::unclaimed("test"), owner(), b"Rivera family lipid panel")?;
        assert!(store.exists(owner(), &h));
        assert_eq!(store.size(owner(), &h)?, 25);
        assert_eq!(
            store.get_bytes(BlobOwner::Pending(Uuid::nil()), &h)?,
            b"Rivera family lipid panel"
        );
        assert!(!store.exists(BlobOwner::Reference, &"0".repeat(64)));
        assert!(matches!(store.size(owner(), &"0".repeat(64)), Err(BlobError::NotFound)));
        Ok(())
    }

    #[test]
    fn put_dedupes_and_uses_sharded_path() {
        let dir = tempfile::tempdir().expect("tmp");
        let store = BlobStore::new(dir.path()).expect("store");
        let data = b"synthetic lab report";
        let h1 = store
            .write_bytes(&Claim::unclaimed("test"), owner(), data)
            .expect("put");
        let (h2, size) = store
            .write_reader(&Claim::unclaimed("test"), owner(), &data[..])
            .expect("put");
        assert_eq!(h1, h2);
        assert_eq!(h1, hex::encode(Sha256::digest(data)));
        assert_eq!(size, data.len() as u64);
        let p = store.path(&h1).expect("path");
        assert_eq!(p, dir.path().join("sha256").join(&h1[..2]).join(&h1[2..4]).join(&h1));
        assert_eq!(store.get_bytes(owner(), &h1.to_uppercase()).expect("get"), data);
        assert_eq!(fs::read_dir(dir.path().join("tmp")).expect("tmp").count(), 0);
        assert_eq!(hex::encode(sha256_hex_to_bytes(&h1).expect("bytes")), h1);
    }

    /// A link that names nothing at a blob's name is reported, not retried forever.
    #[cfg(unix)]
    #[test]
    fn a_dangling_link_at_the_name_stops_the_write() -> anyhow::Result<()> {
        // with no-clobber publication, and on a volume that only renames
        for rename_only in [false, true] {
            let dir = tempfile::tempdir()?;
            let store = BlobStore::new(dir.path())?;
            let data = b"synthetic lab report behind a broken link";
            let target = store.path(&hex::encode(Sha256::digest(data)))?;
            fs::create_dir_all(target.parent().expect("a blob path has a shard directory"))?;
            std::os::unix::fs::symlink(dir.path().join("gone"), &target)?;
            let (done, wait) = std::sync::mpsc::channel();
            let writer = std::thread::spawn(move || {
                NO_NOCLOBBER.with(|flag| flag.set(rename_only));
                let result = store.put_bytes(owner(), data).map(|_| ());
                let _ = done.send(());
                result
            });
            wait.recv_timeout(std::time::Duration::from_secs(10))
                .expect("the write kept retrying on a link that names nothing");
            let error = writer
                .join()
                .expect("the writer panicked")
                .expect_err("a broken link holds the name");
            assert!(
                error.to_string().contains("names nothing"),
                "{error} (rename only: {rename_only})"
            );
            assert!(
                fs::symlink_metadata(&target)?.file_type().is_symlink(),
                "the write replaced the link (rename only: {rename_only})"
            );
        }
        Ok(())
    }

    /// A volume that only renames keeps its publication lock out of the staging folder, so an empty
    /// staging folder still means no write left anything behind.
    #[test]
    fn a_write_on_a_rename_only_volume_leaves_the_staging_folder_empty() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path())?;
        NO_NOCLOBBER.with(|flag| flag.set(true));
        let written = store.write_bytes(
            &Claim::unclaimed("test"),
            owner(),
            b"synthetic upload on a rename-only volume",
        );
        NO_NOCLOBBER.with(|flag| flag.set(false));
        written?;
        let left: Vec<_> = fs::read_dir(dir.path().join("tmp"))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?;
        assert!(left.is_empty(), "the staging folder kept {left:?}");
        Ok(())
    }

    #[test]
    fn missing_and_bad_hashes() {
        let dir = tempfile::tempdir().expect("tmp");
        let store = BlobStore::new(dir.path()).expect("store");
        assert!(matches!(
            store.get_bytes(owner(), &"0".repeat(64)),
            Err(BlobError::NotFound)
        ));
        assert!(matches!(store.path("../../etc/passwd"), Err(BlobError::BadHash)));
        let h = store
            .write_bytes(&Claim::unclaimed("test"), owner(), b"x")
            .expect("put");
        assert!(store.delete(owner(), &h).expect("delete"));
        assert!(!store.exists(owner(), &h));
    }

    #[test]
    fn a_missing_blob_names_no_hash() {
        let dir = tempfile::tempdir().expect("tmp");
        let store = BlobStore::new(dir.path()).expect("store");
        let h = "ab".repeat(32);
        let e = store.get_bytes(owner(), &h).expect_err("found");
        assert!(!e.to_string().contains("ababab"), "{e}");
        let shown = crate::Error::from(e).to_string();
        assert!(!shown.contains("ababab"), "{shown}");
    }

    #[tokio::test]
    async fn async_put_matches_sync_put() {
        let dir = tempfile::tempdir().expect("tmp");
        let store = BlobStore::new(dir.path()).expect("store");
        let (h, n) = store
            .write_async(&Claim::unclaimed("test"), owner(), &b"LabNorte"[..])
            .await
            .expect("put");
        assert_eq!(
            h,
            store
                .write_bytes(&Claim::unclaimed("test"), owner(), b"LabNorte")
                .expect("put")
        );
        assert_eq!(n, 8);
    }

    fn sealing_store(root: &Path) -> io::Result<BlobStore> {
        let mut secret = [0u8; 32];
        rand::fill(&mut secret[..]); // a key made at run time, never a literal
        let kek = crate::keys::Kek::from_secret(&secret).map_err(io::Error::other)?;
        BlobStore::with_keys(root, Arc::new(Keyring::in_memory(kek)))
    }

    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    todo.push(p);
                } else {
                    out.push(p);
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn a_profile_blob_is_sealed_under_a_name_that_is_not_its_hash() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let p = Uuid::new_v4();
        let data = b"Carmen Ortega, LabNorte ferritin 35 ng/mL".repeat(4000); // three records
        let h = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Profile(p), &data)?;
        assert_eq!(
            h,
            hex::encode(Sha256::digest(&data)),
            "the identity stays the plaintext sha256"
        );
        assert!(
            files_under(&dir.path().join("sha256")).is_empty(),
            "a plain copy was written"
        );
        let sealed = files_under(&dir.path().join("enc"));
        assert_eq!(sealed.len(), 1, "{sealed:?}");
        let name = sealed[0]
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        assert!(sealed[0].starts_with(dir.path().join("enc").join(p.simple().to_string())));
        assert_eq!(name.len(), 64);
        assert_ne!(name, h, "the file is named by its hash");
        let on_disk = fs::read(&sealed[0])?;
        assert!(!on_disk.windows(13).any(|w| w == b"Carmen Ortega"), "plaintext on disk");
        assert_eq!(store.get_bytes(BlobOwner::Profile(p), &h)?, data);
        assert_eq!(store.size(BlobOwner::Profile(p), &h)?, data.len() as u64);
        assert!(store.exists(BlobOwner::Profile(p), &h));
        let mut r = store.open_seek(BlobOwner::Profile(p), &h)?;
        r.seek(SeekFrom::Start(RECORD as u64 + 3))?;
        let mut five = [0u8; 5];
        r.read_exact(&mut five)?;
        assert_eq!(five, data[RECORD + 3..RECORD + 8]);
        // another profile, a pending item and reference reads find nothing
        for other in [
            BlobOwner::Profile(Uuid::new_v4()),
            BlobOwner::Pending(p),
            BlobOwner::Reference,
        ] {
            assert!(
                matches!(store.get_bytes(other, &h), Err(BlobError::NotFound)),
                "{other:?}"
            );
            assert!(!store.exists(other, &h), "{other:?}");
        }
        // the same bytes again: one file; another profile: its own sealed copy
        store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Profile(p), &data)?;
        assert_eq!(files_under(&dir.path().join("enc")).len(), 1);
        let q = Uuid::new_v4();
        store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Profile(q), &data)?;
        assert_eq!(files_under(&dir.path().join("enc")).len(), 2);
        assert_eq!(store.get_bytes(BlobOwner::Profile(q), &h)?, data);
        assert_eq!(fs::read_dir(dir.path().join("tmp"))?.count(), 0);
        Ok(())
    }

    #[test]
    fn reference_blobs_stay_plain() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let r = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, b"ClinVar release")?;
        assert!(store.path(&r)?.is_file());
        assert!(!dir.path().join("enc").exists() && !dir.path().join("pending").exists());
        Ok(())
    }

    #[test]
    fn a_pending_items_blob_is_sealed_under_its_own_key_and_moves_to_its_profile() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let (item, other) = (Uuid::new_v4(), Uuid::new_v4());
        let data = b"From: LabNorte\r\nSubject: Carmen Ortega, ferritin 35 ng/mL".repeat(3000);
        let h = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Pending(item), &data)?;
        assert!(
            files_under(&dir.path().join("sha256")).is_empty(),
            "a plain copy was written"
        );
        let sealed = files_under(&dir.path().join("pending"));
        assert_eq!(sealed.len(), 1, "{sealed:?}");
        assert!(sealed[0].starts_with(dir.path().join("pending").join(item.simple().to_string())));
        assert!(
            !fs::read(&sealed[0])?.windows(13).any(|w| w == b"Carmen Ortega"),
            "plaintext on disk"
        );
        assert_eq!(store.get_bytes(BlobOwner::Pending(item), &h)?, data);
        // only the item's own key opens it: not another item, not a profile of the same id, not plain
        for who in [
            BlobOwner::Pending(other),
            BlobOwner::Profile(item),
            BlobOwner::Reference,
        ] {
            assert!(matches!(store.get_bytes(who, &h), Err(BlobError::NotFound)), "{who:?}");
        }
        let key = store.key_of(BlobOwner::Pending(item), &h)?;
        assert!(
            key.starts_with(&format!("pending/{}/", item.simple())) && !key.contains(&h),
            "{key}"
        );
        // assigned to a profile: sealed again under the profile's key, then the item's folder goes
        let p = BlobOwner::Profile(Uuid::new_v4());
        assert!(store.rekey_claimed(&Claim::unclaimed("test"), BlobOwner::Pending(item), p, &h)?);
        assert_eq!(store.get_bytes(p, &h)?, data);
        assert!(store.forget_pending(item)?);
        assert!(!dir.path().join("pending").join(item.simple().to_string()).exists());
        assert!(matches!(
            store.get_bytes(BlobOwner::Pending(item), &h),
            Err(BlobError::NotFound)
        ));
        assert_eq!(store.get_bytes(p, &h)?, data, "the profile's copy went with the item's");
        assert!(!store.forget_pending(item)?);
        Ok(())
    }

    #[test]
    fn sealed_slots_lists_profile_and_item_folders_only() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let (p, i) = (Uuid::new_v4(), Uuid::new_v4());
        store.write_bytes(
            &Claim::unclaimed("test"),
            BlobOwner::Profile(p),
            b"Alex Rivera, lipid panel",
        )?;
        store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Pending(i), b"held mail")?;
        store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, b"reference table")?;
        fs::create_dir_all(dir.path().join("enc").join("not-an-id"))?;
        fs::write(dir.path().join("pending").join("a".repeat(32)), b"a file, not a folder")?;
        let mut want = vec![Slot::Profile(p), Slot::Pending(i)];
        want.sort_by_key(|s| (matches!(s, Slot::Pending(_)), s.id()));
        assert_eq!(store.sealed_slots()?, want);
        Ok(())
    }

    #[test]
    fn reads_take_the_plain_layout_and_the_sealed_one_side_by_side() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        // an install before slice 46 wrote plain files
        let old = BlobStore::new(dir.path())?;
        let p = Uuid::new_v4();
        let legacy = old.write_bytes(
            &Claim::unclaimed("test"),
            BlobOwner::Profile(p),
            b"0.4.0 Rivera lab report",
        )?;
        let store = sealing_store(dir.path())?;
        assert_eq!(
            store.get_bytes(BlobOwner::Profile(p), &legacy)?,
            b"0.4.0 Rivera lab report"
        );
        let new = store.write_bytes(
            &Claim::unclaimed("test"),
            BlobOwner::Profile(p),
            b"1.0 Rivera lab report",
        )?;
        assert_eq!(store.get_bytes(BlobOwner::Profile(p), &new)?, b"1.0 Rivera lab report");
        assert_eq!(
            store.get_bytes(BlobOwner::Profile(p), &legacy)?,
            b"0.4.0 Rivera lab report"
        );
        assert!(store.exists(BlobOwner::Profile(p), &legacy) && store.exists(BlobOwner::Profile(p), &new));
        // a store without the key cannot read the sealed one
        assert!(matches!(
            old.get_bytes(BlobOwner::Profile(p), &new),
            Err(BlobError::NotFound)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_planted_plain_file_never_stands_in_for_a_profiles_blob() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let p = BlobOwner::Profile(Uuid::new_v4());
        let h = store.write_bytes(
            &Claim::unclaimed("test"),
            p,
            b"%PDF-1.4 LabNorte, Alex Rivera lipid panel",
        )?;
        // the sealed copy goes, and other bytes sit at the plain path of its sha256
        for f in files_under(&dir.path().join("enc")) {
            set_mode(&f, 0o640)?;
            fs::remove_file(f)?;
        }
        let plain = store.path(&h)?;
        fs::create_dir_all(plain.parent().unwrap_or(dir.path()))?;
        fs::write(&plain, b"%PDF-1.4 forged: not the lab report")?;
        for (what, got) in [
            ("get_bytes", store.get_bytes(p, &h).map(|_| ())),
            ("size", store.size(p, &h).map(|_| ())),
            ("local copy", store.with_local_copy(p, &h).map(|_| ())),
        ] {
            let err = got.expect_err(what);
            assert!(
                matches!(err, BlobError::Io(ref e) if e.kind() == io::ErrorKind::InvalidData),
                "{what}: {err:?}"
            );
        }
        assert!(store.open_async(p, &h).await.is_err(), "streamed the forged bytes");
        // a legacy plain file with the right bytes still reads, for every owner, also twice
        fs::write(&plain, b"%PDF-1.4 LabNorte, Alex Rivera lipid panel")?;
        for _ in 0..2 {
            assert_eq!(store.get_bytes(p, &h)?, b"%PDF-1.4 LabNorte, Alex Rivera lipid panel");
        }
        // and a file changed after it was checked once is caught again
        fs::write(&plain, b"%PDF-1.4 forged after the first read!!")?;
        assert!(store.get_bytes(p, &h).is_err(), "a checked file changed later");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn settle_reviewed_keeps_an_upload_that_replaced_the_open_file() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let owner = BlobOwner::Profile(Uuid::new_v4());
        let data = b"synthetic reviewed upload";
        let sha = store.write_bytes(&Claim::unclaimed("test"), owner, data)?;
        let Some(Found::Sealed { path, .. }) = store.find(owner, &sha)? else {
            panic!("expected a sealed file");
        };
        // A reviewed approval announces its file with a marker and retains its header fingerprint.
        create_private(&store.provisional_marker(&path))?;
        let mut header = [0u8; HEADER];
        File::open(&path)?.read_exact(&mut header)?;
        let seal: [u8; 32] = Sha256::digest(header).into();
        std::thread::scope(|scope| -> Result<(), BlobError> {
            let holder = File::open(&path)?;
            holder.lock()?;
            let (opened, wait_for_open) = std::sync::mpsc::channel();
            let (store, sha) = (&store, &sha);
            let settling = scope.spawn(move || {
                BEFORE_REVIEWED_LOCK.with(|hook| *hook.borrow_mut() = Some(opened));
                store.settle_reviewed(owner, sha, &seal, false)
            });
            wait_for_open.recv().expect("settle opened the provisional file");
            // An unlocked removal unlinks that file and an ordinary upload publishes the same bytes.
            fs::remove_file(&path)?;
            assert_eq!(store.write_bytes(&Claim::unclaimed("test"), owner, data)?, *sha);
            drop(holder);
            settling.join().expect("settle thread")?;
            Ok(())
        })?;
        assert!(
            store.exists(owner, &sha),
            "settle removed the ordinary upload's new file"
        );
        assert_eq!(store.get_bytes(owner, &sha)?, data);
        Ok(())
    }

    #[test]
    fn ordinary_uploads_can_land_without_no_clobber_support() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let owner = BlobOwner::Profile(Uuid::new_v4());
        let data = b"synthetic ordinary upload";
        NO_NOCLOBBER.with(|flag| flag.set(true));
        let sha = store.write_bytes(&Claim::unclaimed("test"), owner, data)?;
        assert_eq!(store.get_bytes(owner, &sha)?, data);
        let Some(Found::Sealed { path, .. }) = store.find(owner, &sha)? else {
            panic!("expected a sealed file");
        };
        let sealed = fs::read(&path)?;
        assert_eq!(store.write_bytes(&Claim::unclaimed("test"), owner, data)?, sha);
        assert_eq!(fs::read(path)?, sealed, "a duplicate upload replaced the existing copy");
        Ok(())
    }

    /// A sealed spool as a reviewed approval prepares it, with the slot, key, digest, header
    /// fingerprint and the address it lands at.
    struct ReviewedSpool {
        spool: PathBuf,
        slot: Slot,
        dek: Arc<Dek>,
        sha: [u8; 32],
        seal: [u8; 32],
        target: PathBuf,
    }

    /// A [`ReviewedSpool`] of `data` for `owner`.
    fn reviewed_spool(store: &BlobStore, owner: BlobOwner, data: &[u8]) -> Result<ReviewedSpool, BlobError> {
        let Some((slot, dek)) = store.sealing(owner)? else {
            panic!("expected a sealing store");
        };
        let mut s = Sealing::new(&dek, slot.id());
        let mut body = s.feed(data)?;
        let (last, header, sha, _) = s.finish()?;
        body.extend(last);
        let spool = store.staging_path(&format!("copy-import-transfer-{}", Uuid::new_v4()))?;
        let mut out = create_private(&spool)?;
        out.write_all(&header)?;
        out.write_all(&body)?;
        out.sync_all()?;
        let target = store.sealed_path(slot, &dek.address(&sha));
        Ok(ReviewedSpool {
            spool,
            slot,
            dek,
            sha,
            seal: Sha256::digest(header).into(),
            target,
        })
    }

    fn mode(path: &Path) -> io::Result<u32> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            Ok(fs::metadata(path)?.permissions().mode() & 0o777)
        }
        #[cfg(not(unix))]
        {
            let _ = fs::metadata(path)?;
            Ok(0o440)
        }
    }

    #[test]
    fn a_reviewed_file_lands_read_only_and_its_marker_tracks_rollback() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let owner = BlobOwner::Profile(Uuid::new_v4());
        let data = b"synthetic reviewed upload, kept";
        let ReviewedSpool {
            spool,
            slot,
            dek,
            sha,
            seal,
            target,
        } = reviewed_spool(&store, owner, data)?;
        store.land_reviewed(&Claim::unclaimed("test"), &spool, slot, &dek, &sha)?;
        // The file is read-only before the approval commits its reference.
        assert_eq!(mode(&target)?, 0o440);
        let marker = store.provisional_marker(&target);
        assert!(marker.exists(), "a reviewed file lands without its marker");
        store.settle_reviewed(owner, &hex::encode(sha), &seal, true)?;
        assert!(!marker.exists(), "keeping the file left its marker");
        assert_eq!(store.get_bytes(owner, &hex::encode(sha))?, data);
        // Once kept, a later rollback of the same publication leaves the file.
        store.settle_reviewed(owner, &hex::encode(sha), &seal, false)?;
        assert_eq!(store.get_bytes(owner, &hex::encode(sha))?, data);

        let data = b"synthetic reviewed upload, rolled back";
        let ReviewedSpool {
            spool,
            slot,
            dek,
            sha,
            seal,
            target,
        } = reviewed_spool(&store, owner, data)?;
        store.land_reviewed(&Claim::unclaimed("test"), &spool, slot, &dek, &sha)?;
        store.settle_reviewed(owner, &hex::encode(sha), &seal, false)?;
        assert!(!target.exists(), "rollback left the provisional file");
        assert!(!store.provisional_marker(&target).exists(), "rollback left the marker");
        Ok(())
    }

    #[test]
    fn a_settle_run_again_after_the_file_went_removes_the_marker_left_behind() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let owner = BlobOwner::Profile(Uuid::new_v4());
        let ReviewedSpool {
            spool,
            slot,
            dek,
            sha,
            seal,
            target,
        } = reviewed_spool(&store, owner, b"synthetic reviewed upload, half rolled back")?;
        store.land_reviewed(&Claim::unclaimed("test"), &spool, slot, &dek, &sha)?;
        let marker = store.provisional_marker(&target);
        // An earlier settle removed the file and failed before it removed the marker.
        fs::remove_file(&target)?;
        assert!(marker.exists());
        store.settle_reviewed(owner, &hex::encode(sha), &seal, false)?;
        assert!(
            !marker.exists(),
            "a settle run again left the marker of a file that is gone"
        );
        Ok(())
    }

    #[test]
    fn rollback_keeps_a_reviewed_file_that_an_ordinary_upload_reused() -> Result<(), BlobError> {
        for no_clobber in [true, false] {
            let dir = tempfile::tempdir()?;
            let store = sealing_store(dir.path())?;
            let owner = BlobOwner::Profile(Uuid::new_v4());
            let data = b"synthetic reviewed upload, adopted";
            NO_NOCLOBBER.with(|flag| flag.set(!no_clobber));
            let ReviewedSpool {
                spool,
                slot,
                dek,
                sha,
                seal,
                target,
            } = reviewed_spool(&store, owner, data)?;
            store.land_reviewed(&Claim::unclaimed("test"), &spool, slot, &dek, &sha)?;
            let published = fs::read(&target)?;
            // An ordinary upload of the same bytes reuses the file and claims it.
            assert_eq!(
                store.write_bytes(&Claim::unclaimed("test"), owner, data)?,
                hex::encode(sha)
            );
            assert_eq!(fs::read(&target)?, published, "the ordinary upload replaced the file");
            assert!(!store.provisional_marker(&target).exists());
            store.settle_reviewed(owner, &hex::encode(sha), &seal, false)?;
            NO_NOCLOBBER.with(|flag| flag.set(false));
            assert_eq!(
                store.get_bytes(owner, &hex::encode(sha))?,
                data,
                "rollback removed an adopted file (no-clobber: {no_clobber})"
            );
        }
        Ok(())
    }

    #[test]
    fn reviewed_uploads_land_without_no_clobber_support() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let owner = BlobOwner::Profile(Uuid::new_v4());
        NO_NOCLOBBER.with(|flag| flag.set(true));
        let result = (|| {
            // A rename-only volume still files a reviewed upload, read-only and provisional.
            let data = b"synthetic reviewed upload on a rename-only volume";
            let ReviewedSpool {
                spool,
                slot,
                dek,
                sha,
                seal,
                target,
            } = reviewed_spool(&store, owner, data)?;
            store.land_reviewed(&Claim::unclaimed("test"), &spool, slot, &dek, &sha)?;
            assert_eq!(store.get_bytes(owner, &hex::encode(sha))?, data);
            assert_eq!(mode(&target)?, 0o440);
            assert!(store.provisional_marker(&target).exists());
            assert!(!spool.exists(), "the spool stayed after it landed");
            store.settle_reviewed(owner, &hex::encode(sha), &seal, false)?;
            assert!(!target.exists(), "rollback left the provisional file");

            // A reviewed upload never replaces a file an ordinary upload already published.
            let data = b"synthetic ordinary upload first";
            let ordinary = store.write_bytes(&Claim::unclaimed("test"), owner, data)?;
            let ReviewedSpool {
                spool,
                slot,
                dek,
                sha,
                seal,
                target,
            } = reviewed_spool(&store, owner, data)?;
            assert_eq!(hex::encode(sha), ordinary);
            let before = fs::read(&target)?;
            store.land_reviewed(&Claim::unclaimed("test"), &spool, slot, &dek, &sha)?;
            assert_eq!(
                fs::read(&target)?,
                before,
                "the reviewed upload replaced the ordinary file"
            );
            assert!(!store.provisional_marker(&target).exists());
            store.settle_reviewed(owner, &ordinary, &seal, false)?;
            assert_eq!(store.get_bytes(owner, &ordinary)?, data);
            Ok::<_, BlobError>(())
        })();
        NO_NOCLOBBER.with(|flag| flag.set(false));
        result
    }

    #[test]
    fn reads_retry_when_sealing_lands_between_the_path_checks() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let owner = BlobOwner::Profile(Uuid::new_v4());
        for needs_path in [false, true] {
            let data = format!("Rivera legacy file, local path needed: {needs_path}");
            let sha = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, data.as_bytes())?;
            let (sealing, hash) = (store.clone(), sha.clone());
            BETWEEN_LOOKUPS.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    assert!(
                        sealing
                            .rekey_claimed(&Claim::unclaimed("test"), BlobOwner::Reference, owner, &hash)
                            .expect("seal the fixture")
                    );
                    assert!(sealing.drop_plain(&hash).expect("remove the plain fixture"));
                }));
            });
            let bytes = if needs_path {
                fs::read(store.with_local_copy(owner, &sha)?.path())?
            } else {
                store.get_bytes(owner, &sha)?
            };
            assert_eq!(bytes, data.as_bytes());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn overlapping_plain_copies_share_a_checked_link() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let owner = BlobOwner::Profile(Uuid::new_v4());
        let data = format!("Rivera legacy file for overlapping readers: {}", Uuid::new_v4());
        let sha = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, data.as_bytes())?;
        let plain = store.path(&sha)?;
        set_mode(&plain, 0o640)?;
        // the link changed the file a while ago
        FILE_CLOCK.with(|c| c.set(Some((0, STAMP_SETTLES))));
        let first = store.with_local_copy(owner, &sha)?;
        let second = store.clone().with_local_copy(owner, &sha)?;
        let path = first.path().to_path_buf();
        assert_eq!(second.path(), path);
        assert_eq!(plain_hashed_on(&sha).len(), 1);
        drop(first);
        assert_eq!(fs::read(&path)?, data.as_bytes());
        drop(second);
        assert!(!path.exists());
        // a new link is a change: hashed again, and its stamp takes the place of the old one
        FILE_CLOCK.with(|c| c.set(Some((1, 1 + STAMP_SETTLES))));
        let third = store.with_local_copy(owner, &sha)?;
        assert_eq!(plain_hashed_on(&sha).len(), 2);
        drop(third);
        assert_eq!(store.checked.lock().expect("hash cache is available").len(), 1);
        FILE_CLOCK.with(|c| c.set(None));
        Ok(())
    }

    /// A rewrite of the same length that sets the modification time back shows only in the change time.
    /// In the same step of the file system's clock that time stays as it was.
    #[cfg(unix)]
    #[test]
    fn a_plain_file_changed_again_in_the_same_clock_step_is_caught() -> Result<(), BlobError> {
        const AT: i128 = 1_000_000_000_000;
        // the clock at the first read, the change time after the rewrite, how many stamps are kept
        for (read_at, rewritten_at, kept) in [
            // read in the step of the last change, and rewritten in it
            (AT, AT, 0),
            // read when that step can still last
            (AT + STAMP_SETTLES - 1, AT, 0),
            // read after a clock that was set back
            (AT - STAMP_SETTLES, AT, 0),
            // read when the step is over: the rewrite gets a time of its own
            (AT + STAMP_SETTLES, AT + STAMP_SETTLES, 1),
        ] {
            let dir = tempfile::tempdir()?;
            let store = sealing_store(dir.path())?;
            let owner = BlobOwner::Profile(Uuid::new_v4());
            let data = format!("Rivera legacy file rewritten between two readers: {}", Uuid::new_v4());
            let sha = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, data.as_bytes())?;
            let plain = store.path(&sha)?;
            set_mode(&plain, 0o640)?;
            FILE_CLOCK.with(|c| c.set(Some((AT, read_at))));
            let copy = store.with_local_copy(owner, &sha)?;
            assert_eq!(store.get_bytes(owner, &sha)?, data.as_bytes());
            let hashed = plain_hashed_on(&sha).len();
            let stamps = store.checked.lock().expect("hash cache is available").len();
            let before = fs::metadata(&plain)?.modified()?;
            let mut changed = fs::OpenOptions::new().write(true).open(&plain)?;
            changed.write_all(&vec![b'!'; data.len()])?;
            changed.set_modified(before)?;
            FILE_CLOCK.with(|c| c.set(Some((rewritten_at, read_at))));
            let copied = store.with_local_copy(owner, &sha);
            let read = store.get_bytes(owner, &sha);
            FILE_CLOCK.with(|c| c.set(None));
            for refused in [copied.map(|_| ()), read.map(|_| ())] {
                assert!(
                    matches!(refused, Err(BlobError::Io(ref e)) if e.kind() == io::ErrorKind::InvalidData),
                    "read at {read_at}: {refused:?}"
                );
            }
            assert_eq!((hashed, stamps), (2 - kept, kept), "read at {read_at}");
            drop(copy);
        }
        // the real stamp reads the change time, which a modification time set back does not move back
        let dir = tempfile::tempdir()?;
        let file = File::create(dir.path().join("rewritten"))?;
        file.set_modified(std::time::UNIX_EPOCH)?;
        assert!(stamp(&file.metadata()?).is_some_and(|st| st.3 == 0 && st.4 > 0));
        Ok(())
    }

    #[test]
    fn a_plain_copy_outlives_its_stored_file_when_no_link_can_be_made() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let owner = BlobOwner::Profile(Uuid::new_v4());
        let data = format!(
            "Rivera legacy file on a store that takes no hard link: {}",
            Uuid::new_v4()
        );
        let sha = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, data.as_bytes())?;
        let plain = store.path(&sha)?;
        NO_LINKS.with(|n| n.set(true));
        let copy = store.with_local_copy(owner, &sha);
        NO_LINKS.with(|n| n.set(false));
        let copy = copy?;
        assert_ne!(copy.path(), plain);
        // as `seal-legacy` does once the sealed copy is in place: no wait for readers
        fs::remove_file(&plain)?;
        assert_eq!(fs::read(copy.path())?, data.as_bytes());
        let path = copy.path().to_path_buf();
        drop(copy);
        assert!(!path.exists());
        Ok(())
    }

    /// A link takes no space, so it is made on a full disk. The copy in its place is checked before it starts.
    #[test]
    fn a_plain_copy_without_a_link_needs_the_space_before_it_starts() -> Result<(), BlobError> {
        use crate::storage::{Full, HEADROOM, Space, Spaces};
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let owner = BlobOwner::Profile(Uuid::new_v4());
        let data = format!("Rivera legacy file on a full disk: {}", Uuid::new_v4());
        let sha = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, data.as_bytes())?;
        let left = |free: u64| {
            store.clone().with_spaces(move || Spaces {
                temporary: Space { volume: 1, free },
                documents: Space {
                    volume: 2,
                    free: 1 << 40,
                },
            })
        };
        let needed = data.len() as u64 + HEADROOM;
        drop(left(0).with_local_copy(owner, &sha)?);
        NO_LINKS.with(|n| n.set(true));
        let (short, enough) = (
            left(needed - 1).with_local_copy(owner, &sha),
            left(needed).with_local_copy(owner, &sha),
        );
        NO_LINKS.with(|n| n.set(false));
        let full = crate::Error::from(short.expect_err("one byte is missing"));
        assert_eq!(Full::of(&full).map(|f| f.volume), Some(Volume::Temporary), "{full:?}");
        let copy = enough?;
        assert_eq!(fs::read(copy.path())?, data.as_bytes());
        // the refused copy left nothing behind: only the one that was made is there
        assert_eq!(fs::read_dir(dir.path().join("tmp"))?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_plain_copy_survives_its_stored_file_going_while_it_is_copied() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let owner = BlobOwner::Profile(Uuid::new_v4());
        let data = format!("Rivera legacy file sealed while a reader copies it: {}", Uuid::new_v4());
        let sha = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, data.as_bytes())?;
        let plain = store.path(&sha)?;
        NO_LINKS.with(|n| n.set(true));
        SEALED_MEANWHILE.with(|n| n.set(true));
        let copy = store.with_local_copy(owner, &sha);
        NO_LINKS.with(|n| n.set(false));
        SEALED_MEANWHILE.with(|n| n.set(false));
        let copy = copy?;
        assert!(!plain.exists(), "the stored file went before the bytes were copied");
        assert_eq!(fs::read(copy.path())?, data.as_bytes());
        Ok(())
    }

    #[test]
    fn a_local_copy_of_a_sealed_blob_is_private_and_goes_when_dropped() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let p = BlobOwner::Profile(Uuid::new_v4());
        let data = b"SQLite format 3\0 synthetic Gadgetbridge export".to_vec();
        let h = store.write_bytes(&Claim::unclaimed("test"), p, &data)?;
        let copy = store.with_local_copy(p, &h)?;
        assert_eq!(fs::read(copy.path())?, data);
        assert!(copy.path().starts_with(dir.path().join("tmp")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(copy.path())?.permissions().mode() & 0o777, 0o600);
        }
        let path = copy.path().to_path_buf();
        drop(copy);
        assert!(!path.exists(), "the decrypted copy outlived its LocalCopy");
        assert_eq!(store.get_bytes(p, &h)?, data);
        Ok(())
    }

    #[test]
    fn a_changed_sealed_blob_fails_to_read() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let p = BlobOwner::Profile(Uuid::new_v4());
        let data = b"LabNorte".repeat(20000);
        let h = store.write_bytes(&Claim::unclaimed("test"), p, &data)?;
        let file = files_under(&dir.path().join("enc")).remove(0);
        set_mode(&file, 0o640)?;
        let good = fs::read(&file)?;
        // a byte of the middle record: the file opens, its first record reads, the rest fails
        let mut bytes = good.clone();
        bytes[HEADER + RECORD + 16 + 5] ^= 1;
        fs::write(&file, &bytes)?;
        let mut r = store.open_seek(p, &h)?;
        let mut head = [0u8; 8];
        r.read_exact(&mut head)?; // the first record is intact
        assert_eq!(&head, b"LabNorte");
        let err = store.get_bytes(p, &h).expect_err("a flipped byte read");
        assert!(
            matches!(err, BlobError::Io(ref e) if e.kind() == io::ErrorKind::InvalidData),
            "{err:?}"
        );
        // a byte of the last record: the file does not even open
        let mut bytes = good.clone();
        let at = bytes.len() - 3;
        bytes[at] ^= 1;
        fs::write(&file, &bytes)?;
        assert!(store.open_seek(p, &h).is_err(), "a changed last record opened");
        // cut back to the first record only: refused, never read short
        fs::write(&file, &bytes[..HEADER + RECORD + 16])?;
        assert!(store.get_bytes(p, &h).is_err(), "a cut file read short");
        Ok(())
    }

    #[tokio::test]
    async fn open_async_streams_a_sealed_blob_and_stops_on_a_bad_record() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let p = BlobOwner::Profile(Uuid::new_v4());
        let data: Vec<u8> = (0..3 * RECORD + 9).map(|i| (i % 253) as u8).collect();
        let (h, n) = store.write_async(&Claim::unclaimed("test"), p, &data[..]).await?;
        assert_eq!(
            (h.as_str(), n),
            (hex::encode(Sha256::digest(&data)).as_str(), data.len() as u64)
        );
        let (mut r, size) = store.open_async(p, &h).await?;
        let mut out = Vec::new();
        r.read_to_end(&mut out).await?;
        assert_eq!((out == data, size), (true, data.len() as u64));
        let file = files_under(&dir.path().join("enc")).remove(0);
        set_mode(&file, 0o640)?;
        let mut bytes = fs::read(&file)?;
        bytes[HEADER + 2 * (RECORD + 16) + 1] ^= 1;
        fs::write(&file, &bytes)?;
        let (mut r, _) = store.open_async(p, &h).await?;
        let mut out = Vec::new();
        let err = r.read_to_end(&mut out).await.expect_err("a bad record streamed");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(out.len() <= 2 * RECORD, "bytes of the bad record went out");
        // a bad first record, a bad last one or a bad header: refused before any byte, so a route
        // can still answer with an error status
        for at in [HEADER + 1, bytes.len() - 1, 30] {
            let mut bad = fs::read(&file)?;
            bad[HEADER + 2 * (RECORD + 16) + 1] ^= 1; // undo the record 2 change
            bad[at] ^= 1;
            fs::write(&file, &bad)?;
            let err = store.open_async(p, &h).await.err().expect("a bad file opened");
            assert!(
                matches!(err, BlobError::Io(ref e) if e.kind() == io::ErrorKind::InvalidData),
                "{at}: {err:?}"
            );
            bad[at] ^= 1;
            bad[HEADER + 2 * (RECORD + 16) + 1] ^= 1;
            fs::write(&file, &bad)?;
        }
        Ok(())
    }

    #[test]
    fn rekey_copies_a_blob_under_the_new_profiles_key() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let (from, to) = (BlobOwner::Profile(Uuid::new_v4()), BlobOwner::Profile(Uuid::new_v4()));
        let h = store.write_bytes(&Claim::unclaimed("test"), from, b"Sam Rivera, filed to Alex by mistake")?;
        assert!(!store.exists(to, &h));
        assert!(store.rekey_claimed(&Claim::unclaimed("test"), from, to, &h)?);
        assert_eq!(store.get_bytes(to, &h)?, b"Sam Rivera, filed to Alex by mistake");
        assert!(
            !store.rekey_claimed(&Claim::unclaimed("test"), from, to, &h)?,
            "copied twice"
        );
        // a pending item's legacy plain file is sealed for the profile it moves to; a missing one is not found
        let plain = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, b"held scan")?;
        assert!(store.rekey_claimed(&Claim::unclaimed("test"), BlobOwner::Pending(Uuid::nil()), to, &plain)?);
        assert!(store.key_of(to, &plain)?.contains('/'));
        assert!(matches!(
            store.rekey_claimed(&Claim::unclaimed("test"), from, to, &"0".repeat(64)),
            Err(BlobError::NotFound)
        ));
        Ok(())
    }

    #[test]
    fn delete_and_forget_remove_a_profiles_sealed_files() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let (p, q) = (Uuid::new_v4(), Uuid::new_v4());
        let a = store.write_bytes(
            &Claim::unclaimed("test"),
            BlobOwner::Profile(p),
            b"Alex Rivera, visit notes",
        )?;
        let b = store.write_bytes(
            &Claim::unclaimed("test"),
            BlobOwner::Profile(p),
            b"Alex Rivera, lipid panel",
        )?;
        store.write_bytes(
            &Claim::unclaimed("test"),
            BlobOwner::Profile(q),
            b"Alex Rivera, lipid panel",
        )?;
        assert!(store.delete(BlobOwner::Profile(p), &a)?);
        assert!(!store.exists(BlobOwner::Profile(p), &a));
        assert!(!store.delete(BlobOwner::Profile(p), &a)?);
        assert!(store.forget_profile(p)?);
        assert!(!store.exists(BlobOwner::Profile(p), &b));
        assert!(store.exists(BlobOwner::Profile(q), &b), "another profile's copy went");
        assert!(!store.forget_profile(p)?);
        Ok(())
    }

    #[test]
    fn a_tree_copies_and_places_back_under_its_keys() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(&dir.path().join("live"))?;
        let p = Uuid::new_v4();
        let sealed = store.write_bytes(
            &Claim::unclaimed("test"),
            BlobOwner::Profile(p),
            b"Carmen Ortega, LabNorte panel",
        )?;
        let plain = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, b"reference table")?;
        let item = Uuid::new_v4();
        let held = store.write_bytes(
            &Claim::unclaimed("test"),
            BlobOwner::Pending(item),
            b"held LabNorte mail",
        )?;
        let held_key = store.key_of(BlobOwner::Pending(item), &held)?;
        assert!(
            held_key.starts_with(&format!("pending/{}/", item.simple())),
            "{held_key}"
        );
        let key = store.key_of(BlobOwner::Profile(p), &sealed)?;
        assert!(key.starts_with(&format!("{}/", p.simple())) && !key.contains(&sealed));
        assert_eq!(
            store.key_of(BlobOwner::Profile(p), &plain)?,
            plain,
            "a plain copy keeps its sha"
        );
        assert_eq!(store.key_of(BlobOwner::Profile(p), &"0".repeat(64))?, "0".repeat(64));
        let backup = dir.path().join("backup");
        store.copy_into(&backup)?;
        let files = tree_files(&backup)?;
        let mut want = vec![key.clone(), plain.clone(), held_key.clone()];
        want.sort();
        assert_eq!(files.keys().cloned().collect::<Vec<_>>(), want);
        let fresh = BlobStore::new(dir.path().join("fresh"))?;
        for (k, path) in &files {
            assert!(fresh.place(&Claim::unclaimed("test"), k, path)?);
            assert!(!fresh.place(&Claim::unclaimed("test"), k, path)?, "placed twice");
        }
        assert_eq!(
            fresh.files()?.keys().collect::<Vec<_>>(),
            files.keys().collect::<Vec<_>>()
        );
        assert_eq!(fresh.get_bytes(BlobOwner::Reference, &plain)?, b"reference table");
        let climb = format!("{}/../{}", p.simple(), "0".repeat(61));
        let pending_climb = format!("pending/{}/../{}", item.simple(), "0".repeat(61));
        let pending_short = format!("pending/{}", item.simple());
        for bad in [
            "../x",
            "ab/cd",
            climb.as_str(),
            sealed.to_uppercase().as_str(),
            pending_climb.as_str(),
            pending_short.as_str(),
            "pending/x/y",
        ] {
            assert!(
                matches!(
                    fresh.place(&Claim::unclaimed("test"), bad, &files[&plain]),
                    Err(BlobError::BadName(_))
                ),
                "{bad}"
            );
        }
        fs::write(backup.join("enc").join("stray"), b"x")?;
        fs::write(backup.join("pending").join("stray"), b"x")?;
        let strays = tree_files(&backup)?;
        assert!(strays.contains_key("?/enc/stray") && strays.contains_key("?/pending/stray"));
        Ok(())
    }

    /// A place that fails removes its `.part` file, so a stale one never blocks the next restore.
    #[test]
    fn a_failed_place_leaves_no_part_file() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = BlobStore::new(dir.path().join("live"))?;
        let sha = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, b"reference table")?;
        let from = dir.path().join("from");
        fs::write(&from, b"reference table")?;
        let fresh = BlobStore::new(dir.path().join("fresh"))?;
        let target = plain_at(&dir.path().join("fresh"), &sha);
        fs::create_dir_all(target.parent().unwrap_or(dir.path()))?;
        let part = target.with_file_name(format!(".{sha}.part"));
        fs::write(&part, b"half")?;
        set_mode(&part, 0o440)?; // a copy cannot write it
        assert!(fresh.place(&Claim::unclaimed("test"), &sha, &from).is_err());
        assert!(!part.exists(), "the failed place left its .part file");
        assert!(fresh.place(&Claim::unclaimed("test"), &sha, &from)?);
        assert_eq!(fs::read(&target)?, b"reference table");
        Ok(())
    }

    /// A placed blob is read-only. So is one that a stopped placement had renamed into place before
    /// it set the mode: the retry finds it there and makes it read-only too.
    #[cfg(unix)]
    #[test]
    fn a_placed_blob_is_read_only_also_when_a_retry_reuses_it() -> Result<(), BlobError> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let from = dir.path().join("from");
        fs::write(&from, b"reference table")?;
        set_mode(&from, 0o644)?;
        let sha = sha256_reader(&b"reference table"[..])?;
        let fresh = BlobStore::new(dir.path().join("fresh"))?;
        let mode = |p: &Path| fs::metadata(p).map(|m| m.permissions().mode() & 0o777);
        // the .part file is read-only before it takes the blob's name, so the blob is never there
        // writable, even for a moment
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        let observed = seen.clone();
        BEFORE_PLACE_RENAME.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |part: &Path| {
                observed.set(Some(fs::metadata(part).map(|m| m.permissions().mode() & 0o777).ok()));
            }));
        });
        assert!(fresh.place(&Claim::unclaimed("test"), &sha, &from)?);
        assert_eq!(
            seen.get(),
            Some(Some(0o440)),
            "the .part file was renamed before it was made read-only"
        );
        let target = plain_at(&dir.path().join("fresh"), &sha);
        assert_eq!(mode(&target)?, 0o440);
        // a placement stopped between its rename and its mode change left the source's mode
        set_mode(&target, 0o644)?;
        assert!(!fresh.place(&Claim::unclaimed("test"), &sha, &from)?);
        assert_eq!(mode(&target)?, 0o440, "the reused blob kept a writable mode");
        Ok(())
    }

    /// A placed blob is on disk before the restore goes on: its bytes before it takes its name, then
    /// its name and every folder made for it, so a power cut after a restore leaves no empty or
    /// missing file behind a database that names it.
    #[test]
    fn a_placed_blob_is_flushed_with_its_bytes_and_every_new_folder() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let from = dir.path().join("from");
        fs::write(&from, b"reference table")?;
        let sha = sha256_reader(&b"reference table"[..])?;
        let root = dir.path().join("fresh");
        let fresh = BlobStore::new(root.clone())?;
        let target = plain_at(&root, &sha);
        // Each folder the place makes for the blob, and the folder there already that gets the first
        // new name: every one of them holds a new name.
        let mut renamed = Vec::new();
        for folder in target.ancestors().skip(1) {
            renamed.push(folder.to_path_buf());
            if folder.is_dir() {
                break;
            }
        }
        assert!(renamed.len() >= 2, "the blob needs a new folder: {renamed:?}");
        SYNCED.with(|synced| synced.borrow_mut().clear());
        let before_rename = std::rc::Rc::new(std::cell::Cell::new(None));
        let observed = before_rename.clone();
        BEFORE_PLACE_RENAME.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |part: &Path| {
                observed.set(Some(SYNCED.with(|synced| synced.borrow().iter().any(|p| p == part))));
            }));
        });
        assert!(fresh.place(&Claim::unclaimed("test"), &sha, &from)?);
        assert_eq!(
            before_rename.get(),
            Some(true),
            "the .part file took the blob's name before its bytes were flushed"
        );
        let synced = SYNCED.with(|synced| synced.borrow().clone());
        for folder in &renamed {
            assert!(
                synced.iter().any(|p| p == folder),
                "{} was not flushed: {synced:?}",
                folder.display()
            );
        }
        Ok(())
    }

    /// A store made at a new path flushes every folder it made, and the folder above each, so its
    /// own folders keep their names after a power cut; a placed blob then flushes every folder from
    /// its own up to the store's root, also those that were there already.
    #[test]
    fn a_new_store_and_a_placed_blob_flush_every_folder_up_to_the_root() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("data").join("blobs");
        SYNCED.with(|synced| synced.borrow_mut().clear());
        let fresh = BlobStore::new(root.clone())?;
        let synced = SYNCED.with(|synced| synced.borrow().clone());
        // root holds tmp and sha256, data holds blobs, and the temp folder holds data
        for folder in [root.clone(), dir.path().join("data"), dir.path().to_path_buf()] {
            assert!(
                synced.iter().any(|p| p == &folder),
                "{} was not flushed when the store was made: {synced:?}",
                folder.display()
            );
        }
        let from = dir.path().join("from");
        fs::write(&from, b"reference table")?;
        let sha = sha256_reader(&b"reference table"[..])?;
        SYNCED.with(|synced| synced.borrow_mut().clear());
        assert!(fresh.place(&Claim::unclaimed("test"), &sha, &from)?);
        let target = plain_at(&root, &sha);
        let synced = SYNCED.with(|synced| synced.borrow().clone());
        for folder in target.ancestors().skip(1).take_while(|f| f.starts_with(&root)) {
            assert!(
                synced.iter().any(|p| p == folder),
                "{} was not flushed by the place: {synced:?}",
                folder.display()
            );
        }
        assert!(
            synced.iter().any(|p| p == &root),
            "the root was not flushed: {synced:?}"
        );
        Ok(())
    }

    /// A blob a stopped placement had renamed into place, but whose folders it never flushed, gets
    /// them flushed by the retry that finds it there.
    #[test]
    fn a_retry_that_finds_the_blob_flushes_its_folders_up_to_the_root() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let from = dir.path().join("from");
        fs::write(&from, b"reference table")?;
        let sha = sha256_reader(&b"reference table"[..])?;
        let root = dir.path().join("fresh");
        let fresh = BlobStore::new(root.clone())?;
        assert!(fresh.place(&Claim::unclaimed("test"), &sha, &from)?);
        SYNCED.with(|synced| synced.borrow_mut().clear());
        assert!(!fresh.place(&Claim::unclaimed("test"), &sha, &from)?);
        let synced = SYNCED.with(|synced| synced.borrow().clone());
        let target = plain_at(&root, &sha);
        // An older placement may have renamed the file before its bytes reached the disk.
        assert!(
            synced.iter().any(|p| p == &target),
            "the blob itself was not flushed by the retry: {synced:?}"
        );
        for folder in target.ancestors().skip(1).take_while(|f| f.starts_with(&root)) {
            assert!(
                synced.iter().any(|p| p == folder),
                "{} was not flushed by the retry: {synced:?}",
                folder.display()
            );
        }
        Ok(())
    }

    /// An open that stopped after it made the store's folders and before it flushed them left them in
    /// place: the next open still flushes the root and every folder above it.
    #[test]
    fn an_open_after_a_stopped_one_flushes_the_folders_it_finds() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("data").join("blobs");
        // what the stopped open left: every folder made, none flushed
        fs::create_dir_all(root.join("tmp"))?;
        fs::create_dir_all(root.join("sha256"))?;
        SYNCED.with(|synced| synced.borrow_mut().clear());
        BlobStore::new(root.clone())?;
        let synced = SYNCED.with(|synced| synced.borrow().clone());
        for folder in [root.clone(), dir.path().join("data"), dir.path().to_path_buf()] {
            assert!(
                synced.iter().any(|p| p == &folder),
                "{} was not flushed by the second open: {synced:?}",
                folder.display()
            );
        }
        Ok(())
    }

    /// A folder above the store that this user may pass through but not read cannot be opened to flush
    /// it: the open skips that folder and still opens the store, and still flushes the root.
    #[cfg(unix)]
    #[test]
    fn a_store_below_a_folder_it_may_not_read_still_opens() -> Result<(), BlobError> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let locked = dir.path().join("locked");
        let root = locked.join("blobs");
        fs::create_dir_all(root.join("tmp"))?;
        fs::create_dir_all(root.join("sha256"))?;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o311))?;
        // root reads any folder: nothing to check then
        let unreadable = File::open(&locked).is_err();
        SYNCED.with(|synced| synced.borrow_mut().clear());
        let opened = BlobStore::new(root.clone());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
        if !unreadable {
            return Ok(());
        }
        opened?;
        let synced = SYNCED.with(|synced| synced.borrow().clone());
        assert!(synced.contains(&root), "the root was not flushed: {synced:?}");
        assert!(!synced.contains(&locked), "{synced:?}");
        Ok(())
    }

    /// Set in the child process of [`a_relative_root_flushes_the_folders_that_lead_to_it`].
    const RELATIVE_ROOT_CHILD: &str = "OWNHEALTH_TEST_RELATIVE_ROOT_CHILD";

    /// A relative root such as `data/blobs` is taken from the current folder, so the folders that lead
    /// to it are flushed too. The current folder belongs to the whole process, so the check runs in a
    /// child process of this test binary, started in a temporary folder of its own.
    #[test]
    fn a_relative_root_flushes_the_folders_that_lead_to_it() -> Result<(), BlobError> {
        if std::env::var_os(RELATIVE_ROOT_CHILD).is_some() {
            let here = std::env::current_dir()?;
            SYNCED.with(|synced| synced.borrow_mut().clear());
            BlobStore::new("data/blobs")?;
            let synced = SYNCED.with(|synced| synced.borrow().clone());
            for folder in [here.join("data").join("blobs"), here.join("data"), here.clone()] {
                assert!(
                    synced.iter().any(|p| p == &folder),
                    "{} was not flushed: {synced:?}",
                    folder.display()
                );
            }
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let out = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "blobs::tests::a_relative_root_flushes_the_folders_that_lead_to_it",
                "--test-threads=1",
            ])
            .env(RELATIVE_ROOT_CHILD, "1")
            .current_dir(dir.path())
            .output()?;
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{said}");
        // a filter that matched no test would pass too
        assert!(said.contains("1 passed"), "{said}");
        assert!(dir.path().join("data").join("blobs").join("sha256").is_dir(), "{said}");
        Ok(())
    }

    /// Set in the child process of a test on the umask ([`again_under_open_umasks`]).
    #[cfg(unix)]
    const UMASK_CHILD: &str = "OWNHEALTH_TEST_UMASK_CHILD";

    /// Runs the test `name` of this binary again under each umask that lets others write. The umask belongs to
    /// the whole process, so the shell that starts the child sets it, never a test.
    #[cfg(unix)]
    fn again_under_open_umasks(name: &str) -> anyhow::Result<()> {
        for umask in ["002", "000"] {
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", r#"umask "$1" && shift && exec "$@""#, "sh", umask])
                .arg(std::env::current_exe()?)
                .args(["--exact", &format!("blobs::tests::{name}"), "--test-threads=1"])
                .env(UMASK_CHILD, "1")
                .output()?;
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            // indented: the summary of the child is not one of this run
            let said = said.replace('\n', "\n    ");
            assert!(out.status.success(), "umask {umask}: {said}");
            // a filter that matched no test would pass too
            assert!(said.contains("1 passed"), "umask {umask}: {said}");
        }
        Ok(())
    }

    /// Whether other users may write `path`.
    #[cfg(unix)]
    fn others_may_write(path: &Path) -> io::Result<bool> {
        use std::os::unix::fs::PermissionsExt;
        Ok(fs::metadata(path)?.permissions().mode() & 0o022 != 0)
    }

    /// The settings of an install with no data folder yet, in a child whose umask lets others write.
    #[cfg(unix)]
    fn fresh_install(dir: &Path) -> io::Result<crate::config::Settings> {
        let plain = dir.join("plain");
        fs::create_dir(&plain)?;
        assert!(others_may_write(&plain)?, "the umask of this child changes nothing");
        Ok(crate::config::Settings {
            data_dir: dir.join("data"),
            ..Default::default()
        })
    }

    /// One accepted omission of a restore.
    #[cfg(unix)]
    fn one_loss() -> RestoreLosses {
        RestoreLosses::from([(Uuid::nil(), BTreeSet::from(["a".repeat(64)]))])
    }

    #[cfg(unix)]
    #[test]
    fn a_new_store_is_closed_to_other_writers_whatever_the_umask() -> anyhow::Result<()> {
        if std::env::var_os(UMASK_CHILD).is_none() {
            return again_under_open_umasks("a_new_store_is_closed_to_other_writers_whatever_the_umask");
        }
        let dir = tempfile::tempdir()?;
        let settings = fresh_install(dir.path())?;
        let root = settings.blobs_path();
        BlobStore::new(root.clone())?;
        for folder in [&settings.data_dir, &root, &root.join("tmp"), &root.join("sha256")] {
            assert!(!others_may_write(folder)?, "others may write {}", folder.display());
        }
        record_restore_losses(&settings, &one_loss())?;
        assert_eq!(read_restore_losses(&settings)?, one_loss());
        Ok(())
    }

    /// A restore writes its loss record before it opens the store, so the record's folder is the new one.
    #[cfg(unix)]
    #[test]
    fn a_restore_makes_a_blob_folder_it_accepts_whatever_the_umask() -> anyhow::Result<()> {
        if std::env::var_os(UMASK_CHILD).is_none() {
            return again_under_open_umasks("a_restore_makes_a_blob_folder_it_accepts_whatever_the_umask");
        }
        let dir = tempfile::tempdir()?;
        let settings = fresh_install(dir.path())?;
        record_restore_losses(&settings, &one_loss())?;
        assert!(!others_may_write(&settings.blobs_path())?);
        assert_eq!(read_restore_losses(&settings)?, one_loss());
        Ok(())
    }

    /// The plain layout's path of `sha`, for tests that plant a file there.
    fn plain_at(root: &Path, sha: &str) -> PathBuf {
        root.join("sha256").join(&sha[..2]).join(&sha[2..4]).join(sha)
    }

    #[test]
    fn a_move_to_a_keyed_profile_skips_only_when_it_holds_a_sealed_copy() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let (from, to) = (BlobOwner::Profile(Uuid::new_v4()), BlobOwner::Profile(Uuid::new_v4()));
        let data = b"Lucia Rivera, LabNorte panel";
        let h = store.write_bytes(&Claim::unclaimed("test"), from, data)?;
        // a legacy plain file of the same bytes is no copy under the new profile's key
        assert_eq!(
            store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, data)?,
            h
        );
        assert!(
            store.rekey_claimed(&Claim::unclaimed("test"), from, to, &h)?,
            "skipped on a plain copy"
        );
        assert!(
            store.key_of(to, &h)?.contains('/'),
            "the new profile has no sealed copy"
        );
        assert!(
            !store.rekey_claimed(&Claim::unclaimed("test"), from, to, &h)?,
            "copied twice"
        );
        // a store that seals nothing keeps skipping on the plain copy
        let plain = BlobStore::new(dir.path().join("plain"))?;
        let h = plain.write_bytes(&Claim::unclaimed("test"), from, data)?;
        assert!(!plain.rekey_claimed(&Claim::unclaimed("test"), from, to, &h)?);
        Ok(())
    }

    #[test]
    fn a_move_whose_source_has_other_bytes_lands_nothing() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let to = BlobOwner::Profile(Uuid::new_v4());
        let other = b"Carmen Ortega, a report another record names";
        // a plain copy of these bytes that another record holds
        let held = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, other)?;
        // a file that claims another hash but holds those bytes
        let claimed = hex::encode(Sha256::digest(b"what the file should hold"));
        let at = plain_at(dir.path(), &claimed);
        fs::create_dir_all(at.parent().unwrap_or(dir.path()))?;
        fs::write(&at, other)?;
        assert!(matches!(
            store.rekey_claimed(&Claim::unclaimed("test"), BlobOwner::Reference, to, &claimed),
            Err(BlobError::Io(e)) if e.kind() == io::ErrorKind::InvalidData
        ));
        assert_eq!(
            store.get_bytes(BlobOwner::Reference, &held)?,
            other,
            "the held copy went"
        );
        // the plain copy still answers for `to`; a sealed one must not have landed
        assert!(files_under(&dir.path().join("enc")).is_empty(), "a copy landed");
        assert!(files_under(&dir.path().join("tmp")).is_empty(), "a staging file stayed");
        Ok(())
    }

    #[test]
    fn removing_a_copy_leaves_the_mode_of_its_backup_link() -> Result<(), BlobError> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let store = sealing_store(&dir.path().join("live"))?;
        let p = BlobOwner::Profile(Uuid::new_v4());
        let sealed = store.write_bytes(&Claim::unclaimed("test"), p, b"Sam Rivera, visit notes")?;
        let plain = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, b"reference table")?;
        let backup = dir.path().join("backup");
        store.copy_into(&backup)?;
        assert!(store.drop_sealed(p, &sealed)?);
        assert!(store.delete(BlobOwner::Reference, &plain)?);
        let links = files_under(&backup);
        assert_eq!(links.len(), 2);
        for f in links {
            assert_eq!(fs::metadata(&f)?.permissions().mode() & 0o777, 0o440, "{}", f.display());
        }
        Ok(())
    }

    #[test]
    fn a_misplaced_file_never_stands_in_for_the_one_its_name_says() -> Result<(), BlobError> {
        let dir = tempfile::tempdir()?;
        let store = sealing_store(dir.path())?;
        let p = Uuid::new_v4();
        let plain = store.write_bytes(&Claim::unclaimed("test"), BlobOwner::Reference, b"reference table")?;
        store.write_bytes(
            &Claim::unclaimed("test"),
            BlobOwner::Profile(p),
            b"Alex Rivera, lipid panel",
        )?;
        let files = tree_files(dir.path())?;
        let sealed = files.keys().find(|k| k.contains('/')).cloned().unwrap_or_default();
        // the same names in a shard their hash does not name, sorted after the right ones
        let (pid, address) = sealed.split_once('/').unwrap_or_default();
        let stray_plain = dir.path().join("sha256/zz/zz").join(&plain);
        let stray_sealed = dir.path().join("enc").join(pid).join("zz/zz").join(address);
        for f in [&stray_plain, &stray_sealed] {
            fs::create_dir_all(f.parent().unwrap_or(dir.path()))?;
            fs::write(f, b"planted")?;
        }
        let files = tree_files(dir.path())?;
        assert_eq!(files[&plain], plain_at(dir.path(), &plain));
        assert_eq!(
            files[&sealed],
            files_under(&dir.path().join("enc").join(pid).join(&address[..2]))[0]
        );
        let misplaced: Vec<&String> = files.keys().filter(|k| k.starts_with("?/")).collect();
        assert_eq!(misplaced.len(), 2, "{files:?}");
        Ok(())
    }
}
