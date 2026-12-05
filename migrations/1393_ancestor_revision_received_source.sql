-- The source that sent the resource a shared relative's revision received. A revision that received
-- nothing (a person's correction) names none, so a repeat is compared with what the same issuer last
-- sent for the same resource id, never with a resource carried forward from another issuer.
alter table family_ancestor_revision add column received_src_id text references src on delete set null;
create index on family_ancestor_revision (received_src_id);
-- The descendant link the resource came through: the link its import created, the link an approval
-- corrected, or the link a settled document move reused. Only that link matches the resource again.
alter table family_ancestor_revision add column received_member_id uuid references family_member on delete set null;
create index on family_ancestor_revision (received_member_id);
-- The issuer key of the file when the resource arrived. A file of several cards keeps only its last
-- card's key, so the key of each earlier card would otherwise be lost.
alter table family_ancestor_revision add column received_issuer text;
