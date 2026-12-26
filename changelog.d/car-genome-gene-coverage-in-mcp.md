### Fixed

- **An agent that asks about one gene now learns how well the file read it.** `get_genome_findings` answered an empty list for a gene read in part and for a gene read in full, so the two looked the same. With `gene`, the answer now has `coverage`: assessed, partial, not assessed, unknown or withheld, with the reason and the share read when the file gives them. A gene with a withheld finding says only `withheld`. The answer also says that `no_findings` is never a negative result. A call without `gene` answers as before.
