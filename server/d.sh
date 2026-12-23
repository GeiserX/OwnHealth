set -euo pipefail
G=crates/ownhealth-genome/src/findings.rs; D=crates/ownhealth-rules/src/drugs.rs; H=crates/ownhealth-api/src/routes/drug_check.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
cargo clippy -p ownhealth-genome -p ownhealth-rules -p ownhealth-api --all-targets --locked -- -D warnings || rc=1
A="-p ownhealth-api --test drug_check_hla"
t $A || rc=1
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; git checkout -q -- "$G" "$D" "$H"; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
S=a_text_from_another_file_names_that_file; U=a_newer_file_without_a_usable_text_hides_no_older_text; N=a_newer_file_without_an_entry_for_the_drug_hides_no_older_text
one $G '            return 0;
        }
        quotable(g) *' '            return 2 * quotable(g);
        }
        quotable(g) *'
red "588 a text for another drug" "$N" $A
echo "=== RESULT rc=$rc"; exit $rc
