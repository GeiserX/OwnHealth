### Fixed

- **Adding a label photo to a medicine no longer makes another change to it fail.** When someone added a photo at the same moment as an agent's change to that medicine was accepted, or the profile was deleted, each could wait for the other until the database stopped one with an error. Now the second waits its turn. (#641)
