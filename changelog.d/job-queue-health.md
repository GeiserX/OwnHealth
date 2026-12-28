### Added

- **`ownhealth queue-health` tells a slow job queue from a stuck one.** It prints counts, ages and one state per job kind, as a table or as JSON. A long import that still runs shows as working, a queue with nothing to do as idle, and a job whose worker died as stalled. It names job kinds only, never a person, a file or an error. deploy/README.md says what each state means and what to do.
