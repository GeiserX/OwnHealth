-- A `rederive_diff` item named the rows re-derivation held for a person (issue 378) with their stored
-- and refused lab values (`payload.held[].changed`). A reader filters them by scope, but a server
-- from before that filter returns the payload as it is. The notice keeps only what any reader of the
-- item may see: the held row and the reason. The reader shows the stored value live, under its own
-- scopes; the refused value is not kept anywhere.
update review_item
   set payload = jsonb_set(payload, '{held}', (
         select coalesce(jsonb_agg(jsonb_strip_nulls(jsonb_build_object('old', h->'old', 'reason', h->'reason'))
                                   order by n), '[]'::jsonb)
           from jsonb_array_elements(payload->'held') with ordinality as e(h, n)))
 where kind = 'rederive_diff'
   and jsonb_typeof(payload->'held') = 'array';
