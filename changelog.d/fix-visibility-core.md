### Changed

- Every HTTP route and MCP tool now has a declared visibility policy, checked in CI: a new route or tool that does not say how it decides what its caller may see fails the build. A shared reader in the core decides, for one caller, whether each fact (and everything derived from it) may be shown, in Rust and in SQL from one definition.
