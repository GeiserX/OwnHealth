//! The declared visibility policy of every HTTP route and MCP tool.
//!
//! Each transport crate has a test that lists what it actually serves (every `.route(..)` method
//! binding, every MCP tool in the registry) and calls [`audit`]: a route or tool with no entry
//! here fails the build, and so does an entry for one that no longer exists.
//!
//! [`DECLARED`] holds the outputs whose policy is settled. [`UNCONVERTED`] is the allowlist of
//! outputs that still decide visibility in their own code: it only shrinks. Converting an output
//! moves its line from `UNCONVERTED` to `DECLARED` with [`Policy::Audience`], in the same change that
//! routes its facts through [`super::Audience`].
//!
//! An HTTP id is `METHOD path`, with the path as the router registers it (REST routes are nested
//! under `/api`). An MCP id is `mcp tool <name>`.

use std::collections::BTreeSet;

/// How an output decides what its caller sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Carries no profile fact: probes, protocol metadata, static reference content.
    NoProfileData,
    /// Carries only the caller's own account objects (tokens, consents), never a profile fact.
    OwnAccount,
    /// Every profile fact it carries, and every value derived from one (counts, matches, hashes),
    /// passes through [`super::Audience`] first.
    Audience,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Surface {
    pub id: &'static str,
    pub policy: Policy,
}

const fn s(id: &'static str, policy: Policy) -> Surface {
    Surface { id, policy }
}

use Policy::*;

/// Outputs with a settled policy.
pub const DECLARED: &[Surface] = &[
    s("GET /review", Audience),
    s("GET /review/{item_id}", Audience),
    s("POST /review/{item_id}/dismiss", Audience),
    s("POST /aliases", Audience),
    s("mcp tool propose", Audience),
    s("GET /healthz", NoProfileData),
    s("GET /readyz", NoProfileData),
    s("GET /.well-known/oauth-protected-resource", NoProfileData),
    s("GET /.well-known/oauth-protected-resource/mcp", NoProfileData),
    s("GET /.well-known/oauth-authorization-server", NoProfileData),
    s("GET /rules", NoProfileData),
    s("GET /tokens", OwnAccount),
    s("POST /tokens", OwnAccount),
    s("DELETE /tokens/{token_id}", OwnAccount),
];

