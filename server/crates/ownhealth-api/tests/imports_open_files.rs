//! A batch upload uses a single locked spool directory (`SpoolDir`) and closes each part's file
//! descriptor as soon as it is written or staged, so even a large batch stays within an O(1) open
//! descriptor budget. A test binary of its own, because it lowers the process's open-file limit.
//! Synthetic reports only.

mod lane_i;

use http::StatusCode;
use lane_i::{R, app, glucose_pdf};
use rustix::process::{Resource, getrlimit, setrlimit};

const DEFAULT_PARTS: usize = 100;
/// Room above the already-open descriptors: the pool's connections, the spool dir lock, and the
/// single file open while streaming or staging one part.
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

/// A batch of `PARTS` files succeeds under a descriptor limit of `open + ROOM`, which is strictly
/// below even one open descriptor per part (and far below two per part). The budget is sized to fit
/// within the inherited hard limit when possible, and reports the prerequisite explicitly if the
/// inherited hard limit leaves no room.
#[tokio::test]
async fn a_batch_upload_files_with_constant_open_files() -> R {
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

    let open = open_files()?;
    let before = getrlimit(Resource::Nofile);
    let needed = open + ROOM;
    if let Some(hard) = before.maximum {
        anyhow::ensure!(
            hard >= needed,
            "inherited RLIMIT_NOFILE hard limit ({hard}) is below the minimum descriptor budget \
             ({needed} = {open} open + {ROOM} room) required to run this test"
        );
    }
    let limit = before.maximum.map_or(needed, |hard| needed.min(hard));
    // Ensure `parts` exceeds the available headroom so keeping 1+ open fd per part would fail EMFILE.
    let parts = DEFAULT_PARTS.max((limit - open + 16) as usize);

    let reports: Vec<(String, Vec<u8>)> = (0..parts)
        .map(|i| (format!("report-{i}.pdf"), glucose_pdf(&format!("LN-FD-{i}"))))
        .collect();
    let files: Vec<(&str, &[u8])> = reports.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();

    let restore = Restore(before);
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
    assert_eq!(v["items"].as_array().map(Vec::len), Some(parts), "{v}");
    Ok(())
}
