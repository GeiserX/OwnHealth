set -uo pipefail; . ./lib.sh
T3=without_a_calls_file_only_a_variant_that_shows_brings_a_change
gred "a hidden variant brings the record" $CLN $T3 "$(at $CT $T3 'assert_eq!(with, alone')" 'self.vcf || here.peek().is_none() ||' 'self.vcf || !self.sites.is_empty() || here.peek().is_none() ||'
gred "a hidden row counts" $CLN $T3 "$(at $CT $T3 'assert_eq!(with, alone')" '            if shown().next().is_none() || !self.shown_brings(&place) {
                return None;' '            if shown().next().is_none() || !self.shown_brings(&place) {
                return Some(2);'
T4=an_upgrade_loses_no_alert_of_a_gene_that_alerts_on_any_change
gred "the waiting class of all is lost in an upgrade" $CLN $T4 "always of age" 'let frozen = prev_frozen.get(&c.variation_id);' 'let frozen = prev_frozen.get(&c.variation_id).filter(|_| !apart.rebuild);'
T5=a_record_that_left_and_comes_back_is_told_once
gred "what was told before an upgrade is forgotten" $CLN $T5 "comes back" 'if self.vcf && !any(&self.ever_withdrawn) {' 'if !any(&self.ever_withdrawn) {'
exit $rc
