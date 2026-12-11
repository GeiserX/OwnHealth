//! OwnHealth core: configuration, database, blobs, jobs and the domain services every lane uses.
//! Ported from 0.1.1 `ownhealth/{config,blobs,runtime,db,jobs,core,state/canonical}.py`.

pub mod acceptance;
pub mod access;
pub mod afm;
pub mod arrive;
pub mod audit;
pub mod blobs;
pub mod break_glass;
pub mod canonical;
pub mod care_plans;
pub mod config;
pub mod connector_oauth;
pub mod connector_profiles;
pub mod dedup;
pub mod demo;
pub mod demo_pdf;
pub mod derived_wearables;
pub mod documents;
pub mod error;
pub mod family;
pub mod fhir;
pub mod gedcom;
pub mod ids;
pub mod ingest;
pub mod issuer;
pub mod jobs;
pub mod jose;
pub mod keyfile;
pub mod keys;
pub mod langs;
pub mod lifecycle;
pub mod mcp_receipts;
pub mod migrate;
pub mod net;
pub mod notes;
pub mod observations;
pub mod orthanc;
pub mod pdfwrite;
pub mod private_records;
pub mod provenance;
pub mod providers;
pub mod pyjson;
pub mod pyrandom;
pub mod quarantine;
pub mod records;
pub mod review;
pub mod runtime;
pub mod secrets;
pub mod sources;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod text;
pub mod titre;
pub mod zip_directory;

pub use error::{Error, Result};
pub use runtime::Runtime;
