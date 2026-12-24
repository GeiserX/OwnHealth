#!/usr/bin/env bash
set -euo pipefail
cd "$GITHUB_WORKSPACE"
cp .proof/.github/red/time610.rs server/crates/ownhealth-mcp/tests/time610.rs
new=$(git rev-parse HEAD); old=7b6e5966d0a0022bdcd6adf17d98eccfa5f7e114
for tree in "$old" "$new"; do
  git checkout -q "$tree" -- server/crates/ownhealth-mcp/src server/crates/ownhealth-core/src server/crates/ownhealth-rules/src server/crates/ownhealth-mcp/tests/common
  (cd server && cargo test --locked -p ownhealth-mcp --test time610 --no-run)
  cp "$(ls -t server/target/debug/deps/time610-* | grep -v '\.d$' | head -1)" "/tmp/time-$tree"
done
for i in 1 2 3; do for tree in "$old" "$new"; do
  [ "$tree" = "$old" ] && echo "== before" || echo "== after"
  (cd server/crates/ownhealth-mcp && "/tmp/time-$tree" --nocapture | grep '^TIME')
done; done
