set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; . ../lib.sh; set +e
one $X/ownhealth-genome/src/clinvar.rs $'        if !withheld && minor {' $'        if !withheld && minor && profile.id.is_nil() {'
red $'a new file has its own alert' a_new_file_after_a_retraction_has_its_own_alert $'hidden true' -p ownhealth-api --test genome_minor_rule -- a_new_file_after_a_retraction_has_its_own_alert --exact
one $X/ownhealth-api/src/routes/review.rs $'    if shown.status != item.status {' $'    if shown.status != item.status && item.id.is_nil() {'
red $'what a decision answers' an_alert_ends_with_its_file_whatever_is_kept_back $'dismiss' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
one $X/ownhealth-api/src/routes/review.rs $'.filter(|status| status != "dismissed")' $'.filter(|status| status != "none")'
red $'the list of the dismissed ones' an_alert_ends_with_its_file_whatever_is_kept_back $'the file is retracted, Some(false)' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
one $X/ownhealth-mcp/src/review_shown.rs $'shown.is_some_and(|shown| shown.status == item.status)' $'shown.is_some_and(|shown| shown.status == item.status || !item.id.is_nil())'
red $'the count of the open ones' an_alert_ends_with_its_file_whatever_is_kept_back $'open' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
exit $rc
