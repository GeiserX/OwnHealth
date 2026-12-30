### Fixed

- **A health card imported while the profile is corrected now gets the range for the corrected profile (#570).** The import of a SMART Health Card or a SMART Health Link read the sex at birth and the birth date before it waited for its turn to write. When a correction was saved in between, a result could keep the range for the old sex or age and show High, Low or normal by mistake. The import now reads the profile again once no correction can change it. The check that the card belongs to the person uses the corrected birth date too.
