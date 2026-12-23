. ./lib.sh
cargo clippy --locked --workspace --all-targets -- -D warnings
green -p ownhealth-rules
green -p ownhealth-mcp
green -p ownhealth-api --test drug_check_hla
green -p ownhealth-api --test review
green -p ownhealth-ops --test export_sensitive
echo "=== RESULT rc=$rc"
