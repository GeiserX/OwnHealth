//! Free disk space for work that writes a lot, and what a person hears when it runs out.
//!
//! [`Spaces::check`] compares an estimate with the free space before the work starts. Free space can
//! change after that, so the writes themselves report a full disk too. A writer that knows its disk names
//! it ([`Volume::tag`]); [`Full::of`] finds every other full disk by the type of its error. A job that
//! fails with one waits and runs again (`jobs::JobError::from`). The text names a volume by what it is
//! for, and holds no path, no file name and no size. The sizes go to the server log ([`Full::log`]).

use std::fmt;
use std::io;
use std::path::Path;

/// Kept free on every volume, so the last batch of an import does not take the last block.
pub const HEADROOM: u64 = 32 * 1024 * 1024;

const MB: u64 = 1024 * 1024;

/// The end of a waiting job's message, after [`Full`].
pub const RUNS_AGAIN: &str = "The job runs again by itself and finishes once there is space";
/// The end of the message of an import that waited [`crate::jobs::STORAGE_WAIT_DAYS`], after [`Full`].
pub const GAVE_UP: &str = "The import waited 30 days for space and ended. Import the file again once there is space";
/// The end of a refused request's message, after [`Full`].
pub const NOTHING_CHANGED: &str = "Nothing was changed. The same request works again once there is space";

/// PostgreSQL's `disk_full`.
const DISK_FULL: &str = "53100";

/// A place that can run out of space, by what it is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Volume {
    /// The blob store's tmp folder.
    Temporary,
    /// The blob store's stored files.
    Documents,
    /// PostgreSQL's own disk, which only PostgreSQL can measure.
    Database,
    /// Some disk of the server: the write that failed named none.
    Server,
}

impl fmt::Display for Volume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Volume::Temporary => "temporary files",
            Volume::Documents => "document storage",
            Volume::Database => "the database",
            Volume::Server => "server storage",
        })
    }
}

impl Volume {
    pub const ALL: [Volume; 4] = [Volume::Temporary, Volume::Documents, Volume::Database, Volume::Server];

    /// `error`, naming this volume when it says that the disk or a quota is full. An error that names
    /// a volume already, or says something else, stays as it is.
    pub fn tag(self, error: io::Error) -> io::Error {
        if Full::unnamed(&error) {
            Full::unmeasured(self).into()
        } else {
            error
        }
    }
}

/// Whether the system says that a disk or a quota is full.
fn no_space(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded)
}

/// What the work needs and what is free, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    pub needed: u64,
    pub free: u64,
}

/// A volume without the space the work needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full {
    pub volume: Volume,
    /// For the server log only. None when a write failed: a quota, for one, does not show in the free
    /// space of the disk.
    pub room: Option<Room>,
}

impl fmt::Display for Full {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not enough free space for {}", self.volume)
    }
}

impl std::error::Error for Full {}

impl Full {
    /// A write to `volume` failed for lack of space.
    pub fn unmeasured(volume: Volume) -> Full {
        Full { volume, room: None }
    }

    /// Tells the server log which volume is full, and in MB what the work needed and what was free when
    /// somebody measured it.
    pub fn log(&self) {
        if let Some(room) = self.room {
            tracing::warn!(
                storage = %self.volume,
                needed_mb = room.needed.div_ceil(MB),
                free_mb = room.free / MB,
                "not enough free space"
            );
        } else {
            tracing::warn!(storage = %self.volume, "not enough free space");
        }
    }

    /// The full disk behind `error`, by the types in its chain and never by its words: the volume a
    /// writer named, the database when PostgreSQL says that its disk is full, else [`Volume::Server`].
    pub fn of(error: &crate::Error) -> Option<Full> {
        match error {
            crate::Error::Io(e) => Full::find(e),
            crate::Error::Db(e) => Full::find(e),
            crate::Error::Json(e) => Full::find(e),
            crate::Error::Key(e) => Full::find(e),
            crate::Error::Other(e) => Full::find(&**e),
            _ => None,
        }
    }

    /// Whether `error` is a full disk that no writer named.
    pub(crate) fn unnamed(error: &io::Error) -> bool {
        Full::find(error).is_some_and(|full| full.volume == Volume::Server)
    }

