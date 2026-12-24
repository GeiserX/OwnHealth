### Fixed

- **Medicines: a saved RxNorm code now says which drug a medicine is (#525).** The checks read only the ingredient and the name, so a medicine under an unknown brand stayed "not assessed" even when its code named the drug, and one drug under two names counted as two. The code now comes first, then the ingredient, then the name. The drug check, the status flags, the dashboard, the gene grid and the PREVENT calculator all follow the same rule. A code that the drug table does not know, or one of another system, changes nothing.
- **Medicines: a code and a name for different drugs are now reported (#525).** The check uses the code. The drug check says so on the row of the medicine, in `identity_conflict`, for the drug of the code and for the drug of the name. A PREVENT result whose statin or blood pressure input depends on such a medicine carries a note.
- **Medications page: each medicine is checked as the drug that the server names (#525).** The page chose the drug from the ingredient or the name, so a medicine with a known code and an unknown name read "not assessed". The gene check, its badges, the links to the drug check and the search suggestions now use one rule: the drug of the record, then the ingredient, then the name.
- **Medications page: History has one group per drug (#525).** One drug under two names was two groups, and a corrected name left the old version in a group of its own. A version now shows its own name when it is not the title of the group, and a corrected version stays with its correction.
- **Medications page: a medicine whose code and name differ says so on its row (#525).** The row names both drugs and the one that the checks use. In History such a medicine has a group of its own, and the drug check shows the difference on its row.
- **Correcting a medicine's name no longer keeps the old code unseen (#525).** The form kept the saved code under the new name, so the checks would still read the old drug. The code now goes when the name changes, unless the new name has a match in the drug table or the person ticks the box that keeps the saved code.

### Added

- Medicine records in the API have `drug_identity`: the drug that the checks read, and the two drugs when the code and the words differ. It is null when the drug table does not know the medicine (#525).
