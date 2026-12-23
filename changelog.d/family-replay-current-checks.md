### Fixed

- **An agent that repeats a proposal no longer reads a pregnancy warning it may not see any more (#548).** A correction of a lab result sent again with the same request id was answered with the checks of the first call, also after the agent lost access to sensitive results. It is now answered with the checks the agent may be shown at that moment. The proposal itself does not change.
