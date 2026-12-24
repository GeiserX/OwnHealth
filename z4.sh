set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
cargo test --locked -p ownhealth-api --test inbox_older > /tmp/a.log 2>&1; a=$?; grep -E "^test |panicked|left:|right:|^error|^Error|test result" -A3 /tmp/a.log | cut -c1-500; exit $a
