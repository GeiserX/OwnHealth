### Fixed

- **ClinVar: a change to a child's finding that shows is judged from that finding alone (#576).** When a second finding on the same variant is kept back for a minor, it could stop the alert of the one that shows. Now it neither stops an alert nor adds one. Comparisons that already ran are not repeated. A change that a hidden, withdrawn finding missed is told after the person comes of age.
