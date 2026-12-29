### Fixed

- **A withdrawn health log entry can come back.** An assistant can send a FHIR file with an entry that somebody withdrew before, such as a dose. Approving the unchanged entry closed the review item and stored nothing. Now the entry is stored, with the sensitive labels of the withdrawn one.
