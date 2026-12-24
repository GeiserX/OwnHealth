### Fixed

- **Review list: many open ClinVar alerts of an adult no longer slow down each page (#602).** The list, its counts and the counts per file read several rows of the database for every alert. Now one query reads many of them together. No list and no count changes.
