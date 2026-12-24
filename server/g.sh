set -uo pipefail; . ./lib.sh
T1=a_change_that_an_older_app_did_not_tell_is_told_once
gred "never told is off" $CLN $T1 "$(at $CT $T1 'short(&told[..1]), "{read:?}"')" 'if !self.rebuild || group.iter().any(|s| s.kept_back()) {' 'if !self.rebuild || !group.is_empty() {'
T2=a_record_with_two_rows_reads_the_same_in_every_order
for v in false true; do T=$T2; [ $v = true ] && T=${T2}_with_a_calls_file
gred "the first row counts, calls $v" $CLN $T "World { vcf: $v" 'let first = fits.min_by_key(|(t, c)| (*t, class(c), -c.stars, c.place(), c.significance.clone()));' 'let _ = class; let first = fits.min_by_key(|(t, _)| *t);'
gred "a hidden row counts, calls $v" $CLN $T "World { vcf: $v" '            if shown().next().is_none() || !self.shown_brings(&place) {
                return None;' '            if shown().next().is_none() || !self.shown_brings(&place) {
                return Some(2);'
done
exit $rc
