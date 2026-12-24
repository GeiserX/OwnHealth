set -uo pipefail; export CARGO_TERM_COLOR=never
cp older_go.rs server/crates/ownhealth-genome/src/clinvar_older.rs; cat late.rs >> server/crates/ownhealth-genome/tests/clinvar_older.rs
(cd server && cargo test --locked -p ownhealth-genome --test clinvar_older late_finding -- --exact --nocapture) > /tmp/t.log 2>&1; r=$?; echo "=== late finding rc=$r"; grep -E "^LATE|^error|panicked|left:|right:|test result" -A3 /tmp/t.log | cut -c1-900; exit $r