    /// [`Full::of`] for any error.
    pub(crate) fn find(error: &(dyn std::error::Error + 'static)) -> Option<Full> {
        if let Some(full) = error.downcast_ref::<Full>() {
            return Some(*full);
        }
        // these three hand on the source of what they carry, so what they carry is asked itself
        if let Some(e) = error.downcast_ref::<crate::Error>() {
            return Full::of(e);
        }
        if let Some(crate::blobs::BlobError::Io(e)) = error.downcast_ref::<crate::blobs::BlobError>() {
            return Full::find(e);
        }
        if let Some(e) = error.downcast_ref::<io::Error>() {
            let named = e.get_ref().and_then(|inner| Full::find(inner));
            return named.or_else(|| no_space(e).then(|| Full::unmeasured(Volume::Server)));
        }
        if let Some(sqlx::Error::Database(d)) = error.downcast_ref::<sqlx::Error>() {
            return (d.code().as_deref() == Some(DISK_FULL)).then(|| Full::unmeasured(Volume::Database));
        }
        if let Some(kind) = error
            .downcast_ref::<serde_json::Error>()
            .and_then(serde_json::Error::io_error_kind)
        {
            return no_space(&kind.into()).then(|| Full::unmeasured(Volume::Server));
        }
        Full::find(error.source()?)
    }
}

impl From<Full> for io::Error {
    fn from(full: Full) -> io::Error {
        io::Error::new(io::ErrorKind::StorageFull, full)
    }
}

impl From<Full> for crate::Error {
    fn from(full: Full) -> crate::Error {
        crate::Error::Io(full.into())
    }
}

/// The free space of the volume that holds a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// The same number for two folders of one volume.
    pub volume: u64,
    pub free: u64,
}

impl Space {
    #[cfg(unix)]
    pub fn of(dir: &Path) -> io::Result<Space> {
        use std::os::unix::fs::MetadataExt;
        let fs = rustix::fs::statvfs(dir)?;
        Ok(Space {
            volume: std::fs::metadata(dir)?.dev(),
            free: fs.f_bavail.saturating_mul(fs.f_frsize),
        })
    }

    /// Without a way to ask, only the writes tell.
    #[cfg(not(unix))]
    pub fn of(_dir: &Path) -> io::Result<Space> {
        Ok(Space {
            volume: 0,
            free: u64::MAX,
        })
    }
}

/// The free space where a blob store writes (`BlobStore::spaces`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spaces {
    pub temporary: Space,
    pub documents: Space,
}

impl Spaces {
    /// How to name `volume`: temporary files on the disk of the documents are that disk's.
    pub fn role(&self, volume: Volume) -> Volume {
        match volume {
            Volume::Temporary if self.temporary.volume == self.documents.volume => Volume::Documents,
            other => other,
        }
    }

    /// Whether `temporary` and `documents` more bytes fit, with [`HEADROOM`] left over. Two targets on
    /// one volume count together. A target that takes nothing is not checked.
    pub fn check(&self, temporary: u64, documents: u64) -> Result<(), Full> {
        let shared = self.temporary.volume == self.documents.volume;
        let targets = if shared {
            [
                (self.documents, temporary.saturating_add(documents)),
                (self.documents, 0),
            ]
        } else {
            [(self.temporary, temporary), (self.documents, documents)]
        };
        let names = [self.role(Volume::Temporary), Volume::Documents];
        for ((space, bytes), volume) in targets.into_iter().zip(names) {
            let needed = bytes.saturating_add(HEADROOM);
            if bytes > 0 && space.free < needed {
                return Err(Full {
                    volume,
                    room: Some(Room {
                        needed,
                        free: space.free,
                    }),
                });
            }
        }
        Ok(())
    }
}

/// Test support: the free space a test gives a store (`BlobStore::with_spaces`).
#[cfg(any(test, feature = "testing"))]
#[derive(Clone)]
pub(crate) struct Probe(pub(crate) std::sync::Arc<dyn Fn() -> Spaces + Send + Sync>);

