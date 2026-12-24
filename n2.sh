set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; . ../lib.sh; set +e
T=an_older_line_gets_its_place_from_the_release_that_brought_it
one $CLN '.map_or_else(Vec::new, |older| shown_places(&apart, older, calls));' '.map_or_else(Vec::new, |older| shown_places(&apart, &older[..0], calls));'
red "the place of the newest release only" $T "the older line, " -p ownhealth-genome --test clinvar_older -- $T --exact
cargo test --locked --no-fail-fast -p ownhealth-genome --test clinvar > /tmp/a.log 2>&1 || rc=1; grep -E "^test .*FAILED|panicked|left:|right:|^error|^Error|test result" -A2 /tmp/a.log | cut -c1-600; exit $rc
