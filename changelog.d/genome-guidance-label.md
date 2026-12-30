### Fixed

- A newer genome file with a guideline text for another phenotype no longer hides an older text that fits the result (#590).
- A guideline text from one genome file is shown for the result of another file only when both files give exactly the same result, with the same variants behind it. Files that give no phenotype, score or genotype share no text. Before, the phenotype was enough, although another score or genotype can mean another dose. So a text that was shown before can now be missing. HLA results are compared by the marker alone. This applies to the drug check, the findings list and the drug names in the doctor summary (#590).
- In the drug check for phenytoin, a newer text without a phenotype label no longer hides an older one that is labelled for the result. A CYP2C9 result with an activity score and no phenotype now gets the text for its score (#590).
