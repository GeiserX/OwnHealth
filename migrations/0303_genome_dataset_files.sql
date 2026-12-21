-- Where a genome dataset's raw files live (#418). `files` keeps the facts file's own list (role, path
-- relative to the sample folder, size, index path); `inputs` keeps the optional pointers to the reads or
-- the VCF the run started from (absolute paths on the machine that ran OwnGenome). Paths only: the
-- bytes OwnHealth holds are still the *_blob columns. Datasets imported before this keep '[]' until a
-- re-import of the same facts file, which needs no other change.
alter table genome_dataset
  add column files jsonb not null default '[]',
  add column inputs jsonb not null default '[]';
