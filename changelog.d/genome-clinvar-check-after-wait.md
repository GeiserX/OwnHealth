### Fixed

- **A ClinVar check that waits while a finding is withdrawn or restored now uses the new state (#704).** Before, the check could tell a change of a finding that was just withdrawn, tell the change of a restored finding too late, or give a second alert for the same change.
