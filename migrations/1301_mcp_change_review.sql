-- Reviewed MCP changes share the existing review queue and lifecycle.
alter table review_item drop constraint review_item_kind_check;
alter table review_item add constraint review_item_kind_check check (kind in ('candidate_row', 'agent_proposal',
  'fhir_unmapped', 'document_identity', 'amended_report', 'rederive_diff', 'genome_reinterpretation', 'job_failed',
  'restore_check_failed', 'pending_document', 'near_duplicate', 'encrypted_document', 'source_gap',
  'fhir_unmapped_summary', 'family_proposal', 'imaging_study', 'mcp_change'));
