### Fixed

- **Accepting a corrected lab report while its earlier report moves no longer fails with an internal error (#592).** When one person accepted a new value and another moved or withdrew the earlier report at the same moment, the database could stop one of the two. Now one waits for the other. If the earlier value is gone by then, the acceptance answers that it can no longer be replaced.
