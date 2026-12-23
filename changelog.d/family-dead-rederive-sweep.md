### Fixed

- **Results no longer keep the old range for good when the re-check after a corrected sex or birth date fails (#531).** Correcting either one re-checks the profile's lab results in the background. If that failed on every try, for example because the disk was full, the results kept the ranges and flags of the old values until the profile was changed again. OwnHealth now starts the re-check again the next time it starts.
