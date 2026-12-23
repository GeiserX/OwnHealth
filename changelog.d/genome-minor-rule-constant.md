### Fixed

- **Genome: the answers about a child no longer show that a result is hidden (#561).** `withheld.minor_rule` was the number of findings that the minor rule keeps back, counted after the filters. Asking about one gene could show that the child has a hidden result in it. The field is now 1 for every minor and 0 for everyone else. The Genome page shows one fixed note without a number. The list of ClinVar changes, the list of withdrawn findings and the gene boxes no longer give a hidden result away. A hidden finding asked for by its id gets the answer of an id that does not exist.
