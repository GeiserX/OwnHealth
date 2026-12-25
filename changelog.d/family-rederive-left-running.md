### Fixed

- **A re-check that a restart interrupted no longer waits for a second restart (#584).** Correcting the sex or birth date on a profile re-checks its lab results in the background. If OwnHealth stopped during the last try, the next start did not see that the re-check was lost, and the results kept the old ranges and flags until one more restart. It is now queued again at the first start, and also when the last try is lost while OwnHealth keeps running.
