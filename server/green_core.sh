set -euo pipefail
rc=0
cargo test --locked --no-fail-fast -p ownhealth-genome -p ownhealth-rules || rc=1
cargo test --locked --no-fail-fast -p ownhealth-mcp --test drug_check_hla || rc=1
cargo test -p ownhealth --test wording_all --locked || rc=1
exit $rc
