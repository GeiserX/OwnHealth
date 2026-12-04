-- A pending document move names the exact descendant link it withdrew, if any. Its holder keeps the
-- relative while the move waits for review. A move that withdrew no link gives nobody that hold.
alter table family_ancestor_document_move
  add column taken_member_id uuid references family_member on delete set null;
create index family_ancestor_document_move_taken on family_ancestor_document_move (taken_member_id);
-- A move still pending took the latest link of its document that is no longer current.
update family_ancestor_document_move f set taken_member_id = (
  select m.id from family_member m join src s on s.id = m.src_id
  where m.ancestor_id = f.ancestor_id and s.document_id = f.document_id and m.status = 'retracted'
  order by m.superseded_at desc nulls last, m.id desc limit 1)
where f.pending;
