set -euo pipefail
G=crates/ownhealth-genome/src/findings.rs; H=crates/ownhealth-api/src/routes/genome.rs; V=crates/ownhealth-mcp/src/envelope.rs; T=crates/ownhealth-mcp/src/tools/genome.rs; Z=crates/ownhealth-mcp/src/redact.rs; B=crates/ownhealth-api/src/routes/genome/pgx.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
t -p ownhealth-api --test drug_check_hla --test drug_check_pgx_conflict --test genome --test genome_grid --test genome_site_flag --test genome_minor_rule || rc=1
t -p ownhealth-genome --lib --test findings --test withdrawal || rc=1
t -p ownhealth-mcp --lib || rc=1
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; git checkout -q -- $G $H $V $T $Z $B; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
A="-p ownhealth-api --test drug_check_hla"; S=the_list_names_the_source_of_the_guidance; W=the_list_names_no_guidance_source_without_guidance; I=the_list_never_names_a_hidden_source
one $G '"guidance_src": row.guidance_src,' '"guidance_src": row.src_id,'
red "589 the source of the result instead" "$S $W" $A
one $H 'srcs.push(src.to_string());' 'let _ = src;'
red "589 HTTP audit" "$S" $A
one $V '"corroborating_sources", "guidance_src"];' '"corroborating_sources", "corroborating_sources"];'
red "589 agent audit" "$S" $A
one $T '    "guidance_src",
];' '    "src",
];'
red "589 short view of the agent" "$S" $A
one $G 'if !visible(g)' 'if (!visible(g) && false)'
red "589 a hidden file lends" "$I $W" $A
one $Z 'out.insert(k.clone(), go(v, Some(k), lens));' 'out.insert(k.clone(), if k == "guidance_src" { v.clone() } else { go(v, Some(k), lens) });'
red "589 redaction" "redact::tests::the_source_of_a_guidance_text_is_redacted_as_src_is" -p ownhealth-mcp --lib
one $B '[&f["src"], &f["guidance_src"]]' '[&f["src"]]'
red "589 gene boxes" "the_gene_boxes_name_the_source_of_the_guidance" $A
echo "=== RESULT rc=$rc"; exit $rc
