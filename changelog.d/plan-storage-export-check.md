### Fixed

- **An Apple Health import looks at the free disk space before it writes anything.** It estimates what it needs, and waits at once when the disk is too full. Until now it first filled the disk with temporary files. When it stops for any reason, it also removes the ECG recordings it had already stored.
