### Fixed

- **A page that confirms a stored result is never left on a replaced version.** A PDF import cites a stored result only while it is still current. If it was replaced at the same moment, the citation reaches the new version. If it was replaced before, the row goes to review instead of being skipped. This holds for a copy of the same file and for another edition of the same sample. A later import of a different sample no longer misses that page and takes it for a duplicate.
- **A hand entry that repeats a stored result saves it as its own result** when that stored result was replaced meanwhile, instead of citing the replaced version.
