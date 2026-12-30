### Fixed

- A newer genome file with a guideline text for another phenotype no longer hides an older text that fits the result (#590).
- When two genome files give the same phenotype but not the same score, the text of one file is no longer shown for the result of the other. The same holds when the star alleles differ, or when the files give no phenotype, score or genotype to compare, so a text that was shown before can now be missing. HLA results are compared by the marker alone. This applies to the drug check, the findings list and the drug names in the doctor summary (#590).
- In the drug check for phenytoin, a newer text without a phenotype label no longer hides an older one that is labelled for the result. A CYP2C9 result with an activity score and no phenotype now gets the text for its score (#590).
