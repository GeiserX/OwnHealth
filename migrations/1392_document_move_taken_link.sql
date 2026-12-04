-- A pending document move names the exact descendant link it withdrew, if any. Its holder keeps the
-- relative while the move waits for review. A move that withdrew no link gives nobody that hold.
-- A move already pending here does not record which link it withdrew, and nothing here can tell, so
-- it keeps no hold: an editor reconciles it (`taken_member_id` stays null).
alter table family_ancestor_document_move
  add column taken_member_id uuid references family_member on delete set null;
create index family_ancestor_document_move_taken on family_ancestor_document_move (taken_member_id);
