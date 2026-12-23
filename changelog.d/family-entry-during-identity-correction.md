### Fixed

- **A result corrected by hand while sex at birth or birth date changes gets the right range (#523).** This is about a stored result whose report prints a range per sex or age. A correction saved at the same moment as the change of the profile could keep the range and flag of the old value, and nothing judged it again. The two now wait for each other. Typing a result still never waits for a running import.
- **The biomarker page says when a value changed while its form was open.** Correcting or withdrawing a value that was replaced in the meantime showed a technical message and kept the old value on screen. The page now says that nothing was saved and shows the current values.
