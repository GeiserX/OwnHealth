### Fixed

- **Genome: a file that names an open reading frame gene such as C9orf72 imports (#540).** HGNC writes these symbols with a lowercase `orf`, and the import refused the whole file because of it. Symbols such as `C19orf12` and `C9orf72-AS1` are now accepted. The rules for sensitive genes and for minors apply to them as to any other gene, and a search finds them in any letter case. Any other lowercase text is still refused, with the whole file. The couple view now shows these symbols as HGNC writes them.
