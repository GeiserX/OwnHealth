### Fixed

- **A drug check for a past date now holds the medicines and lab results that were on file then.** Before, `check_drug` with `as_of` listed medicines that were entered later. It also left out medicines that were withdrawn since. A version whose file left the profile does not count. The answer for a past date now says that later entries are not included and later corrections are not applied. A drug check without a date does not change.
