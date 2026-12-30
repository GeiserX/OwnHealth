### Fixed

- **A partly denied claim keeps its visit prompt in more cases.** "Claim denied (partially)" and "Not all services were denied" no longer count as a claim that was denied as a whole.
- **The result of an accept counts every row that was stored.** A report can have more rows than the page has loaded. "Accept the rows that pass every check" and the accept on a picked day take those too, and the number in the result now includes them.
- **The result of an accept goes away once the page has read that you lost the right to decide on its rows.** The page reads your role when it loads and after some actions in Family and Settings. Until now the result stayed until the next sign-in.
