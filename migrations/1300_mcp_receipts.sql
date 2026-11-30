-- MCP v2 write receipts and the token lifetime guard for document text and images.
-- Receipts contain opaque identifiers, result codes and statuses. Domain data stays in its own store.

create table mcp_receipt (
  token_id uuid not null references api_token on delete cascade,
  tool text not null,
  profile_id uuid not null references profile on delete cascade,
  request_id uuid not null,
  fingerprint bytea not null check (octet_length(fingerprint) = 32),
  response json not null,
  created_at timestamptz not null default now(),
  primary key (token_id, tool, profile_id, request_id));
create index on mcp_receipt (profile_id);

create table mcp_document_read (
  token_id uuid primary key references api_token on delete cascade,
  read_at timestamptz not null default now());
