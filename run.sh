# run.sh <tests...>: the last release first, then main going on by itself, then this version after the last release
set -uo pipefail; export CARGO_TERM_COLOR=never; new=$PWD; rc=0; mkdir -p /tmp/oh-keep
t(){ d=$1; n=$2; shift 2; mkdir -p $d/server/static; { cat $new/zz_real.rs; case $n in new*) echo 'fn hidden(minor: bool) -> String { ownhealth_genome::clinvar::other_reader_sql("e", minor) }';; *) echo 'fn hidden(minor: bool) -> String { if minor { "e.sensitive or e.adult_onset or e.carrier".into() } else { "false".into() } }';; esac; } > $d/server/crates/ownhealth-genome/tests/zz_real.rs
 find $d/server/crates $d/migrations -type f -exec touch {} +
 (cd $d/server && if [ $n = new ] || [ $n = new_empty ]; then export OH_NEW=1; fi; CARGO_TARGET_DIR=$new/server/target cargo test --release --locked -p ownhealth-genome --test zz_real -- --nocapture --test-threads=2 "$@") > /tmp/t.log 2>&1; r=$?; echo "=== $n rc=$r"; grep -E "^(STORED|RUN|TOLD|TIME|error|Error)|-->|panicked|test result" -A1 /tmp/t.log | sed "s/^/$n: /" | cut -c1-400; [ $r = 0 ] || rc=1; }
for x in "703c866f last" "806fec7f619e9592c2cac6bd9cc3bbe03afc62fc main"; do set -- $x "$@"; ref=$1; n=$2; shift 2; [ $n = last ] && ref=v1.0.6; git -c protocol.version=2 fetch -q --depth 1 origin $ref; git worktree add -q /tmp/$n FETCH_HEAD; git -C /tmp/$n log -1 --format="TREE $n %H"; t /tmp/$n $n "$@"; done
t $new new "$@"
if [ "${EMPTY:-}" = 1 ]; then python3 - <<'Q'
p='server/crates/ownhealth-genome/src/clinvar_older.rs'; s=open(p).read(); a='Ok(!stored.is_empty() && stored.len()'; assert s.count(a)==1; open(p,'w').write(s.replace(a,'Ok(stored.len()'))
Q
t $new new_empty "$@"; fi
exit $rc
