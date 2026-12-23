### Fixed

- **A result typed in while sex at birth or birth date is corrected gets the right range (#523).** An entry saved at the moment of the correction could keep the range and flag of the old value, and nothing judged it again. The entry and the correction now wait for each other. Typing a result still never waits for a running import.
