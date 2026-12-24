set -uo pipefail; export OH_CALLS=1; export CARGO_TERM_COLOR=never; new=$PWD
git -c protocol.version=2 fetch -q --depth 1 origin tag v1.0.6; git -c protocol.version=2 fetch -q --depth 1 origin 806fec7f619e9592c2cac6bd9cc3bbe03afc62fc
git worktree add -q /tmp/old v1.0.6; git worktree add -q /tmp/main 806fec7f619e9592c2cac6bd9cc3bbe03afc62fc
for d in /tmp/old /tmp/main; do git -C $d log -1 --format='TREE %H'; cp fb_old.rs $d/server/crates/ownhealth-api/tests/zz_kinds.rs; mkdir -p $d/server/static; done
sed -i '/recheck_stored_flags/d' /tmp/old/server/crates/ownhealth-api/tests/zz_kinds.rs
cp fb_new.rs server/crates/ownhealth-api/tests/zz_kinds.rs; mkdir -p /tmp/oh-keep
run(){ find $2/server/crates $2/migrations -type f -exec touch {} +; (cd $2/server && OH_STAGE=$1 CARGO_TARGET_DIR=$new/server/target cargo test --locked -p ownhealth-api --test zz_kinds -- --nocapture) > /tmp/$1.log 2>&1; rc=$?
  echo "=== $1 rc=$rc"; grep -E "^(WAITS|EARLY|STATUS|STORED|ROW|EXPORT|AGAIN|CONTROL|ANSWER|TEXT|NOW|test |Error|error|thread)|-->|panicked|test result" /tmp/$1.log | cut -c1-1500; [ $rc = 0 ] || { tail -40 /tmp/$1.log; exit 1; }; }
run old /tmp/old; run main /tmp/main; run new $new
cat > /tmp/ex.py <<'Q'
import json,glob,collections
for f in sorted(glob.glob('/tmp/oh-keep/export* none')):
    for s in ('same variant','own variant'):
        g=f[:-4]+s; a,b=(collections.Counter(open(x).read().split('\n')) for x in (f,g))
        out=[]
        for side,d in (('alone',a-b),('hidden',b-a)):
            for l in d.elements():
                name,_,row=l.partition(' ')
                try: r=json.loads(row)
                except ValueError: r={}
                brief={k:r.get(k) for k in ('gene','kind','release_to','carrier','sensitive','variation_id','ref_id') if r.get(k) not in (None,False)}
                out.append(f'{side} {name.split("/")[-1]} {json.dumps(brief) if len(brief)>1 else row[:500]}')
        print('EXPORT'+('SAME' if not out else 'DIFF'),g.split('/')[-1],len(out))
        for o in out[:60]: print('   ',o)
        idx=lambda d:{(r.get('variation_id'),r.get('kind'),r.get('release_to')):r for r in (json.loads(l.partition(' ')[2]) for l in d.elements())}
        A,B=idx(a-b),idx(b-a)
        for key in sorted(A.keys()&B.keys(),key=str):
            x,y=A[key],B[key]
            print('FIELDS',g.split('/')[-1],key[0],key[1],{k:(x.get(k),y.get(k)) for k in x.keys()|y.keys() if x.get(k)!=y.get(k)})
Q
python3 /tmp/ex.py
cp pairs.py /tmp/pairs.py; cat /tmp/main.log /tmp/new.log > /tmp/both.log
python3 /tmp/pairs.py /tmp/old.log /tmp/both.log; rc=$?
bash altered.sh || rc=1
exit $rc
