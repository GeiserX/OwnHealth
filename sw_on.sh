set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
sed -i "s/WITHOUT_CALLS_GOES_ON: bool = false/WITHOUT_CALLS_GOES_ON: bool = true/" crates/ownhealth-genome/src/clinvar_older.rs; git diff --stat | tail -1
for x in "-p ownhealth-genome --test clinvar_older --test clinvar_fetch" "-p ownhealth-api --test genome_minor_rule" "-p ownhealth --test clinvar_upgrade" "-p ownhealth-ops --test backup_minor_rule"; do echo "=== $x"
cargo test --locked --no-fail-fast $x > /tmp/a.log 2>&1; grep -E "^test .*FAILED|^error|test result" /tmp/a.log; grep -E "panicked|left:|right:" -A1 /tmp/a.log | cut -c1-500; done; grep -q "test result" /tmp/a.log
