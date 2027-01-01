### Fixed

- **Two reports that print the same provisional results can be read at the same moment (#708).** Before, the database could stop one of the imports with an error, and it ran again. Now the imports of one person's printed reports lock the stored results one import after the other, and the withdrawal or move of such a report takes its turn with them. An import that finds a report being withdrawn or moved may still need to run again later.
- **A final report that prints a provisional result twice is now imported (#708).** Before, its import failed.
