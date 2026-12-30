### Fixed

- **Deleting a profile while one of its imports fails can no longer end in a database deadlock.** The deletion could fail and had to be repeated. This was more likely on a server restored from a backup.
