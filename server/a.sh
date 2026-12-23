cargo clippy --workspace --all-targets --locked -- -D warnings; rc=$?; cargo fmt --version; echo "=== RESULT rc=$rc"; exit $rc
