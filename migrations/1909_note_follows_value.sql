-- 1909, notes: one current note after a correction (#526).
--
-- Until this release a correction copied the journal notes of the old value to the corrected one and left the
-- originals current, so each note was stored twice. A correction now moves the note. This retires the originals
-- that earlier corrections left behind.
--
-- An original is retired only when it is certain: it is a current journal note, no live result cites its source any
-- more, and a later version of its result has a current journal note that equals it in every field a copy kept,
-- the recorded time included, with as many citations and quotes. A pair where either note was edited no longer
-- matches and stays as it is. After several corrections only the note on the last version stays: every earlier one
-- has a later equal.
--
-- Only status, status_reason and superseded_at change. The copy gets no link to the original, because a stored note
-- never changes. The reason is the one a move writes (MOVED_WITH_VALUE in ownhealth-core/src/notes.rs).
with recursive version as (
  select n.id as note_id, n.profile_id, o.id as observation_id, o.src_id
  from note n
  join observation o on o.profile_id = n.profile_id and o.src_id = n.attach_to
  where n.status = 'current' and n.kind = 'journal' and o.status = 'superseded'
    and not exists (
      select 1 from observation live
      where live.profile_id = n.profile_id and live.src_id = n.attach_to and live.status in ('current', 'provisional')
    )
  union
  select v.note_id, v.profile_id, o.id, o.src_id
  from version v
  join observation o on o.supersedes = v.observation_id and o.profile_id = v.profile_id
)
update note original
set status = 'superseded', status_reason = 'moved to the value that replaced this one',
    superseded_at = clock_timestamp()
where original.status = 'current' and original.kind = 'journal'
  and exists (
    select 1 from version v
    join note kept on kept.profile_id = v.profile_id and kept.attach_to = v.src_id
    where v.note_id = original.id
      and kept.id <> original.id and kept.attach_to <> original.attach_to
      and kept.status = 'current' and kept.kind = 'journal'
      and kept.body = original.body
      and kept.recorded_at = original.recorded_at
      and kept.author_kind = original.author_kind
      and kept.author_id is not distinct from original.author_id
      and kept.title is not distinct from original.title
      and kept.lang is not distinct from original.lang
      and kept.effective_at is not distinct from original.effective_at
      and kept.visit_id is not distinct from original.visit_id
      and kept.appointment_id is not distinct from original.appointment_id
      and kept.relative_ids is not distinct from original.relative_ids
      and kept.sensitivity is not distinct from original.sensitivity
      and (select count(*) from note_source c where c.note_id = kept.id)
        = (select count(*) from note_source c where c.note_id = original.id)
      and (select count(*) from note_quote q where q.note_id = kept.id and q.document_id is not null)
        = (select count(*) from note_quote q where q.note_id = original.id and q.document_id is not null)
  );
