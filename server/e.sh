set -uo pipefail
F=crates/ownhealth-api/tests/drug_check_hla.rs; cp $F /tmp/orig.rs
run(){ echo "=== PROBE $1"; cargo test --locked --no-fail-fast -p ownhealth-api --test drug_check_hla $2 2>&1; echo "=== PROBE $1 rc=$?"; }
only(){ python3 - "$1" <<'Q'
import re,sys
F='crates/ownhealth-api/tests/drug_check_hla.rs'; s=open('/tmp/orig.rs').read()
i=s.index('async fn a_text_stays_with_the_result_of_its_own_file'); t=s[i:]
drop={'codeine':r'\(\s*"phenytoin",\s*cyp\("alt"\),\s*\[1\.0, 1\.5\]\s*,?\s*\)','phenytoin':r'\(\s*"codeine",\s*cyp2d6\(\),\s*\[1\.0, 0\.5\]\s*,?\s*\),'}[sys.argv[1]]
t,n=re.subn(drop,'',t,count=1); assert n==1
open(F,'w').write(s[:i]+t)
Q
}
only codeine; run codeine a_text_stays_with_the_result_of_its_own_file
only phenytoin; run phenytoin a_text_stays_with_the_result_of_its_own_file
cp /tmp/orig.rs $F; run "all tests of the file" ""
echo "=== RESULT done"
