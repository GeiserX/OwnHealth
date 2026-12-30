### Fixed

- **An import that finished late is no longer reported as failed.** On its last attempt, an import could run longer than the server waits for it. It was then reported as failed, although it was saved.
- **A late import and the cleanup of its job can no longer block each other.** The database ended one of the two, so the import could be lost.
