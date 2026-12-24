set -uo pipefail; cd server
cargo test --locked -p ownhealth-genome --test snap -- sets_ --nocapture > /tmp/o.txt 2>&1; rc=$?
grep -E "^SET|^EMPTY|^test |panicked|^error|-->|^Error" /tmp/o.txt; [ $rc = 0 ] || tail -40 /tmp/o.txt; exit $rc
