### Fixed

- **An Apple Health import that fails after a move or a confirmed birth date leaves no ECG file behind.** The import stored the ECG files first. When it then failed, for example because the database disk was full, the files could stay on the disk although no document named them. Now the clean-up removes them, and the next run stores them again.
