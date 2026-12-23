. ./lib.sh
lab(){ (cd ../ui && node --experimental-strip-types --test tests/genome.test.ts); }
echo "=== GREEN labels"; lab
for f in ca:'cap resultat mostrat':'sense resultat per mostrar' dict:'ningún resultado mostrado':'sin resultado que mostrar'; do IFS=: read -r file new old <<< "$f"
  one ../ui/src/lib/i18n/$file.ts "gen_grid_not_shown: \"$new\"" "gen_grid_not_shown: \"$old\""
  n=0; lab > /tmp/lab.log 2>&1 || n=$?; echo "=== RED 3 label $file rc=$n"; [ "$n" = 1 ] || rc=1; grep -E 'not ok|expected|actual' /tmp/lab.log; grep -q "$old" /tmp/lab.log || { echo NOT ITS ASSERTION; rc=1; }; git checkout -q -- ../ui; done
D="-p ownhealth-api --test drug_check_pgx_conflict"; S=another_spelling_of_the_phenotype_is_no_disagreement
F="-p ownhealth-genome --test findings"; T=another_spelling_of_the_phenotype_brings_the_newer_text
green -p ownhealth-genome --lib
green $F
green $D
one $PGX 'phenotype.replace("metaboliser", "metabolizer")' 'phenotype.to_string()'
red "6 two spellings, the results" $S 'assertion' $D another_spelling
one $PGX '(!v.is_empty()).then(|| phenotype_word(v))' '(!v.is_empty()).then(|| v.to_string())'
red "6 two spellings, the disagreement" $S 'assertion' $D another_spelling
one $FIN 'let word = |r: &FindingRow| phenotype_word(&r.phenotype.as_deref().unwrap_or_default().to_lowercase());' 'let word = |r: &FindingRow| r.phenotype.as_deref().unwrap_or_default().to_lowercase();'
red "6 two spellings, the text of the list" $T 'tests/findings.rs:1046:' $F another_spelling
one $ENG 'ownhealth_genome::pgx_result::phenotype_word(&casefold(s.unwrap_or_default().trim()))' 'casefold(s.unwrap_or_default().trim())'
red "6 two spellings, the CPIC text" $S 'assertion' $D another_spelling
one $DRU '(of("population"), ownhealth_genome::pgx_result::phenotype_word(&words))' '(of("population"), words)'
red "6 two spellings, the CPIC texts compared" drugs::tests::one_text_in_two_spellings_is_one_text 'one text' -p ownhealth-rules --lib one_text
echo "=== RESULT rc=$rc"; exit $rc
