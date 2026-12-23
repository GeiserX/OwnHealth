. ./lib.sh
R="-p ownhealth-genome --test clinvar"; N=a_change_during_the_withdrawal_of_a_finding_kept_back_is_told_once_the_person_is_of_age
green $R
one $CLN '} else if shown_by_allele_only && baseline.site.is_none() && !next_frozen.contains_key(vid) {' '} else if false {'
red "4 the baseline is lost" $N 'downgraded_from_plp' $R a_change_during
one $CLN '!(minor && b.kept_back)' '!(minor && b.kept_back && false)'
red "4 the kept baseline shows" $N 'after release' $R a_change_during
one $CLN '} else if minor && !own_baseline(&baseline) && !spent.contains(vid) {' '} else if false {'
red "4 the kept baseline is lost when the record returns" $N 'returned: ' $R a_change_during
one $CLN 'omitted.insert(c.variation_id);' ''
red "4 a record of the other finding takes the baseline" a_record_at_the_variant_of_a_finding_kept_back_leaves_the_other_baseline 'the other record, early' $R a_record_at_the_variant
K=the_current_class_of_a_finding_that_shows_never_comes_from_one_kept_back
one $CLN 'newest_first.filter(|r| !gate.minor || of_a_shown_finding(r, &cited))' 'newest_first.filter(|r| true || of_a_shown_finding(r, &cited))'
red "7 the value of another variant" $K 'now, other site' $R the_current_class
one $CLN 'carried.sort_by_key(|c| !own_alleles(c.key, &trim_alleles(&c.reference, &c.alt)));' 'carried.sort_by_key(|_| false);'
red "7 the other record comes first" $K 'now, both sites' $R the_current_class
one $CLN '(!r.facts_only' '(true'
red "7 the value of a file with only hidden findings" the_current_class_comes_from_the_newest_file_whose_finding_shows 'second file at' $R the_current_class
echo "=== RESULT rc=$rc"; exit $rc
