-- The source that sent the resource a shared relative's revision received. A revision that received
-- nothing (a person's correction) names none, so a repeat is compared with what the same issuer last
-- sent for the same resource id, never with a resource carried forward from another issuer.
alter table family_ancestor_revision add column received_src_id text references src on delete set null;
create index on family_ancestor_revision (received_src_id);
