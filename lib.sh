set -euo pipefail
X=crates; AUD=$X/ownhealth-core/src/audit.rs; PRO=$X/ownhealth-mcp/src/tools/profiles.rs; CLN=$X/ownhealth-genome/src/clinvar.rs; REV=$X/ownhealth-api/src/routes/review.rs
FIN=$X/ownhealth-genome/src/findings.rs; PGX=$X/ownhealth-genome/src/pgx_result.rs; ENG=$X/ownhealth-rules/src/engine.rs; EXP=$X/ownhealth-ops/src/export/withheld.rs; SHO=$X/ownhealth-mcp/src/review_shown.rs; DRU=$X/ownhealth-rules/src/drugs.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
green(){ echo "=== GREEN $*"; t "$@" || { echo "=== NOT GREEN"; exit 1; }; }
# red "<what>" "<test>" "<text of its own assertion>" <cargo args>
red(){ what=$1; w=$2; say=$3; shift 3; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; grep -E '^test |panicked|assertion|left:|right:|^error|test result|after release' /tmp/red.log | cut -c1-400; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }
  grep -qF -- "$say" /tmp/red.log || { echo "NOT ITS ASSERTION $say"; rc=1; }; git checkout -q -- crates; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
CT=$X/ownhealth-genome/tests/clinvar.rs; OT=$X/ownhealth-ops/tests/backup_minor_rule.rs
# at <file> <test fn> <text in the assertion>: where a failure of that assertion is reported
at(){ python3 - "$@" <<'Q'
import sys
p,f,a=sys.argv[1:]; l=open(p).read().split('\n'); i=next(n for n,x in enumerate(l) if f'fn {f}(' in x)
e=next(n for n in range(i,len(l)) if l[n]=='}'); h=[n for n in range(i,e) if a in l[n]]; assert len(h)==1,(a,h)
n=h[0]
while 'assert' not in l[n]: n-=1
print(f"{p.split('/')[-1]}:{n+1}:")
Q
}
# change <what> <file> <test> <text> <old> <new>
gred(){ one "$2" "$5" "$6"; red "$1" "$3" "$4" -p ownhealth-genome --test clinvar -- "$3" --exact; }
