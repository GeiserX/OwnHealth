. ./lib.sh
R="-p ownhealth-api --test genome_minor_rule"
green -p ownhealth-core --lib audit
green $R
one $AUD 'GENOME_IDS.replace_all(text, "…")' 'text'
red "1 the arguments stay, unit" audit::tests::the_arguments_of_a_minor_s_entry_name_no_genome_id 'src_id=src_g_0123456789_abcdefgh' -p ownhealth-core --lib audit
one $AUD 'GENOME_IDS.replace_all(text, "…")' 'text'
red "1 the arguments stay, page" the_log_of_a_child_names_no_genome_id_in_the_arguments 'src_id=src_g_0123456789_abcdefgh' $R the_log_of_a_child
one $PRO 'i64::from(minor)}' 'i64::from(minor && false)}'
red "2 the source of a profile" the_source_of_a_profile_says_whether_the_rule_applies 'lucia: {' $R the_source_of_a_profile
N=an_alert_whose_change_was_hidden_later_tells_only_of_the_one_that_shows
one $CLN 'if !minor && item.payload["withheld"] != true {' 'if item.payload["withheld"] != true {'
red "5 the stored mark is believed" $N 'right: []' $R an_alert_whose
one $CLN 'if item.ref_id != Some(id) {' 'if false && item.ref_id != Some(id) {'
red "5 the id and words of the hidden change stay" $N 'event_id' $R an_alert_whose
one $REV 'out.insert("document_id".into(), json!(document));' 'let _ = document;'
red "5 the file of the hidden change stays" $N 'document_id' $R an_alert_whose
echo "=== RESULT rc=$rc"; exit $rc
