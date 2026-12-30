### Fixed

- **Correcting a record while an agent's change to it is accepted no longer ends in an error.** When both happened at the same moment on the same appointment, supplement plan or other clinical record, such as a condition, each could wait for the other until the database stopped one with "Internal error.". Now the second waits its turn. If the agent's change went first, the correction is refused because the record was already replaced. (#626)
