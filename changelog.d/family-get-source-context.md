### Fixed

- **The review card lists a source the agent opened by its id (#553).** The card shows what an agent read in the hour before it proposed something. A source it opened with `get_source` or as a resource, and the document that source comes from, were missing from that list and from the source ids in the audit log. Both are listed now.
