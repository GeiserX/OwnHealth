### Fixed

- **A FIT or Gadgetbridge file that moves to another profile takes its readings along.** The move removed them from the old profile and did not add them to the new one. If a file was moved before this version, upload it again to the profile it is on now.
- **A move no longer asks a person to read a file that has no results to read.** Such files are the ECG files of an Apple Health export, a clinical archive with its support files, and WebP photos of medicine labels. Such a file does not move while a saved reading or record names it as its source, because the move would remove that reading or record. OwnHealth says so and changes nothing.
