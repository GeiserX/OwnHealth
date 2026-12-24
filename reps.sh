set -uo pipefail; export CARGO_TERM_COLOR=never; new=$PWD; rc=0; s=$2; d=$new; A=$OWNHEALTH_TEST_ADMIN_URL
[ $s = here ] || { git fetch -q --depth 1 origin $s && git worktree add -q /tmp/$s $s || exit 1; d=/tmp/$s; }
mkdir -p $d/server/static; cp reps.rs $d/server/crates/ownhealth-api/tests/zz_reps.rs; find $d/server/crates $d/migrations -type f -exec touch {} +; git -C $d log -1 --format='TREE %H'
(cd $d/server && CARGO_TARGET_DIR=$new/server/target cargo test --locked -p ownhealth-api --test zz_reps --no-run) > /tmp/b.log 2>&1 || { grep -E '^error' -A8 /tmp/b.log | head -60; exit 1; }
b=$new/server/$(grep -o "target/debug/deps/zz_reps-[0-9a-f]*" /tmp/b.log | tail -1)
sys(){ psql "$A" -qXc "alter system set $1" -c "select pg_reload_conf()" > /dev/null; sleep 1; }
run(){ (cd $d/server/crates/ownhealth-api && OH_WHAT=$1 OH_JIT=$2 OH_CASES=$3 timeout $4 $b every_repeat --nocapture --test-threads=1) > /tmp/r.log 2>&1; r=$?; grep -E "^(REP|Error|test )|panicked|test .*REP" -A1 /tmp/r.log | grep -v '^--$' | cut -c1-330; echo "=== $1 jit $2 $3 rc=$r"; [ $r = 0 ] || rc=1; }
psql "$A" -XAtc "select name, setting from pg_settings where name in ('jit','jit_above_cost','autovacuum','autovacuum_naptime','autovacuum_analyze_threshold','autovacuum_analyze_scale_factor','server_version')"
for j in on off; do sys "jit = $j"; run $1 $j never,analysed $3; done
sys "jit = on"; run $1 on auto $4
# the plans, with their estimate and the time of the compiler
sys "session_preload_libraries = 'auto_explain'"; sys "auto_explain.log_min_duration = '150ms'"; sys "auto_explain.log_analyze = on"; sys "auto_explain.log_timing = off"
from=$(date -u +%Y-%m-%dT%H:%M:%SZ); run $1-plans on never,analysed $3
docker logs --since $from $(docker ps -q --filter ancestor=postgres:17.11 | head -1) > /tmp/pg.log 2>&1
python3 - <<'P'
import re,collections
seen=collections.Counter(); cur=None
for l in open('/tmp/pg.log',errors='replace'):
    m=re.search(r'duration: ([\d.]+) ms\s+plan:',l)
    if m: cur=[m[1],None,None,[],False]; continue
    if cur is None: continue
    if 'Query Text:' in l: cur[1]=l.split('Query Text:')[1].strip()[:90]
    elif cur[2] is None and 'cost=' in l: cur[2]=l.strip()[:120]
    elif 'JIT:' in l: cur[4]=True
    elif cur[4] and ('Functions:' in l or 'Timing:' in l or 'Options:' in l):
        cur[3].append(l.strip()[:200])
    if re.match(r'\s*\d{4}-\d\d-\d\d .*LOG:',l) and cur[2]:
        cur=None; continue
    if cur and cur[2] and (cur[3] and 'Timing' in cur[3][-1]):
        k=cur[1]; seen[k]+=1
        if seen[k]<=14: print('PLAN',cur)
        cur=None
P
echo "slow statements without the compiler: $(grep -c 'plan:' /tmp/pg.log) plans, $(grep -c 'JIT:' /tmp/pg.log) with it"; grep -A3 'plan:' /tmp/pg.log | grep -E 'duration|cost=' | cut -c1-170 | sort | uniq -c | sort -rn | head -20
exit $rc
