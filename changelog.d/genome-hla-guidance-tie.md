### Fixed

- An HLA result that a genome file gives only by its phenotype, such as `*58:01 positive`, can now show the guideline text of another file with the same result for the same marker. It can also lend its own text to that file. When the marker is not certain, the text stays missing (#596).
- When two genome files give the same HLA result with the same confidence, the findings list, the drug check, the gene grid, the medication badge and the doctor summary now name the same file, whichever was imported first. The file with the first sample ID is named (#596).
