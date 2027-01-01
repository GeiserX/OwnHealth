//! Lane C: structured imports and records (`ingest/fhir`, `ingest/apple_health`, `ingest/manual.py`,
//! `ingest/retract.py`, `wearables/`; connectors.md 2.2, 4, architecture.md 9). Its demo hook is
//! `demo/hooks/apple_fhir.py` (order 300).

pub mod apple_health;
pub mod bluebutton;
pub mod brands;
pub mod ccda;
pub mod demo;
pub mod fhir;
mod hand_over;
pub mod jobs;
pub mod manual;
pub mod partial_days;
pub mod py;
pub mod retract;
pub mod shc;
pub mod shl_receive;
pub mod smart;
pub mod wearables;

use ownhealth_core::jobs::register_handler;

/// The import jobs whose result is the import summary their document keeps as `flags.import` (a
/// C-CDA import's also names its sections) and whose filename names that document.
pub const DOCUMENT_IMPORT_JOBS: [&str; 3] = [ccda::JOB, "import.fhir_bundle", "import.apple_health"];

/// Register the judge every review-queue accept runs a lab row through (lane A), with the reader of a FHIR
/// row's sent ranges it needs when a reviewer moves the date or keeps one bound of such a row.
pub fn register_judge() {
    ownhealth_normalize::register();
    ownhealth_normalize::register_sent_ranges(fhir::mapping::ref_ranges);
}

/// Register lane C's job handlers (`import.fhir_bundle`, `import.apple_health`, `import.ccda`), accept handler
/// (`fhir_unmapped`), the SMART poller (source kind `smart`), demo hook (`apple_fhir`, order 300) and the US
/// endpoint directory poller (`brands`, no default-sources hook).
pub fn register() {
    register_judge();
    register_handler("import.fhir_bundle", |ctx, job| {
        Box::pin(jobs::import_fhir_job(ctx, job))
    });
    register_handler("import.apple_health", |ctx, job| {
        Box::pin(jobs::import_apple_health_job(ctx, job))
    });
    register_handler(ccda::JOB, |ctx, job| Box::pin(ccda::import_ccda_job(ctx, job)));
    ownhealth_core::review::register_accept_handler("fhir_unmapped", fhir::accept_fhir_boxed);
    smart::register();
    bluebutton::register();
    ownhealth_core::demo::register_demo_hook("apple_fhir", demo::ORDER, demo::seed_boxed);
    brands::register();
}
