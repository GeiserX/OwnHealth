set -uo pipefail; cd server; export CARGO_TERM_COLOR=never
sed -i "s/WITHOUT_CALLS_GOES_ON: bool = false/WITHOUT_CALLS_GOES_ON: bool = true/" crates/ownhealth-genome/src/clinvar_older.rs
for v in w0 fast next; do cp ../w_$v.rs crates/ownhealth-genome/src/withdrawal.rs; touch crates/ownhealth-genome/src/withdrawal.rs
  cargo test --locked -p ownhealth-genome --test clinvar --no-run > /tmp/b.log 2>&1 || { tail -30 /tmp/b.log; exit 1; }
  b=$(grep -o "target/debug/deps/clinvar-[0-9a-f]*" /tmp/b.log | tail -1)
  (cd crates/ownhealth-genome && RUSTC_BOOTSTRAP=1 ../../$b -Zunstable-options --report-time) > /tmp/t.log 2>&1; echo "=== $v rc=$?"
  sed "s/^/T $v /" /tmp/t.log | grep -E "^T [a-z0-9]+ test " | sort; done
