### Fixed

- **Genome: a view for a past date no longer loses a finding when one of two files was retracted later (#564).** The answer took the row of the retracted file first, then dropped it, and the row of the other file was already gone. Files that no longer answer are now left out before one row is chosen. The findings and the drug check both do this.