/// Outputs that still decide visibility in their own code. Only shrinks.
pub const UNCONVERTED: &[&str] = &[
    "DELETE /account",
    "GET /audit",
    "GET /audit/chain",
    "GET /audit/who",
    "POST /auth/enroll/begin",
    "POST /auth/enroll/finish",
    "POST /auth/enroll/password",
    "GET /auth/invite/{code}",
    "POST /auth/login/begin",
    "POST /auth/login/finish",
    "POST /auth/logout",
    "GET /auth/oidc/callback",
    "GET /auth/oidc/login",
    "GET /auth/passkeys",
    "POST /auth/passkeys/begin",
    "POST /auth/passkeys/finish",
    "DELETE /auth/passkeys/{credential_id}",
    "POST /auth/password/login",
    "POST /auth/recovery",
    "POST /auth/recovery-codes",
    "POST /auth/setup/begin",
    "POST /auth/setup/finish",
    "POST /auth/setup/password",
    "GET /auth/state",
    "POST /auth/step-up/begin",
    "POST /auth/step-up/finish",
    "GET /brands",
    "POST /brands",
    "GET /break-glass",
    "POST /break-glass/requests",
    "GET /break-glass/requests/{id}",
    "GET /connectors/callback",
    "GET /connectors/clients",
    "POST /connectors/clients",
    "DELETE /connectors/clients/{id}",
    "POST /connectors/launch/{kind}",
    "GET /connectors/profiles",
    "DELETE /connectors/{id}",
    "POST /connectors/{id}/hide",
    "POST /connectors/{id}/reconnect",
    "ANY /dicom-web",
    "ANY /dicom-web/",
    "ANY /dicom-web/{*rest}",
    "GET /documents/{document_id}",
    "POST /documents/{document_id}/assign",
    "GET /documents/{document_id}/file",
    "GET /documents/{document_id}/pages/{page_no}/words",
    "GET /documents/{document_id}/pages/{page}",
    "POST /documents/{document_id}/retract",
    "GET /documents/{id}/archive",
    "POST /documents/{id}/archive",
    "GET /documents/{id}/facts",
    "GET /genome/carrier-couple",
    "DELETE /grants",
    "PUT /grants",
    "GET /household",
    "POST /household/invites",
    "POST /household/profiles",
    "PUT /household/settings",
    "GET /ics/{file}",
    "HEAD /ics/{file}",
    "POST /imaging/import",
    "DELETE /imaging/imports/{import_id}",
    "POST /imports",
    "GET /imports/review/{proposal_id}",
    "GET /inboxes",
    "POST /inboxes",
    "GET /inboxes/health",
    "GET /inboxes/quarantine",
    "DELETE /inboxes/quarantine/{id}",
    "POST /inboxes/quarantine/{id}/release",
    "DELETE /inboxes/{id}",
    "GET /inboxes/{id}",
    "PATCH /inboxes/{id}",
    "GET /inboxes/{id}/health",
    "GET /inboxes/{id}/runs",
    "GET /inboxes/{id}/senders",
    "POST /inboxes/{id}/senders",
    "POST /inboxes/{id}/sync",
    "POST /inboxes/{id}/token",
    "POST /ingest/health-auto-export",
    "POST /ingest/paperless",
    "POST /ingest/share",
    "POST /ingest/shortcut",
    "GET /jobs",
    "ANY /mcp",
    "GET /mcp/session-report",
    "PUT /mcp/session-report/consent",
    "GET /me",
    "GET /notifications",
    "POST /notifications/read",
    "GET /oauth/authorize",
    "GET /oauth/consents",
    "DELETE /oauth/consents/{id}",
    "GET /oauth/requests/{id}",
    "POST /oauth/requests/{id}/approve",
    "POST /oauth/requests/{id}/deny",
    "POST /oauth/token",
    "ANY /ohif",
    "ANY /ohif/",
    "ANY /ohif/{*rest}",
    "ANY /ow",
    "ANY /ow/",
    "ANY /ow/{*path}",
    "DELETE /pdf-passwords/{id}",
    "GET /profiles",
    "DELETE /profiles/{p}",
    "GET /profiles/{p}/appointments",
    "POST /profiles/{p}/appointments",
    "GET /profiles/{p}/appointments/{appointment_id}",
    "POST /profiles/{p}/appointments/{appointment_id}/correct",
    "POST /profiles/{p}/appointments/{appointment_id}/retract",
    "GET /profiles/{p}/break-glass",
    "DELETE /profiles/{p}/break-glass/contacts/{user}",
    "PUT /profiles/{p}/break-glass/contacts/{user}",
    "POST /profiles/{p}/break-glass/requests/{id}/cancel",
    "POST /profiles/{p}/break-glass/requests/{id}/revoke",
    "GET /profiles/{p}/calculators",
    "GET /profiles/{p}/calendar-feeds",
    "POST /profiles/{p}/calendar-feeds",
    "DELETE /profiles/{p}/calendar-feeds/{id}",
    "PATCH /profiles/{p}/calendar-feeds/{id}",
    "GET /profiles/{p}/cgm/summary",
    "GET /profiles/{p}/cycle",
    "POST /profiles/{p}/cycle",
    "GET /profiles/{p}/cycle/{entry_id}",
    "POST /profiles/{p}/cycle/{entry_id}/correct",
    "POST /profiles/{p}/cycle/{entry_id}/retract",
    "GET /profiles/{p}/dashboard",
    "GET /profiles/{p}/directives",
    "POST /profiles/{p}/directives",
    "GET /profiles/{p}/directives/{directive_id}",
    "POST /profiles/{p}/directives/{directive_id}/correct",
    "POST /profiles/{p}/directives/{directive_id}/retract",
    "GET /profiles/{p}/documents",
    "GET /profiles/{p}/dose-events",
    "POST /profiles/{p}/dose-events",
    "GET /profiles/{p}/dose-events/{log_id}",
    "POST /profiles/{p}/dose-events/{log_id}/correct",
    "POST /profiles/{p}/dose-events/{log_id}/retract",
    "GET /profiles/{p}/drug-check",
    "GET /profiles/{p}/due",
    "DELETE /profiles/{p}/due/{item_key}/decision",
    "POST /profiles/{p}/due/{item_key}/decision",
    "POST /profiles/{p}/export",
    "GET /profiles/{p}/family",
    "POST /profiles/{p}/family",
    "DELETE /profiles/{p}/family-shares",
    "GET /profiles/{p}/family-shares",
    "PUT /profiles/{p}/family-shares",
    "GET /profiles/{p}/family/documents",
    "POST /profiles/{p}/family/edges",
    "DELETE /profiles/{p}/family/edges/{id}",
    "PUT /profiles/{p}/family/edges/{id}",
    "GET /profiles/{p}/family/evidence",
    "POST /profiles/{p}/family/evidence",
    "POST /profiles/{p}/family/gedcom",
    "POST /profiles/{p}/family/gedcom/preview",
    "DELETE /profiles/{p}/family/{id}",
    "PUT /profiles/{p}/family/{id}",
    "POST /profiles/{p}/family/{id}/descendants",
    "POST /profiles/{p}/family/{id}/documents",
    "GET /profiles/{p}/family/{id}/documents/{doc}",
    "GET /profiles/{p}/gaps",
    "GET /profiles/{p}/gaps/{key}/letter.pdf",
    "GET /profiles/{p}/genome",
    "POST /profiles/{p}/genome/consent",
    "GET /profiles/{p}/genome/events",
    "GET /profiles/{p}/genome/variant",
    "GET /profiles/{p}/ice",
    "POST /profiles/{p}/ice",
    "PUT /profiles/{p}/identity",
    "POST /profiles/{p}/imaging/studies/{uid}/open",
    "PUT /profiles/{p}/locks",
    "POST /profiles/{p}/manual-observations",
    "GET /profiles/{p}/next-draw",
    "GET /profiles/{p}/next-draw.pdf",
    "GET /profiles/{p}/notes",
    "POST /profiles/{p}/notes",
    "GET /profiles/{p}/notes/{note_id}",
    "POST /profiles/{p}/notes/{note_id}/correct",
    "GET /profiles/{p}/notes/{note_id}/history",
    "POST /profiles/{p}/notes/{note_id}/retract",
    "GET /profiles/{p}/observations",
    "POST /profiles/{p}/observations/{obs_id}/retract",
    "GET /profiles/{p}/pedigree",
    "GET /profiles/{p}/prevention-answers",
    "PUT /profiles/{p}/prevention-answers",
    "POST /profiles/{p}/records/medication/{record_id}/label",
    "GET /profiles/{p}/records/{kind}",
    "POST /profiles/{p}/records/{kind}",
    "GET /profiles/{p}/records/{kind}/{record_id}",
    "POST /profiles/{p}/records/{kind}/{record_id}/correct",
    "POST /profiles/{p}/records/{kind}/{record_id}/retract",
    "PUT /profiles/{p}/sensitive",
    "GET /profiles/{p}/shl",
    "POST /profiles/{p}/shl",
    "DELETE /profiles/{p}/shl/{id}",
    "GET /profiles/{p}/shl/{id}/access",
    "GET /profiles/{p}/status",
    "POST /profiles/{p}/summary.pdf",
    "GET /profiles/{p}/supplement-plans",
    "POST /profiles/{p}/supplement-plans",
    "GET /profiles/{p}/supplement-plans/{plan_id}",
    "POST /profiles/{p}/supplement-plans/{plan_id}/correct",
    "POST /profiles/{p}/supplement-plans/{plan_id}/retract",
    "GET /profiles/{p}/timeline",
    "GET /profiles/{p}/trend",
    "GET /profiles/{p}/vendor-scores",
    "GET /profiles/{p}/wearables/summary",
    "GET /profiles/{p}/wearables/{metric}",
    "POST /review/bulk-accept",
    "POST /review/{item_id}/accept",
    "POST /review/{item_id}/reject",
    "POST /review/{item_id}/reopen",
    "DELETE /senders/{id}",
    "POST /senders/{id}/pdf-passwords",
    "POST /shc",
    "OPTIONS /shl/{id}",
    "POST /shl/{id}",
    "GET /shl/{id}/file/{ticket}",
    "HEAD /shl/{id}/file/{ticket}",
    "GET /shl/{id}/ice",
    "HEAD /shl/{id}/ice",
    "GET /sources/{src_id}",
    "GET /tokens/{token_id}/usage",
    "GET /wearables/setup",
    "mcp tool append_import_chunk",
    "mcp tool begin_import",
    "mcp tool cancel_import",
    "mcp tool check_drug",
    "mcp tool get_document_page",
    "mcp tool get_family_history",
    "mcp tool get_genome_findings",
    "mcp tool get_health_status",
    "mcp tool get_import_status",
    "mcp tool get_note",
    "mcp tool get_source",
    "mcp tool get_timeline",
    "mcp tool get_trend",
    "mcp tool get_wearables",
    "mcp tool list_care_directives",
    "mcp tool list_documents",
    "mcp tool list_genome_comparisons",
    "mcp tool list_notes",
    "mcp tool list_pending_documents",
    "mcp tool list_profiles",
    "mcp tool list_records",
    "mcp tool lookup_variant",
    "mcp tool propose_change",
    "mcp tool search_observations",
    "mcp tool submit_import",
];

