. ./lib.sh
cargo clippy --locked --workspace --all-targets -- -D warnings
green -p ownhealth-rules
green -p ownhealth-mcp
green -p ownhealth-api --test drug_check_hla
echo "=== RESULT rc=$rc"
