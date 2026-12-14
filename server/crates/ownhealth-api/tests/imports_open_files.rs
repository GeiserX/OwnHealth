//! A batch upload keeps one open file of its own per part while it files the batch: each part's spool,
//! and one staged file at a time as the parts land. A test binary of its own, because it lowers the
//! process's open-file limit. Synthetic reports only.

mod lane_i;

use http::StatusCode;
use lane_i::{R, app, glucose_pdf};
use rustix::process::{Resource, getrlimit, setrlimit};

const PARTS: usize = 100;
/// Room above one open file per part: the pool's connections, a staged file, the reads of the route.
const ROOM: u64 = 48;

/// The files this process has open now.
fn open_files() -> std::io::Result<u64> {
    Ok(std::fs::read_dir("/dev/fd")?.count() as u64)
}

/// Puts the open-file limit back when the test ends, whatever its outcome.
struct Restore(rustix::process::Rlimit);

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = setrlimit(Resource::Nofile, self.0);
    }
}

/// A batch of 100 parts files under a limit of one open file per part plus a little room. A route
/// that stages every part before the first lands keeps two open files per part (the spool and its
/// staged copy), and its staging fails with too many open files.
#[tokio::test]
async fn a_batch_upload_files_with_one_open_file_per_part() -> R {
    let a = app().await?;
    // one upload first, so the pool's connections are open before the count
    let (s, v) = a
        .upload(
            "alex",
            &[("profile", "alex")],
            &[("warm.pdf", &glucose_pdf("LN-FD-WARM"))],
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let reports: Vec<(String, Vec<u8>)> = (0..PARTS)
        .map(|i| (format!("report-{i}.pdf"), glucose_pdf(&format!("LN-FD-{i}"))))
        .collect();
    let files: Vec<(&str, &[u8])> = reports.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
    let before = getrlimit(Resource::Nofile);
    let restore = Restore(before);
    let limit = open_files()? + PARTS as u64 + ROOM;
    setrlimit(
        Resource::Nofile,
        rustix::process::Rlimit {
            current: Some(limit),
            maximum: before.maximum,
        },
    )?;
    let (s, v) = a.upload("alex", &[("profile", "alex")], &files).await?;
    drop(restore);
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"].as_array().map(Vec::len), Some(PARTS), "{v}");
    Ok(())
}
