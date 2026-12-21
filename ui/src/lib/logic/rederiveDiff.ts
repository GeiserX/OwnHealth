// Pure helpers for `rederive_diff` review items ("Values changed after a terminology update").
// No Svelte, no fetch: tests/rederive_diff.test.ts runs them directly under node.

export interface RederiveChange {
	field: string;
	before: string | null;
	after: string | null;
}

export interface RederiveDiffRow {
	id: string;
	name: string;
	alias_group: string | null;
	trendHref: string | null;
	document_id: string | null;
	document_name: string | null;
	effective_at: string | null;
	src: string | null;
	changes: RederiveChange[];
}

export interface RederiveDiffGroup {
	key: string;
	document_id: string | null;
	document_name: string | null;
	src: string | null;
	rows: RederiveDiffRow[];
}

export interface RederiveDiff {
	derivation_version: string | null;
	rows: RederiveDiffRow[];
	groups: RederiveDiffGroup[];
	names: string[];
}

const FIELD_ORDER = [
	'loinc',
	'alias_group',
	'unit_ucum',
	'unit_canonical',
	'value_canonical',
	'method',
	'interpretation'
] as const;

function str(v: unknown): string | null {
	if (typeof v !== 'string') return null;
	const s = v.trim();
	return s ? s : null;
}

function pairVal(v: unknown): string | null {
	if (v === null || v === undefined) return null;
	return String(v);
}

function parseChanges(raw: unknown): RederiveChange[] {
	if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return [];
	const obj = raw as Record<string, unknown>;
	const seen = new Set<string>();
	const out: RederiveChange[] = [];
	const push = (field: string) => {
		const v = obj[field];
		if (!Array.isArray(v) || v.length < 2) return;
		seen.add(field);
		out.push({ field, before: pairVal(v[0]), after: pairVal(v[1]) });
	};
	for (const field of FIELD_ORDER) {
		if (field in obj) push(field);
	}
	for (const field of Object.keys(obj)) {
		if (!seen.has(field)) push(field);
	}
	return out;
}

function changeVal(changes: RederiveChange[], field: string, side: 'after' | 'before'): string | null {
	const c = changes.find((x) => x.field === field);
	return c ? c[side] : null;
}

/**
 * Parse a `rederive_diff` review item's payload into rows and per-document groups.
 * Returns null for any other kind or when the payload has no changed rows.
 */
export function rederiveDiff(item: { kind: string; payload: unknown }): RederiveDiff | null {
	if (item.kind !== 'rederive_diff') return null;
	if (!item.payload || typeof item.payload !== 'object' || Array.isArray(item.payload)) return null;
	const payload = item.payload as Record<string, unknown>;
	if (!Array.isArray(payload.rows) || payload.rows.length === 0) return null;

	const rows: RederiveDiffRow[] = [];
	const groupsByKey = new Map<string, RederiveDiffGroup>();
	const names: string[] = [];
	const seenNames = new Set<string>();

	for (let idx = 0; idx < payload.rows.length; idx++) {
		const raw = payload.rows[idx];
		if (!raw || typeof raw !== 'object' || Array.isArray(raw)) continue;
		const r = raw as Record<string, unknown>;
		const changes = parseChanges(r.changed);
		const aliasGroup =
			str(r.alias_group) ??
			changeVal(changes, 'alias_group', 'after') ??
			changeVal(changes, 'alias_group', 'before');
		const printedName = str(r.printed_name);
		const src = str(r.src);
		const name =
			printedName ??
			aliasGroup ??
			changeVal(changes, 'loinc', 'after') ??
			changeVal(changes, 'loinc', 'before') ??
			src ??
			'—';
		const documentId = str(r.document_id);
		const documentName = str(r.document_name);
		const row: RederiveDiffRow = {
			id: str(r.new) ?? str(r.old) ?? String(idx),
			name,
			alias_group: aliasGroup,
			trendHref: aliasGroup ? `/biomarkers?code=${encodeURIComponent(aliasGroup)}` : null,
			document_id: documentId,
			document_name: documentName,
			effective_at: str(r.effective_at),
			src,
			changes
		};
		rows.push(row);

		if (name && name !== '—' && !seenNames.has(name)) {
			seenNames.add(name);
			names.push(name);
		}

		const groupKey = documentId
			? `doc:${documentId}`
			: documentName
				? `name:${documentName}`
				: src
					? `src:${src}`
					: 'none';
		let group = groupsByKey.get(groupKey);
		if (!group) {
			group = {
				key: groupKey,
				document_id: documentId,
				document_name: documentName,
				src,
				rows: []
			};
			groupsByKey.set(groupKey, group);
		}
		group.rows.push(row);
	}

	if (rows.length === 0) return null;

	return {
		derivation_version: str(payload.derivation_version),
		rows,
		groups: Array.from(groupsByKey.values()),
		names
	};
}
