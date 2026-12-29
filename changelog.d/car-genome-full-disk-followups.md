### Fixed

- **A PDF or a photo whose import gave up waiting for disk space can be imported again.** Upload or send the same file again, and its import starts again. Until now the message asked for the file again, but the file then counted as one that was already there.
- **An import waits only for the disk that stopped it.** Until now a second full disk held it back too. An import that waited for the database now starts and tries, because the free space of that disk cannot be measured.
- **A vendor sign-in that cannot be saved because a disk is full says that you have to start it again.** Until now the answer said that the same request works again, but a sign-in works only once.
- **A mailbox that runs out of space and also cannot move its mail shows both causes.** Until now only the server log named the folder.
- **`ownhealth queue-health` also works when the data folder is missing or cannot be written, and creates no folder.** A job that ended still counts as `failed` until the removal of its files is queued.
