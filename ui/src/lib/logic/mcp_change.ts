// The rows of an agent's change on the review card. A relative's change lists the fields it sets,
// and also the fields approval changes without naming them: a default sex for the relationship,
// trimmed text, a year-precision birth date for a birth year, the birth year a new date sets, the
// death age the dates imply, `deceased` set by a death date. The server sends what approval stores
// for each of those fields (`next_fields`) and their current values in its snapshot
// (`previous_fields`), so the card never works the values out itself. A change that stores no field
// (it only attaches or detaches files) has an empty `next_fields`. A relative's change proposed
// before the server sent them has no `next_fields`: the card shows the proposal and says that it
// cannot show what approval will store (`storedValuesUnknown`).

export interface ChangeRow {
	field: string;
	/** The current value, when the snapshot has one for this field. */
	before?: unknown;
	hasBefore: boolean;
	after: unknown;
	/** The change follows from another field of the proposal. */
	implied: boolean;
}

interface Change {
	draft: { record_kind?: string; fields?: Record<string, unknown> | null };
	previous_fields: Record<string, unknown>;
	next_fields?: Record<string, unknown> | null;
}

export function changeRows(change: Change): ChangeRow[] {
	const before = change.previous_fields ?? {};
	const fields = change.draft.fields;
	if (!fields) {
		return Object.entries(before).map(([field, value]) => ({ field, hasBefore: false, after: value, implied: false }));
	}
	const next = change.next_fields ?? {};
	const row = (field: string, after: unknown, implied: boolean): ChangeRow => ({
		field,
		before: before[field],
		hasBefore: field in before,
		after,
		implied,
	});
	const rows = Object.entries(fields).map(([field, value]) => row(field, field in next ? next[field] : value, false));
	for (const [field, value] of Object.entries(next)) {
		if (!(field in fields)) rows.push(row(field, value, true));
	}
	return rows;
}

/** A relative's change stored without the values approval stores: older proposals. An empty map
 * is a change that stores no field, such as one that only attaches a file. */
export function storedValuesUnknown(change: Change): boolean {
	return change.draft.record_kind === 'family_member' && !!change.draft.fields && change.next_fields == null;
}

/** The series a daily value's correction targets, as the wearables page names it: `Sample phone ·
 * step-sum (1)`. Null for a proposal made before the server sent the source and method. */
export function dailySeriesLabel(change: Change): string | null {
	const { source, method_key, method_version } = change.previous_fields ?? {};
	if (change.draft.record_kind !== 'wearable_derived_day' || typeof source !== 'string' || typeof method_key !== 'string') {
		return null;
	}
	return `${source} · ${method_key} (${String(method_version ?? '')})`;
}
