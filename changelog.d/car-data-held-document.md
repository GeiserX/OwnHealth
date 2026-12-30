### Fixed

- **An import that takes very long no longer holds up the others.** The server can give up on such an import while it still runs. It then waited until that import ended, and other files stayed in the queue. Now it goes on with the other files. If the import was not saved, you are told about a minute after it ends. If it was saved after all, it counts as done.
- **A failed import no longer keeps the server from its next file.** Something else can be using the document of that import, such as a slow upload of the same file. The server waited for that before it went on. Now it goes on at once. You are told that the import failed when the document is free again.
