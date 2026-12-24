### Fixed

- **A server older than the database no longer saves a correction (#530).** If another copy of OwnHealth upgraded the database while a server was running, that server could correct a record and lose a value it did not know, and nobody was told. It now refuses the correction for every kind of record and says why. This works from this release on: an earlier release cannot be changed.
- **A worker older than the database takes no jobs (#520).** It could store a lab result judged with its older rules. Its jobs now stay in the queue, with all their tries, for a worker of the current version. A server older than the database stores no new lab result either. This works from this release on.
