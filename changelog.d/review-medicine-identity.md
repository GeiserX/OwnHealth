### Fixed

- **Medicines: a saved RxNorm code now says which drug a medicine is (#525).** The checks read only the ingredient and the name, so a medicine under an unknown brand stayed "not assessed" even when its code named the drug, and one drug under two names counted as two. The code now comes first, then the ingredient, then the name. The drug check, the status flags, the dashboard, the gene grid and the PREVENT calculator all follow the same rule. A code that the drug table does not know, or one of another system, changes nothing.
- **Medicines: a code and a name for different drugs are now reported (#525).** The check uses the code. The drug check says so on the row of the medicine, in `identity_conflict`, for the drug of the code and for the drug of the name. A PREVENT result whose statin or blood pressure input depends on such a medicine carries a note.

### Added

- Medicine records in the API have `drug_identity`: the drug that the checks read, and the two drugs when the code and the words differ. It is null when the drug table does not know the medicine (#525).
