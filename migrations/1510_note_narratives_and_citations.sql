-- Profile narratives, doctor briefs and visit preparation on the existing note table.
-- A note version can cite sources beyond its bounded document quotes, and a visit-prep note can
-- point at the appointment it prepares for.

alter table note drop constraint note_kind_check;
alter table note add constraint note_kind_check check (kind in (
  'priorities', 'journal', 'finding_comment',
  'note', 'current_state', 'visit_note', 'visit_prep', 'records_request',
  'profile_narrative', 'doctor_brief'
));

alter table note drop constraint note_body_check;
alter table note add constraint note_body_check check (
  length(body) <= case
    when kind in ('current_state', 'visit_note', 'visit_prep', 'records_request',
                  'profile_narrative', 'doctor_brief') then 24000
    else 4000
  end
);

-- No ON DELETE action: note rows are immutable, and profile deletion retries in FK order.
alter table note add column appointment_id uuid references appointment(id);

create index note_appointment_idx
  on note (appointment_id)
  where appointment_id is not null;

-- One current profile narrative per profile, as for the current state.
create unique index note_one_profile_narrative
  on note (profile_id)
  where kind = 'profile_narrative' and status = 'current';

-- Ordinary citations of one note version. Each version keeps its own list, so a revision can add
-- or drop a citation without changing what an earlier version cited.
create table note_source (
  note_id uuid not null references note(id) on delete cascade,
  -- No upper bound: a writer sends at most 20, and a new version also keeps the earlier citations
  -- its writer cannot open, which must not count against their 20.
  position smallint not null check (position >= 0),
  src_id text not null references src(id),
  primary key (note_id, position),
  unique (note_id, src_id)
);

create index note_source_src_idx on note_source (src_id);
