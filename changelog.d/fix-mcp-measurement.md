### Fixed

- **MCP grounding.** A proposed row is no longer grounded by a line that only shares a word of its name (HDL for LDL), by a bound printed where a measured value is proposed, or by another unit beside the value. A per-volume unit printed after a range or a flag (`4000-10000 /µL`) is read as that unit. The place stays for a person to compare, and the row starts unticked.
- **MCP proposal numbers.** Proposed values are read with the separators of the report's language, not the token's. When the report's language is unknown, a number that reads two ways is held for review, and each row shows how it would be stored.
- **MCP observation changes.** `propose_change` can add a qualitative result or a titre, and can add, correct or clear a lab's printed range and flag. Clearing a printed range, here or in review, also clears the reference bounds read from it and the high or low judged from them. Extraction rows and `propose` rows carry the printed flag too.
