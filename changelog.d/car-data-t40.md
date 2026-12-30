### Fixed

- **A reading that an agent proposed is no longer lost when its file moves to another profile.** The move removed the reading, and the new import did not bring it back. A file now stays on its profile while a reading that an agent proposed first is saved from it, also when somebody corrected that reading since. Remove the reading first, then move the file. A correction of a value that the import itself read does not hold the file, whether an agent or a person made it. The move drops that correction, and the import on the new profile reads the printed value again.
