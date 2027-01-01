### Fixed

- **ClinVar: the list of changes and the weekly comparison no longer wait for the database to compile their questions (#707).** PostgreSQL expected much more work than there was, so it compiled such a question each time before it answered. In the measured case that took up to 5.4 seconds, for an answer that took milliseconds. What people see stays the same.
