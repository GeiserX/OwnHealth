set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
cargo test --locked --no-fail-fast -p ownhealth-genome --test clinvar -- an_older_line > /tmp/a.log 2>&1; a=$?
cargo test --locked --no-fail-fast -p ownhealth-api --test genome_minor_rule -- a_line_without_a_place > /tmp/b.log 2>&1; b=$?
grep -E "^test |panicked|left:|right:|^error|^Error|-->|test result" -A3 /tmp/a.log /tmp/b.log | cut -c1-6000; exit $((a+b))
