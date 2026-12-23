### Fixed

- **Correcting a result while its document moves no longer fails with an internal error.** When one person corrected a result and another moved its document to a different profile at the same moment, the database could stop one of the two. Now one waits for the other. A correction that comes after the move answers that the result can no longer be changed. The same holds for a correction an agent proposed that a person approves.
