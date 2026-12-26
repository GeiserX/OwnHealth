### Fixed

- **A sentence in a code field of a facts file reaches an agent marked as text from the file.** Fields such as an HGVS name, a genotype, a LOINC or RxNorm code and a guideline's level or link came as plain strings, whatever the file held. In `get_genome_findings` and `lookup_variant` they stay plain only in the exact form of their field, and any other value comes as `untrusted_text`. The platform and the tool version are now always `untrusted_text`. The import accepts the same files as before.
