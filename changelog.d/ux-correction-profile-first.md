### Fixed

- **Correcting a record while its profile is being deleted no longer ends in a database error (#608).** A correction in the Health log, of a clinical record, an appointment or a supplement plan took the record first and the profile second. The deletion takes them the other way round, so each could wait for the other until the database stopped one of them. The correction now takes the profile first, as the deletion does. If the deletion comes first, a Health log correction now answers 404 (no such record) where it answered 409 before.
