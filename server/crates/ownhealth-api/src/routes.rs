//! One module per area, owned as the Python router files were (RUST-CONTRACTS.md section 2).

use axum::Router;
use ownhealth_core::Runtime;

mod archive;
pub mod audit;
pub mod auth;
pub mod brands;
pub mod break_glass;
pub mod calculators;
pub mod care_plans;
pub mod claim_gaps;
pub mod connectors;
pub mod core;
pub mod cycle;
pub mod devices;
pub mod documents;
pub mod drug_check;
pub mod due;
pub mod export;
pub mod family;
pub mod family_history;
pub mod gaps;
pub mod genome;
pub mod health_log;
pub mod ice;
pub mod ics;
pub mod imaging;
pub mod imaging_proxy;
pub mod imports;
pub mod inbox;
pub mod inboxes;
pub mod ingest;
pub mod mcp_usage;
pub mod next_draw;
pub mod oauth;
pub mod observations;
pub mod ow_proxy;
pub mod private_records;
pub mod records;
mod recovery;
pub mod review;
mod review_page;
mod review_seen;
pub mod session_report;
pub mod shc;
pub mod shl;
pub mod source_printed;
pub mod status;
pub mod summary;
mod summary_check;
pub mod timeline;
pub mod tokens;
pub mod visit_questions;
pub mod wearables;

/// In module-name order, as Python's `discover_routers`.
pub fn all() -> Router<Runtime> {
    Router::new()
        .merge(audit::router())
        .merge(auth::router())
        .merge(brands::router())
        .merge(break_glass::router())
        .merge(calculators::router())
        .merge(care_plans::router())
        .merge(connectors::router())
        .merge(core::router())
        .merge(cycle::router())
        .merge(devices::router())
        .merge(documents::router())
        .merge(drug_check::router())
        .merge(due::router())
        .merge(export::router())
        .merge(family::router())
        .merge(family_history::router())
        .merge(gaps::router())
        .merge(genome::router())
        .merge(genome::couple::router())
        .merge(genome::events::router())
        .merge(health_log::router())
        .merge(ice::router())
        .merge(ics::router())
        .merge(imaging::router())
        .merge(imaging_proxy::router())
        .merge(imports::router())
        .merge(inbox::router())
        .merge(inboxes::router())
        .merge(ingest::router())
        .merge(mcp_usage::router())
        .merge(next_draw::router())
        .merge(oauth::router())
        .merge(observations::router())
        .merge(ow_proxy::setup_router())
        .merge(private_records::router())
        .merge(records::router())
        .merge(review::router())
        .merge(session_report::router())
        .merge(shc::router())
        .merge(shl::router())
        .merge(source_printed::router())
        .merge(status::router())
        .merge(summary::router())
        .merge(summary_check::router())
        .merge(timeline::router())
        .merge(tokens::router())
        .merge(visit_questions::router())
        .merge(wearables::router())
}
