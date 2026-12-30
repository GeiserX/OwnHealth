### Fixed

- **An import on a server with a full disk now waits and says which storage is full.** It keeps the uploaded file, removes its temporary files, tries again by itself every 30 to 60 minutes and finishes once there is space. Imports that wait together do not all start again together. Until now an import gave up after about 15 minutes, and the file had to be uploaded again. An import that still finds the disk full after 30 days ends, with a message on Import & review.
- **An upload that fills the server's disk says so.** The answer names the storage that is full, and no document or import is created. Until now it was "Internal error".
