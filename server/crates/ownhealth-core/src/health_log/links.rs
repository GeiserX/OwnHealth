//! Link paths come from the static kind registry. Walk the same paths in request objects,
//! normalized rows and SQL, including every occurrence in a repeated child field.
use super::{Field, KindSpec, LinkTarget, Ty};
use serde_json::{Map, Value};
use uuid::Uuid;

type Row = Map<String, Value>;

pub struct LinkField {
    pub name: &'static str,
    pub target: LinkTarget,
    pub(super) siblings: &'static [Field],
    parents: Vec<&'static str>,
}

impl LinkField {
    pub fn root(&self) -> &'static str {
        self.parents.first().copied().unwrap_or(self.name)
    }

    pub fn containers<'a>(&self, row: &'a Row) -> Vec<&'a Row> {
        let mut rows = vec![row];
        for &key in &self.parents {
            rows = rows
                .into_iter()
                .filter_map(|r| r.get(key)?.as_array())
                .flatten()
                .filter_map(Value::as_object)
                .collect();
        }
        rows
    }

    pub fn containers_mut<'a>(&self, row: &'a mut Row) -> Vec<&'a mut Row> {
        let mut rows = vec![row];
        for &key in &self.parents {
            rows = rows
                .into_iter()
                .filter_map(|r| r.get_mut(key)?.as_array_mut())
                .flatten()
                .filter_map(Value::as_object_mut)
                .collect();
        }
        rows
    }

    pub fn ids<'a>(&'a self, row: &'a Row) -> impl Iterator<Item = Uuid> + 'a {
        self.containers(row)
            .into_iter()
            .filter_map(|r| super::link_id(r, self.name))
    }

    /// SQL predicate on a linked row's id. Only registry names and fixed aliases enter the SQL.
    pub fn matches_sql(&self, alias: &'static str, id: &'static str) -> String {
        if self.parents.is_empty() {
            return format!("{id} = {alias}.{}", self.name);
        }
        let path = self
            .parents
            .iter()
            .skip(1)
            .map(|k| format!(".{k}[*]"))
            .collect::<String>();
        format!(
            "{id} in (select (v #>> '{{}}')::uuid from jsonb_path_query({alias}.{}, '$[*]{path}.{}') v)",
            self.root(),
            self.name
        )
    }
}

impl KindSpec {
    pub fn link_fields(&self) -> Vec<LinkField> {
        fn collect(fields: &'static [Field], parents: &mut Vec<&'static str>, out: &mut Vec<LinkField>) {
            for field in fields {
                match field.ty {
                    Ty::Link(target) => out.push(LinkField {
                        name: field.name,
                        target,
                        siblings: fields,
                        parents: parents.clone(),
                    }),
                    Ty::Items { fields, .. } => {
                        parents.push(field.name);
                        collect(fields, parents, out);
                        parents.pop();
                    }
                    _ => {}
                }
            }
        }
        let mut out = Vec::new();
        collect(self.fields, &mut Vec::new(), &mut out);
        out
    }

    /// Include the latest labels even for an as-of read. The link itself stays pinned.
    pub fn sensitivity_sql(&self, alias: &'static str) -> String {
        let mut labels = format!("{alias}.sensitivity");
        for field in self.link_fields() {
            let ids = field.matches_sql(alias, "pinned.id");
            labels.push_str(" || ");
            labels.push_str(&successor_labels(field.target, alias, &ids));
        }
        format!("array(select distinct label from unnest({labels}) label order by label)")
    }

    pub fn row_sql(&self, alias: &'static str) -> String {
        format!(
            "to_jsonb({alias}.*) || jsonb_build_object('sensitivity', {})",
            self.sensitivity_sql(alias)
        )
    }
}

/// Use the pinned and terminal versions, including a terminal retraction. A label added
/// after the link was made also protects a retained link when its target is withdrawn.
pub(super) fn successor_labels(target: LinkTarget, alias: &'static str, ids: &str) -> String {
    format!(
        "array(with recursive versions(id, sensitivity, status, original) as (
        select pinned.id, pinned.sensitivity, pinned.status, true from {table} pinned
        where pinned.profile_id = {alias}.profile_id and {ids}
        union
        select next.id, next.sensitivity, next.status, false from {table} next
        join versions v on next.supersedes = v.id
        where next.profile_id = {alias}.profile_id and next.status <> 'provisional'
    ) select distinct unnest(sensitivity) from versions where original or status in ('current','retracted'))",
        table = target.table
    )
}
