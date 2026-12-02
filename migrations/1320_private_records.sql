-- Lane C (MCP v2): extended long notes with source quotations, versioned care directives,
-- and versioned cycle records.

-- ---------------------------------------------------------------------- note ----

alter table note drop constraint note_kind_check;
alter table note add constraint note_kind_check check (kind in (
  'priorities', 'journal', 'finding_comment',
  'note', 'current_state', 'visit_note', 'visit_prep', 'records_request'
));

alter table note drop constraint note_body_check;
alter table note add constraint note_body_check check (
  length(body) <= case
    when kind in ('current_state', 'visit_note', 'visit_prep', 'records_request') then 24000
    else 4000
  end
);

alter table note
  add column title text check (title is null or length(title) <= 500),
  add column visit_id uuid references encounter(id),
  add column relative_ids uuid[] not null default '{}';

create unique index note_one_current_state
  on note (profile_id)
  where kind = 'current_state' and status = 'current';

create index note_profile_status_idx
  on note (profile_id, status, coalesce(effective_at, recorded_at) desc, id desc);

create index note_visit_idx
  on note (visit_id)
  where visit_id is not null;

-- A moved document can be deleted while the original profile retains its source history.
-- Keep the source handle and citation coordinates when the document is gone.
alter table src
  drop constraint src_document_id_fkey,
  drop constraint src_extraction_run_id_fkey,
  drop constraint src_candidate_row_id_fkey,
  drop constraint src_check;
alter table src
  add constraint src_document_id_fkey
    foreign key (document_id) references document(id) on delete set null,
  add constraint src_extraction_run_id_fkey
    foreign key (extraction_run_id) references extraction_run(id) on delete set null,
  add constraint src_candidate_row_id_fkey
    foreign key (candidate_row_id) references candidate_row(id) on delete set null,
  add constraint src_document_region_page_check
    check (kind <> 'document_region' or page_no is not null);

-- Bounded quotations are stored separately from authored note text. Reads require a visible
-- document and source, even when deletion leaves the quote text in storage.
create table note_quote (
  id uuid primary key default gen_random_uuid(),
  note_id uuid not null references note(id) on delete cascade,
  position smallint not null check (position >= 0 and position < 4),
  src_id text not null references src(id),
  document_id uuid references document(id) on delete set null,
  page_no int not null check (page_no >= 1),
  bbox real[] check (bbox is null or array_length(bbox, 1) = 4),
  origin text not null default 'document_region'
    check (origin in ('document_region', 'document_page', 'ocr_text')),
  quoted_text text not null check (length(quoted_text) > 0 and length(quoted_text) <= 2000),
  clipped boolean not null default false,
  created_at timestamptz not null default now(),
  unique (note_id, position)
);

create index note_quote_note_idx on note_quote (note_id, position);
create index note_quote_src_idx on note_quote (src_id);

-- ------------------------------------------------------------ care_directive ----

create table care_directive (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile(id),
  title text not null check (length(title) > 0 and length(title) <= 500),
  body text not null check (length(body) > 0 and length(body) <= 4000),
  directive_status text not null default 'active'
    check (directive_status in ('active', 'retired')),
  effective_on date,
  author_kind text not null default 'person'
    check (author_kind in ('person', 'agent', 'import')),
  author_id uuid,
  recorded_at timestamptz not null default now(),
  src_id text not null references src(id),
  accepted_by text not null default 'person'
    check (accepted_by in ('auto', 'person', 'import')),
  status text not null default 'current'
    check (status in ('provisional', 'current', 'superseded', 'retracted')),
  status_reason text,
  supersedes uuid references care_directive(id),
  superseded_at timestamptz,
  sensitivity text[] not null default '{}'
    check (sensitivity <@ array['mental_health', 'reproductive', 'sexual_health'])
);

create trigger care_directive_lifecycle before update on care_directive
  for each row execute function oh_clinical_lifecycle_guard();

create index care_directive_profile_status_idx
  on care_directive (profile_id, status, effective_on desc, recorded_at desc, id desc);

create unique index care_directive_one_successor
  on care_directive (supersedes)
  where supersedes is not null;

-- --------------------------------------------------------------- cycle_entry ----

create table cycle_entry (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile(id),
  entry_date date not null,
  flow text check (flow is null or flow in ('none', 'spotting', 'light', 'medium', 'heavy')),
  pain smallint check (pain is null or (pain >= 0 and pain <= 10)),
  symptoms text[] not null default '{}'
    check (coalesce(array_length(symptoms, 1), 0) <= 20),
  note text check (note is null or length(note) <= 4000),
  recorded_at timestamptz not null default now(),
  src_id text not null references src(id),
  accepted_by text not null default 'person'
    check (accepted_by in ('auto', 'person', 'import')),
  status text not null default 'current'
    check (status in ('provisional', 'current', 'superseded', 'retracted')),
  status_reason text,
  supersedes uuid references cycle_entry(id),
  superseded_at timestamptz,
  sensitivity text[] not null default array['reproductive']
    check (
      sensitivity <@ array['mental_health', 'reproductive', 'sexual_health']
      and 'reproductive' = any(sensitivity)
    )
);

create trigger cycle_entry_lifecycle before update on cycle_entry
  for each row execute function oh_clinical_lifecycle_guard();

create unique index cycle_entry_one_current_per_day
  on cycle_entry (profile_id, entry_date)
  where status = 'current';

create index cycle_entry_profile_date_idx
  on cycle_entry (profile_id, status, entry_date desc, id desc);

create unique index cycle_entry_one_successor
  on cycle_entry (supersedes)
  where supersedes is not null;