/// Which kind of output a transport test lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Http,
    McpTool,
}

impl Transport {
    fn owns(self, id: &str) -> bool {
        let mcp = id.starts_with("mcp tool ");
        match self {
            Transport::Http => !mcp,
            Transport::McpTool => mcp,
        }
    }
}

/// The declared policy of `id`, None while it is unconverted or unknown.
pub fn policy(id: &str) -> Option<Policy> {
    DECLARED.iter().find(|s| s.id == id).map(|s| s.policy)
}

/// Compare what `transport` actually serves (`found`) with [`DECLARED`] and [`UNCONVERTED`].
/// Returns every problem: an output with no policy, an entry for an output that does not exist,
/// an id listed twice, or listed both as declared and unconverted.
pub fn audit(transport: Transport, found: impl IntoIterator<Item = String>) -> Result<(), Vec<String>> {
    audit_against(transport, found, DECLARED, UNCONVERTED)
}

/// [`audit`] over explicit lists, so the check itself can be shown to fail.
pub fn audit_against(
    transport: Transport,
    found: impl IntoIterator<Item = String>,
    declared: &[Surface],
    unconverted: &[&str],
) -> Result<(), Vec<String>> {
    let found: BTreeSet<String> = found.into_iter().collect();
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for id in declared.iter().map(|s| s.id).chain(unconverted.iter().copied()) {
        if !seen.insert(id) {
            problems.push(format!(
                "{id}: listed twice (DECLARED and UNCONVERTED together count once)"
            ));
        }
    }
    for id in &found {
        if !seen.contains(id.as_str()) {
            problems.push(format!(
                "{id}: no declared visibility policy; add it to visibility::surfaces::DECLARED"
            ));
        }
    }
    for id in seen.iter().filter(|id| transport.owns(id)) {
        if !found.contains(*id) {
            problems.push(format!("{id}: listed in visibility::surfaces but not served"));
        }
    }
    if problems.is_empty() { Ok(()) } else { Err(problems) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_output_without_a_policy_fails() {
        let declared = [s("GET /a", NoProfileData)];
        assert!(audit_against(Transport::Http, ids(&["GET /a", "GET /b"]), &declared, &["GET /b"]).is_ok());
        let err = audit_against(Transport::Http, ids(&["GET /a", "GET /c"]), &declared, &["GET /b"])
            .expect_err("missing and obsolete routes must fail the audit");
        assert!(err.iter().any(|e| e.starts_with("GET /c: no declared")), "{err:?}");
        assert!(err.iter().any(|e| e.starts_with("GET /b: listed")), "{err:?}");
    }

    #[test]
    fn an_output_is_listed_once() {
        let declared = [s("GET /a", Audience)];
        let err = audit_against(Transport::Http, ids(&["GET /a"]), &declared, &["GET /a"])
            .expect_err("a route cannot be listed twice");
        assert!(err.iter().any(|e| e.contains("listed twice")), "{err:?}");
    }

    #[test]
    fn each_transport_checks_only_its_own_entries() {
        let declared = [s("GET /a", NoProfileData), s("mcp tool t", Audience)];
        assert!(audit_against(Transport::Http, ids(&["GET /a"]), &declared, &[]).is_ok());
        assert!(audit_against(Transport::McpTool, ids(&["mcp tool t"]), &declared, &[]).is_ok());
    }

    #[test]
    fn the_lists_hold_no_duplicates() {
        let mut seen = BTreeSet::new();
        for id in DECLARED.iter().map(|s| s.id).chain(UNCONVERTED.iter().copied()) {
            assert!(seen.insert(id), "{id} listed twice");
        }
    }
}
