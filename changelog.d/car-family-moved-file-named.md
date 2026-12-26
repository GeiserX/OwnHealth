### Fixed

- **A profile that received a moved file can be deleted when another file still names it.** A later report records which earlier one it replaces, a file which one it is probably the same as, and an unlocked PDF its locked original. After that earlier file moved to another profile, deleting the profile failed with "Rows in ['document'] are still referenced." The file that stayed now lets go of the deleted one and keeps everything else (migration 1913, #658).
