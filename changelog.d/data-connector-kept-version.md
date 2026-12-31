### Fixed

- **A connected record system can no longer hide a correction behind an old version number (#694).** A SMART on FHIR server gives each version of a record an id. OwnHealth trusted that id, so when a server corrected a record and kept the id, the correction was left out and nothing said so. OwnHealth now compares the content too. A correction waits in Review beside the value you have. Records that did not change do not come in a second time. With the first pull after the update, OwnHealth also finds the corrections it left out before, if the server still sends them.
