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
	/** rows the update left unchanged for a person to check: `before` is kept, `after` was refused */
	held: RederiveDiffRow[];
	heldGroups: RederiveDiffGroup[];
	names: string[];
}

const FIELD_ORDER = [
	'loinc',
	'alias_group',
	'unit_ucum',
	'unit_canonical',
	'value_canonical',
	'method',
	'interpretation',
	'ref_low',
	'ref_high',
	'ref_applies',
	'ref_basis'
] as const;

function str(v: unknown): string | null {
	if (typeof v !== 'string') return null;
	const s = v.trim();
	return s ? s : null;
}

function pairVal(v: unknown): string | null {
	if (v === null || v === undefined) return null;
	if (typeof v === 'object') return objectText(v);
	return String(v);
}

/** Parts of a range's basis that say how it was read, not what it is: left out of its text. */
const BASIS_QUIET = new Set(['lang', 'keep_identity']);

/**
 * A saved change that is an object, as short text: a range's band (`ref_applies`) as its ages and
 * sex ("18–64 · F", "≥18"), a range's basis (`ref_basis`) as its unit and where it came from
 * ("mg/dL · printed"). Never "[object Object]".
 */
function objectText(v: object): string | null {
	if (Array.isArray(v)) return v.map(pairVal).filter((x) => x !== null).join(', ') || null;
	const o = v as Record<string, unknown>;
	const parts: string[] = [];
	const min = o.age_min ?? null;
	const max = o.age_max ?? null;
	if (min !== null && max !== null) parts.push(`${min}–${max}`);
	else if (min !== null) parts.push(`≥${min}`);
	else if (max !== null) parts.push(`≤${max}`);
	for (const k of ['sex', 'unit', 'source']) {
		if (o[k] !== null && o[k] !== undefined) parts.push(String(pairVal(o[k])));
	}
	for (const [k, x] of Object.entries(o)) {
		if (['age_min', 'age_max', 'sex', 'unit', 'source'].includes(k) || BASIS_QUIET.has(k)) continue;
		if (x === null || x === undefined || x === false) continue;
		parts.push(x === true ? k : `${k} ${pairVal(x)}`);
	}
	return parts.length ? parts.join(' · ') : null;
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

function parseRows(list: unknown[], names: string[], seenNames: Set<string>): { rows: RederiveDiffRow[]; groups: RederiveDiffGroup[] } {
	const rows: RederiveDiffRow[] = [];
	const groupsByKey = new Map<string, RederiveDiffGroup>();
	for (let idx = 0; idx < list.length; idx++) {
		const raw = list[idx];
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
	return { rows, groups: Array.from(groupsByKey.values()) };
}

/**
 * Parse a `rederive_diff` review item's payload into rows and per-document groups: the rows the
 * update rewrote (`rows`), and apart from them the rows it kept because the value it proposed
 * looked implausible (`held`), each with the value it keeps (read when the item opens; the refused
 * value is never saved, so its `after` is null).
 * Returns null for any other kind or when the payload has neither.
 */
export function rederiveDiff(item: { kind: string; payload: unknown }): RederiveDiff | null {
	if (item.kind !== 'rederive_diff') return null;
	if (!item.payload || typeof item.payload !== 'object' || Array.isArray(item.payload)) return null;
	const payload = item.payload as Record<string, unknown>;
	const names: string[] = [];
	const seenNames = new Set<string>();
	const changed = parseRows(Array.isArray(payload.rows) ? payload.rows : [], names, seenNames);
	const held = parseRows(Array.isArray(payload.held) ? payload.held : [], names, seenNames);
	if (changed.rows.length === 0 && held.rows.length === 0) return null;

	return {
		derivation_version: str(payload.derivation_version),
		rows: changed.rows,
		groups: changed.groups,
		held: held.rows,
		heldGroups: held.groups,
		names
	};
}
