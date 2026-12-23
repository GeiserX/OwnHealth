set -euo pipefail
G=crates/ownhealth-genome/src/findings.rs; U=crates/ownhealth-rules/src/drugs.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
echo "=== 1. green"
cargo clippy --workspace --all-targets --locked -- -D warnings || rc=1
t -p ownhealth-genome || rc=1
t -p ownhealth-rules || rc=1
t -p ownhealth-api --test drug_check_hla --test genome --test genome_export_flag --test genome_site_flag --test genome_grid || rc=1
t -p ownhealth-mcp --test drug_check_hla || rc=1
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; git checkout -q -- $G $U; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
FT="-p ownhealth-genome --test findings"; AT="-p ownhealth-api --test drug_check_hla"
one $G 'own && crate::hla_positive_by_phenotype(' 'false && crate::hla_positive_by_phenotype('
red "1 own text of a row named by its phenotype" "a_phenotype_that_names_one_marker_keeps_its_own_guidance" $FT
one $G 'own && crate::hla_positive_by_phenotype(' 'crate::hla_positive_by_phenotype('
red "1 control, borrows from another row" "a_marker_named_only_by_the_phenotype_borrows_and_lends_nothing" $FT
one $G 'guidance_row(r, &hits,' 'guidance_row(r, &[r],'
red "2 newest text" "the_newest_matching_text_is_quoted_whichever_file_answers" $AT
one $G '    rows.retain(eligible);' ''
red "2 control, a hidden row lends" "the_newest_matching_text_is_quoted_whichever_file_answers" $AT
one $U 'ownhealth_genome::hla_label_fits(marker, positive, Some(p))' '{ let _ = (marker, positive); norm_value(gene, Some(p)) == norm_value(gene, phenotype) }'
red "3 bare result" "a_bare_result_in_the_files_text_counts_for_its_own_marker" $AT
one $U 'ownhealth_genome::hla_label_fits(marker, positive, Some(p))' 'ownhealth_genome::hla_label_fits(marker, positive, None)'
red "3 control, any label fits" "a_bare_result_in_the_files_text_counts_for_its_own_marker" $AT
echo "=== RESULT rc=$rc"; exit $rc
