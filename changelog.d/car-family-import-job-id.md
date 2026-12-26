### Fixed

- **An import no longer takes another import's changed values off its counts.** When two imports of the same report overlapped, `GET /api/jobs` could leave the changed values of both out of the counts of the one that finished last. Each import now leaves out only the ones it found itself, and only once when it had to start again. An old import that overlapped another one of the same report no longer shows its counts to anyone, because nothing says which of the two found what.
