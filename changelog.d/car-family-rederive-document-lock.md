### Fixed

- **Re-deriving results no longer fails when a document moves or a profile is deleted meanwhile.** Re-derivation runs after an upgrade, a corrected sex or birth date, or a new alias. When someone moved a document or deleted the profile at the same moment, the database could stop one of the two with an internal error. Now one waits for the other.
