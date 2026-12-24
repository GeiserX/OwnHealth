### Fixed

- **A repeated medication proposal no longer names another medication than the one it changes (#583).** When an agent sent a proposal to stop or change a medication again with the same request id, and could no longer read that medication, the answer could name another current one with the same name. It now names a medication only when approving the proposal changes that one. Approving it never changed the wrong record.
