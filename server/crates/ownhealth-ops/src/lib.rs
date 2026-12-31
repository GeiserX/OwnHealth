//! Lane H: operations (`ops/`, `export/`, `demo/base.py`; architecture.md 13-14).
//!
//! - `backup`, `restore`, `verify_restore`: a backup is a pg_dump plus hard links of the blobs and a
//!   manifest (`ownhealth.backup/v1`); restore and verify-restore compare table counts, blob hashes
//!   and the state_hash of every profile.
//! - `seal::seal_legacy`: the operator's job that seals the files and refresh tokens an install
//!   stored before profile keys.
//! - `partition::run`: the job that turns `wearable_sample` into monthly partitions once it passes
//!   `OWNHEALTH_PARTITION_ROWS`, then makes next month's partition ahead of time.
//! - `export::export_profile`: the full export of one profile (FHIR NDJSON plus the original files,
//!   one zip), for the step-up-protected REST route.
//! - `summary_pdf::render`: the printed doctor summary, two A4 pages through `pdfwrite`.
//! - `letter_pdf::render`: the access-request letter for one document gap, one A4 page.
//! - `next_draw_pdf::render`: the printed next-draw request, through `pdfwrite`.
//! - `visit_questions_pdf::render`: the questions a person picked for a visit, through `pdfwrite`.
//! - `ips::build`: the International Patient Summary, a FHIR document Bundle of the summary's `ips` view.
//! - `shl`: a SMART Health Link's payload and its sealed IPS file (the routes are ownhealth-api's).
//! - the demo hook `base` (order 0), the port of `demo/base.py`.

mod backup;
mod demo_base;
pub mod export;
pub mod ice;
pub mod ips;
pub mod letter_pdf;
pub mod next_draw_pdf;
pub mod partition;
pub mod seal;
pub mod shl;
pub mod summary_pdf;
pub mod visit_questions_pdf;

pub use backup::{
    MANIFEST_SCHEMA, RestoreOptions, audit_status, audit_status_checks, audit_status_shared, backup, restore,
    restore_with, restore_with_options, verify_restore,
};
pub use demo_base::{demo_label_png, seed_base, seed_family, seed_supplements};
pub use seal::seal_legacy;

use ownhealth_core::demo;

/// Register the base demo first, then the family, supplements and lab share.
pub fn register() {
    demo::register_demo_hook("base", 0, |conn, ctx| Box::pin(seed_base(conn, ctx)));
    demo::register_demo_hook("family", 1100, |conn, ctx| Box::pin(seed_family(conn, ctx)));
    demo::register_demo_hook("supplements", 1101, |conn, ctx| Box::pin(seed_supplements(conn, ctx)));
    demo::register_demo_hook("family_share", 1111, |conn, ctx| {
        Box::pin(demo_base::seed_family_share(conn, ctx))
    });
}
