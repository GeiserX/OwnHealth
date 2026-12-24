cargo clippy --workspace --all-targets --locked -- -D warnings; rc=$?; echo "=== RESULT rc=$rc"; exit $rc
