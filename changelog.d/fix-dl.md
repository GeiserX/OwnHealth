Stored files could still be removed while a write was about to name them, or stay behind after a write failed.

- **Files claimed before they land.** Every write of a stored file now claims it in the transaction that names it. A file that an upload, an inbox or an arrival is about to name stays until that write commits, also when another profile shares the same file. A manual upload no longer loses its file to a removal queued before it. A file removal never waits for a backup: it runs again after the copy, so it holds no job worker.
- **Files from failed writes.** An upload, a shared file or a shortcut push that fails after its files landed queues their removal. The encrypted files of a Smart Health Link that waits for the issuer's approval are removed a day later if no import names them.
- **Held mail.** Releasing a held email locks its profile before the held item, in the same order as profile deletion.
