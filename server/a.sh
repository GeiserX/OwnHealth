set -euo pipefail
G=crates/ownhealth-genome/src/findings.rs; rc=0
t(){ cargo test --locked --no-fail-fast "$@"; }
mv crates/ownhealth-ops/tests/old_backup.rs /tmp/keep_old_backup.rs # scratch file, not under clippy
echo "=== 1. green"
cargo clippy --workspace --all-targets --locked -- -D warnings || rc=1
t -p ownhealth-genome || rc=1
t -p ownhealth-rules || rc=1
t -p ownhealth-api --test drug_check_pgx_conflict --test drug_check_hla --test genome --test genome_site_flag --test genome_events --test genome_minor_rule --test genome_export_flag --test genome_grid || rc=1
t -p ownhealth-mcp --test drug_check_hla --test genome_site_flag || rc=1
t -p ownhealth-ops --test backup --test backup_minor_rule --test upgrade_fixtures --test upgrade_ranges --test export_sensitive || rc=1
echo "=== GREEN rc=$rc"; [ "$rc" = 0 ] || exit 1
red(){ what=$1; want=$2; shift 2; n=0; t "$@" > /tmp/red.log 2>&1 || n=$?; cat /tmp/red.log; echo "=== RED $what rc=$n"
  [ "$n" = 101 ] || rc=1; for w in $want; do grep -q "^test $w \.\.\. FAILED" /tmp/red.log || { echo "NOT RED $w"; rc=1; }; done; }
one(){ python3 - "$@" <<'Q'
import sys
p,a,b=sys.argv[1:]; s=open(p).read(); assert s.count(a)==1,(s.count(a),a); open(p,'w').write(s.replace(a,b))
Q
git diff --stat; }
one $G 'taking_part(stored, ids, gate).into_iter().partition(is_hla)' 'stored.into_iter().partition(is_hla)'
red "drug check, child's hidden winner" "a_childs_withheld_result_changes_nothing" -p ownhealth-api --test drug_check_pgx_conflict
git checkout -q -- $G
one $G 'dedupe_with(taking_part(stored, &ids, gate), may_quote, quotable)' 'dedupe_with(stored, may_quote, quotable).into_iter().filter(|r| ids.contains(&r.dataset_id)).collect()'
red "list, child's hidden winner" "a_hidden_copy_of_a_child_s_finding_changes_nothing a_past_date_keeps_the_finding_of_the_file_that_is_left" -p ownhealth-genome --test findings
git checkout -q -- $G
one $G 'let mut rows = dedupe_with(stored, may_quote, quotable);' 'let mut rows = dedupe_with(taking_part(stored, &ids, gate), may_quote, quotable);'
red "backup without the old order" "a_newer_hidden_copy_keeps_the_backup_verifying_and_stays_hidden" -p ownhealth-ops --test backup_minor_rule
git checkout -q -- $G
echo "=== OLD BACKUPS"
mv /tmp/keep_old_backup.rs crates/ownhealth-ops/tests/old_backup.rs; cp old.sh /tmp/old.sh; bash /tmp/old.sh || rc=1
echo "=== RESULT rc=$rc"; exit $rc
