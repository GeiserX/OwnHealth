. ./lib.sh
R="-p ownhealth-api --test genome_minor_rule"
green $R an_alert_whose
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
one $REV 'item.created_at = alert.created_at;' ''
al "the place of the hidden change stays" 'days: '
one $REV 'item.created_at = alert.created_at;' ''
one $REV '    let household = principal.household_id.unwrap_or_default();
    // per kind' '    out.sort_by_key(|v| v["created_at"].as_str().map(str::to_string));
    let household = principal.household_id.unwrap_or_default();
    // per kind'
al "only the page is put in order" 'pages: one by one'
one $REV 'batch.retain(|i| !moved_ids.contains(&i.id));' 'let _ = &moved_ids;'
al "a moved alert stands twice" ' right: 2'
one $REV 'if shown_document(&mut *conn, &item, perm).await? == Some(wanted) {' 'let _ = perm; if item.document_id == Some(wanted) {'
al "the filter names the file of the hidden change" 'pages: of the file'
one $SHO '&& let Some(doc) = shown_document(&mut *conn, i, Some(perm)).await?' '&& let Some(doc) = i.document_id'
al "the count names the file of the hidden change" 'count: '
one $CLN 'payload["release_from"] = json!(release_from);' 'let _ = release_from;'
al "the moved alert keeps the old release" '2026-10-05'
one $CLN 'shown.created_at = event.created_at;' 'let _ = &mut shown;'
al "a moved alert keeps the stored day" 'moved, day'
one $CLN 'o.created_at, o.id limit 1' 'o.id limit 1'
al "of several changes, any one" 'of several: '
one $CLN 'order by $3 and (g2.sensitive or g2.adult_onset or g2.carrier)' 'order by $3 and false'
al "the alert moves to a hidden change" 'moved: '
one $CLN 'g2.created_at, g2.id limit 1' 'g2.id limit 1'
al "the alert moves to another change than it told of" 'moved: '
echo "=== RESULT rc=$rc"; exit $rc
