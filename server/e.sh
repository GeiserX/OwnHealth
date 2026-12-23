set -euo pipefail
S=crates/ownhealth-rules/src/summary.rs; P=crates/ownhealth-ops/src/summary_pdf.rs; G=crates/ownhealth-genome/src/findings.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
t -p ownhealth-rules --lib || rc=1
t -p ownhealth-api --test summary --test ips_export || rc=1
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; git checkout -q -- $S $P $G; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
U=tests::a_genome_row_cites_the_source_of_the_drugs_it_prints; I=a_genome_row_names_the_source_of_its_drug_names
unit(){ red "$1" "summary::$U" -p ownhealth-rules --lib summary::; }
sheet(){ red "$1" "$I" -p ownhealth-api --test summary genome_row; }
one $S 'src_list(&json!([f.get("src"), guidance_src]))' 'src_list(&json!([f.get("src"), guidance_src.filter(|_| false)]))'
cp $S /tmp/s1; unit "591 only the source of the result, row"; cp /tmp/s1 $S; sheet "591 only the source of the result, sheet"
one $S 'src_list(&json!([f.get("src"), guidance_src]))' 'json!([f.get("src"), guidance_src])'
cp $S /tmp/s1; unit "591 one file named twice, row"; cp /tmp/s1 $S; sheet "591 one file named twice, sheet"
one $S 'f.get("guidance_src").filter(|_| !drugs.is_empty())' 'f.get("guidance_src")'
unit "591 a row without drug names"
one $G 'if !visible(g)' 'if (!visible(g) && false)'
sheet "591 a hidden file"
one $P 'self.cite(&srcs(g)),' 'self.cite(&srcs(g)[..1]),'
sheet "591 the printed sheet names the first source only"
echo "=== RESULT rc=$rc"; exit $rc
