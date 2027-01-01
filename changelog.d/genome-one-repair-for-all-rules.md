### Fixed

- **Two servers with different rule versions no longer repeat the repair of a lost re-derivation.** This could happen when both servers used one database. The second repair changed no result, it only did the same work twice. Both servers need this version.
