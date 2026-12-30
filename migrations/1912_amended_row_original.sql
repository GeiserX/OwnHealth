-- 1912: what a changed value said before the date order of its report moved it to another day (#647).
--
-- A changed value (`amended_report`) replaces an earlier result of its day. When the chosen order gives the row
-- another day, it waits as a result of its own. This keeps the row as the import wrote it, one per review item, so
-- that every later answer starts from the import and a changed answer can bring the link back. Only
-- `ownhealth-ingest-pdf/src/date_order.rs` reads it: no card, list, agent answer or ZIP shows it.
create table amended_row_original (
  review_item_id uuid primary key references review_item on delete cascade,
  payload jsonb not null,
  created_at timestamptz not null default now()
);

-- Only a rejected item can come back to the queue. An accepted or a dismissed one has no use for its copy,
-- whichever way it was closed.
create function oh_drop_amended_row_original() returns trigger language plpgsql as $$
begin
  delete from amended_row_original where review_item_id = new.id;
  return null;
end $$;

create trigger review_item_drop_original after update of status on review_item
  for each row when (new.status in ('accepted', 'dismissed'))
  execute function oh_drop_amended_row_original();