#[cfg(any(test, feature = "testing"))]
impl fmt::Debug for Probe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Probe")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::JobError;

    fn spaces(temporary: (u64, u64), documents: (u64, u64)) -> Spaces {
        let space = |(volume, mb): (u64, u64)| Space { volume, free: mb * MB };
        Spaces {
            temporary: space(temporary),
            documents: space(documents),
        }
    }

    fn short(volume: Volume, needed: u64, free: u64) -> Result<(), Full> {
        Err(Full {
            volume,
            room: Some(Room {
                needed: needed * MB,
                free: free * MB,
            }),
        })
    }

    #[test]
    fn separate_volumes_are_checked_on_their_own() {
        let s = spaces((1, 100), (2, 50));
        assert_eq!(s.check(68 * MB, 18 * MB), Ok(()));
        assert_eq!(s.check(69 * MB, 18 * MB), short(Volume::Temporary, 101, 100));
        assert_eq!(s.check(68 * MB, 19 * MB), short(Volume::Documents, 51, 50));
    }

    #[test]
    fn two_targets_on_one_volume_count_together() {
        let s = spaces((1, 100), (1, 100));
        assert_eq!(s.check(34 * MB, 34 * MB), Ok(()));
        assert_eq!(s.check(35 * MB, 34 * MB), short(Volume::Documents, 101, 100));
        assert_eq!(s.role(Volume::Temporary), Volume::Documents);
        assert_eq!(spaces((1, 0), (2, 0)).role(Volume::Temporary), Volume::Temporary);
    }

    #[test]
    fn work_that_writes_nothing_needs_no_space() {
        assert_eq!(spaces((1, 0), (2, 0)).check(0, 0), Ok(()));
        assert_eq!(spaces((1, 0), (1, 0)).check(0, 0), Ok(()));
    }

    #[test]
    fn a_full_disk_and_a_full_quota_name_the_volume_and_other_errors_stay() {
        for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
            let tagged = crate::Error::Io(Volume::Temporary.tag(kind.into()));
            assert_eq!(Full::of(&tagged), Some(Full::unmeasured(Volume::Temporary)), "{kind:?}");
            // the first name stays
            let crate::Error::Io(again) = tagged else {
                panic!("not an io error")
            };
            let again = crate::Error::Io(Volume::Documents.tag(again));
            assert_eq!(Full::of(&again), Some(Full::unmeasured(Volume::Temporary)), "{kind:?}");
        }
        // a write that names no volume is found by its type, however deep it is
        for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
            let raw = || io::Error::from(kind);
            for error in [
                crate::Error::Io(raw()),
                crate::Error::Io(io::Error::other(raw())),
                crate::Error::Other(anyhow::Error::new(raw()).context("a step")),
                crate::Error::Other(crate::Error::Io(raw()).into()),
                crate::Error::Other(crate::blobs::BlobError::Io(raw()).into()),
                crate::Error::Json(serde_json::Error::io(raw())),
            ] {
                assert_eq!(Full::of(&error), Some(Full::unmeasured(Volume::Server)), "{error:?}");
            }
            let named = crate::Error::Io(io::Error::other(Volume::Documents.tag(raw())));
            assert_eq!(Full::of(&named), Some(Full::unmeasured(Volume::Documents)), "{kind:?}");
        }
        // a download that found the disk full still says so after a plain conversion
        let full = Full::unmeasured(Volume::Temporary);
        assert_eq!(
            Full::of(&crate::Error::from(crate::net::NetError::Full(full))),
            Some(full)
        );
        let words = "No space left on device (os error 28)";
        assert_eq!(Full::of(&crate::Error::Io(io::Error::other(words))), None);
        assert_eq!(Full::of(&crate::Error::Other(anyhow::anyhow!(words))), None);
        let other = Volume::Documents.tag(io::ErrorKind::PermissionDenied.into());
        assert_eq!(other.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(Full::of(&crate::Error::Io(other)), None);
    }

    /// A keyring that could not be written says what happened in words of its own, and the full disk behind
    /// it is still found once the store's error became the crate's.
    #[test]
    fn a_full_disk_behind_a_key_error_names_the_volume() {
        use crate::blobs::BlobError;
        use crate::keys::KeyError;
        let key = |full| crate::Error::from(BlobError::from(KeyError("the keyring was not written".into(), full)));
        let full = Full::unmeasured(Volume::Documents);
        let error = key(Some(full));
        assert!(matches!(error, crate::Error::Key(_)), "{error:?}");
        assert_eq!(Full::of(&error), Some(full));
        assert_eq!(Full::of(&key(None)), None);
    }

    /// A full disk is not the job's failure: it waits, keeps its attempts and so its uploaded file.
    #[test]
    fn a_job_without_space_waits_and_names_the_storage_without_a_size() {
        let full = Full {
            volume: Volume::Documents,
            room: Some(Room {
                needed: 200 * MB + 1,
                free: 100 * MB - 1,
            }),
        };
        let wait = JobError::from(crate::Error::from(full));
        assert!(wait.waits && !wait.permanent, "{wait:?}");
        assert_eq!(
            wait.text(),
            "StorageFullError: not enough free space for document storage. \
             The job runs again by itself and finishes once there is space"
        );
        let plain = JobError::from(crate::Error::Io(io::ErrorKind::PermissionDenied.into()));
        assert!(!plain.waits, "{plain:?}");
        // the last message of an import tells how long it waited
        assert!(GAVE_UP.contains(&format!(" {} days ", crate::jobs::STORAGE_WAIT_DAYS)));
    }

    #[test]
    fn the_space_of_a_folder_is_read_from_its_volume() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("inner"))?;
        let (outer, inner) = (Space::of(dir.path())?, Space::of(&dir.path().join("inner"))?);
        assert_eq!(outer.volume, inner.volume);
        assert!(outer.free > 0);
        assert!(Space::of(&dir.path().join("missing")).is_err() || cfg!(not(unix)));
        Ok(())
    }
}
