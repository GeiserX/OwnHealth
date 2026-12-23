### Fixed

- **Proposing a lab result no longer tells an agent that a result it may not read is on file (#550).** An agent that proposed a test, a value and a date was told when the result repeated or contradicted an accepted one, also when that one is marked as sensitive. The agent is now told only about results it may read. The person who reviews the proposal sees the match on the card if they may read that result.
