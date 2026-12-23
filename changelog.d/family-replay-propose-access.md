### Fixed

- **An agent that repeats a proposal no longer reads about records it may not see any more (#549).** A proposal sent again with the same request id was answered with what the first answer said, also after the agent lost access. It could still name a sensitive medication, say that a record exists, or say that a document prints a value. Those parts are now checked again for the agent's access at that moment. The proposal itself does not change.
