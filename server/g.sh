. ./lib.sh
R="-p ownhealth-genome --test clinvar the_baselines_of"; W=the_baselines_of_a_finding_that_shows_and_of_one_kept_back_stay_apart
green $R
one $CLN '.filter(|_| own)' '.filter(|_| true)'
red "4 the baseline of one at the place of the other" $W 'no baseline for the other, the guardian' $R
one $CLN '} else if minor && !own_baseline(&baseline) && !spent.contains(vid) {' '} else if minor && baseline.kept_back {'
red "4 the hidden baseline is lost" $W 'kept until of age, of age' $R
one $CLN ' && !spent.contains(vid)' ''
red "4 the hidden change is told twice" $W 'used up by its own change, of age' $R
one $CLN 'own_baseline(&b) || !own_baseline(&baseline);' 'own_baseline(&b);'
red "4 a newer hidden baseline replaces the older" $W 'the older one stays, of age' $R
one $CLN 'own_baseline(&b) || !own_baseline(&baseline);' '!b.kept_back;'
red "4 the hidden baseline stands before the one that shows" $W 'gives way to the other, the guardian' $R
echo "=== RESULT rc=$rc"; exit $rc
