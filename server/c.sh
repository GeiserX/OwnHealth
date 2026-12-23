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
one $D 'text_src.as_deref()' 'text_src.as_deref().filter(|_| false)'
red "587 text without its source" "$S" $A
one $G 'r.guidance_src = Some(group[*si].src_id.clone());' 'r.guidance_src = None;'
red "587 merged findings" "$S" $A
one $G 'source.guidance_src.as_ref().unwrap_or(&source.src_id)' 'source.guidance_src.as_ref().unwrap_or(&r.src_id)'
red "587 HLA rows" "$S" $A
one $H '.chain(quoted)' '.chain(quoted.take(0))'
red "587 HTTP audit" "$S" $A
one $G 'if !visible(g)' 'if (!visible(g) && false)'
red "587 a hidden file lends" "a_hidden_file_lends_no_text_and_is_not_named" $A
one $G '(guidance_rank(g, &rank_entry), g.cpic_version()' '(guidance_rank(g, &rank_entry).min(0), g.cpic_version()'
red "588 merged findings, version first" "$U $N" $A
one $G '                quotes(o),
' '                0,
'
one $G '&& quotes(o) > 0)' '&& o.fact.0["drug_guidance"].as_array().is_some_and(|g| !g.is_empty()))'
red "588 HLA rows, version first" "$U $N" $A
one $G 'g.get("recommendation").map(|r| r.get("text").unwrap_or(r)))' 'g.get("recommendation"))'
red "588 the object form" "$U" $A
one $G '{ 2 } else { 1 }' '{ 1 } else { 1 }'
red "588 a text of another guideline" "$U" $A
one $G '            return 0;
        }
        quotable(g) *' '            return quotable(g);
        }
        quotable(g) *'
red "588 a text for another drug" "$N" $A
one $D 'if text.trim().is_empty() {' 'if text.len() > 9000 {'
red "588 control, a blank text is quoted" "no_usable_text_in_any_file_is_said_to_be_missing" $A
echo "=== RESULT rc=$rc"; exit $rc
