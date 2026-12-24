set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; . ../lib.sh; set +e
one $X/ownhealth-ops/src/export/review_items.rs $'    item["status"] = json!(shown.status);' $'    item["status"] = json!(stored.status);'
red $'the archive' an_alert_ends_with_its_file_whatever_is_kept_back $'archive' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
one $X/ownhealth-genome/src/clinvar.rs $'if ended.is_none() && told.retracted && item.status == "open" {' $'if ended.is_none() && told.retracted && item.status == "none" {'
red $'no log, no open alert' no_open_alert_rests_on_a_file_that_is_retracted $'None' -p ownhealth-api --test genome_minor_rule -- no_open_alert_rests_on_a_file_that_is_retracted --exact
one $X/ownhealth-genome/src/clinvar.rs $'    events.retain(|e| !e.retracted || e.retracted_at.is_some());\n    let decided' $'    events.retain(|e| !e.retracted || !e.event.id.is_nil());\n    let decided'
red $'no log, no open alert, raised for the other one' no_open_alert_rests_on_a_file_that_is_retracted $'two files' -p ownhealth-api --test genome_minor_rule -- no_open_alert_rests_on_a_file_that_is_retracted --exact
one $X/ownhealth-api/src/routes/review.rs $'let status = shown_status(&mut tx, principal, &item).await?;' $'let status = shown_status(&mut tx, principal, &item).await.map(|_| "open".to_string())?;'
red $'the answer of a reopened alert' an_alert_that_opens_again_after_its_file_is_gone_says_that_it_is_dismissed $'the answer' -p ownhealth-api --test genome_minor_rule -- an_alert_that_opens_again_after_its_file_is_gone_says_that_it_is_dismissed --exact
one $X/ownhealth-genome/src/clinvar.rs $'    if minor || item.ref_id != Some(event.id) {' $'    if item.ref_id != Some(event.id) {'
red $'the words do not say which one it is' an_alert_ends_with_its_file_whatever_is_kept_back $'the file is retracted, Some(false)' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
one $X/ownhealth-genome/src/clinvar.rs $'shown.decided_at.is_some_and(|decided| decided < at)' $'shown.decided_at.is_some_and(|decided| decided > at)'
red $'what a person decided before stands' an_alert_ends_with_its_file_whatever_is_kept_back $'dismissed by hand before, None' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
one $X/ownhealth-genome/src/clinvar.rs $'            .filter(|e| e.event.created_at < end && stands(e.superseded_at) && stands(e.retracted_at))' $'            .filter(|e| e.event.created_at < end && stands(e.retracted_at))'
red $'where the alert goes' clinvar::tests::the_guardians_alert_goes_where_an_alert_of_the_same_changes_goes $'raised' -p ownhealth-genome --lib -- the_guardians_alert_goes_where_an_alert_of_the_same_changes_goes
exit $rc
