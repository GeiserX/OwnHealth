### Fixed

- **A FHIR result corrected by hand during a change of sex at birth or birth date gets the right range (#572).** When the correction was saved while the stored results were being judged again, the new version could keep the range and flag for the old sex or age. It is now judged once more afterwards.
