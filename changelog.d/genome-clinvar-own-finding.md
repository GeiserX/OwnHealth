### Fixed

- **ClinVar: a change to a child's finding that shows is judged from that finding alone (#576).** A second finding on the same variant that is kept back for a minor neither stops its alert nor adds one.
- **ClinVar: a change made while a finding was withdrawn is told by a check that starts after the restore (#600).** A downgrade then has its alert, also when two findings have the same ClinVar record. A person of age can get such an alert for an older change right after the upgrade.
- **ClinVar: a release with two rows for one record reads the same in every order for the guardians of a minor (#600).** The row at the variant of a finding counts first. When the rows do not agree, a finding shows the current class of its own variant or none.
- **ClinVar: the guardians of a minor read a change, and the current class of a finding, only when a finding that shows supports it (#600).** The person reads the other changes once they are of age.

### Changed

- **ClinVar: the guardians of a minor and the person of age each have their own alert of a change (#600).** When a guardian dismisses an alert, the person still has theirs on the day they come of age.
- **ClinVar: for the guardians of a minor, changes are compared anew after this upgrade (#600).** ClinVar alerts and changes from before the upgrade are no longer listed for a child. The first check compares each finding with its genome file and reports the current differences again, once. It is due right after the upgrade and runs by itself, and the Genome page shows when it did. Until a ClinVar release has been compared, the Genome page says that the older alerts are not shown and what to do if no release arrives. People and agents without access to genome data are not told. The older alerts stay stored, and the person has them once they are of age. Nothing starts anew for a person of age.
- **Genome page: the list of findings says where its ClinVar rating comes from (#600).** It is the one in the genome file. Later changes are in the ClinVar history. For a minor, agents get the newer rating (`clinvar_now`) from the first ClinVar release after the upgrade on.
- **Genome page: a genome that cannot be compared with ClinVar now says what to do (#600).** This is a genome whose calls file cannot be read, or one that was not made with GRCh38.
