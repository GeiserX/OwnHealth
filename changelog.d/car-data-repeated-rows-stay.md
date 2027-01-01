### Fixed

- **A lab report keeps the results that another report also printed (#632).** When a second report repeated a result, only the first one stored it. If you then moved the first report to another profile or retracted it, the result left your lists and trends, although the second report was still there. Now the second report keeps it.
  - **It stays by itself** if the import had stored it without your help, it has no sensitive label, and both reports print the same row for the same sample time. It is provisional if every report that still prints it is a preliminary one.
  - **Else the row waits in Import & review**, as the second report prints it. That is so if you had accepted, corrected or labelled the result, or if the unit, the range or the sample time differ. A label stays on the card, so only people who may read such results see it. If you had corrected the value, enter it again on the card: the card shows the printed one. If one report printed the row alike, you are not asked about the others.
  - **A report that was read more than once:** a row that only an earlier reading found waits without a date, and you enter the day.
  - **A report that comes back, or is read after a newer one:** the rows that the newer report also holds wait. The card names the result that is already there. If you accept it, the value is stored a second time.
  - **After the update:** no stored result changes and no card opens. But when you later move or retract a report, rows of reports that were imported before this version can wait if the report prints a sample time, because the older import did not keep how exact that time was.
  - **Not covered yet:** files in FHIR or C-CDA format, and files approved from a clinical archive.
