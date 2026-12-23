. ./lib.sh
R="-p ownhealth-api --test genome_minor_rule"
green -p ownhealth-core --lib audit
green $R
one $AUD 'GENOME_IDS.replace_all(args, "…").into_owned()' 'args.to_string()'
red "1 the arguments stay, unit" audit::tests::the_arguments_of_a_minor_s_entry_name_no_genome_id 'src_id=src_g_0123456789_abcdefgh' -p ownhealth-core --lib audit
one $AUD 'GENOME_IDS.replace_all(args, "…").into_owned()' 'args.to_string()'
red "1 the arguments stay, page" the_log_of_a_child_names_no_genome_id_in_the_arguments 'src_id=src_g_0123456789_abcdefgh' $R the_log_of_a_child
L=the_log_of_a_child_names_no_genome_id_in_the_arguments
one $EXP '*args = json!(ownhealth_core::audit::without_genome_ids(text));' 'let _ = text;'
red "1 the archive drops the entry" $L 'archive: ' $R the_log_of_a_child
one $AUD 'text = UUIDS.replace_all(&text, "…").into_owned();' ''
red "1 a plain id stays" audit::tests::the_arguments_of_a_minor_s_entry_name_no_genome_id 'dataset_id=0190f0a0' -p ownhealth-core --lib audit
one $PRO '    call.perm = Some(perm);' ''
red "2 the source of a profile" the_source_of_a_profile_says_whether_the_rule_applies 'lucia: {' $R the_source_of_a_profile
N=an_alert_whose_change_was_hidden_later_tells_only_of_the_one_that_shows
al(){ red "5 $1" $N "$2" $R an_alert_whose; }
one $CLN 'if !minor && item.payload["withheld"] != true {' 'if item.payload["withheld"] != true {'
al "the stored mark is believed" 'right: []'
one $CLN 'if item.ref_id != Some(event.id) {' 'if false && item.ref_id != Some(event.id) {'
al "the id and words of the hidden change stay" 'event_id'
one $REV 'document_id: alert.document_id,' 'document_id: item.document_id,'
al "the file of the hidden change stays" 'document_id'
one $REV 'created_at: alert.created_at,' 'created_at: item.created_at,'
al "the day of the hidden change stays" 'day 2'
one $REV 'DateTime::parse_from_rfc3339(at).ok()' 'at.is_empty()'
al "the place of the hidden change stays" 'days: '
one $REV 'if shown_document(&mut *conn, &item, perm).await? == Some(wanted) {' 'let _ = perm; if item.document_id == Some(wanted) {'
al "the filter names the file of the hidden change" 'filter: '
one $SHO '&& let Some(doc) = shown_document(&mut *conn, i, Some(perm)).await?' '&& let Some(doc) = i.document_id'
al "the count names the file of the hidden change" 'count: '
one $CLN 'payload["release_from"] = json!(release_from);' 'let _ = release_from;'
al "the moved alert keeps the old release" '2026-10-05'
echo "=== RESULT rc=$rc"; exit $rc
