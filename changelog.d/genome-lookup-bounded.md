### Fixed

- **Genome: a raw lookup no longer holds every record it reads in memory (#494).** A lookup of one site keeps only the records that decide the answer. A region answer reads the files side by side and keeps only its page of 50 records. Before, a file with many overlapping records near the site could make one lookup use far more memory than usual. The answers, their order and the page cursors stay the same. A region is still read to its end, because the next cursor and the note about unreadable lines need all of it.
