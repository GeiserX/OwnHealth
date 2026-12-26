### Fixed

- **A genome finding now shows what the file says about it, not only its label.** A finding can be labelled as a pathogenic variant while the file itself calls it uncertain. The Genome screen, on a computer and on a phone, now shows the file's own summary and its reason for the confidence beside each finding. Agents get both in the default answer of `get_genome_findings` too, marked as text from the file, so a page of that answer holds fewer findings. An agent in `minimal` mode gets neither text.
