. ./lib.sh
cargo clippy --locked --workspace --all-targets -- -D warnings
green -p ownhealth-genome
echo "=== RESULT rc=$rc"
