// The rows of an agent's change on the review card. A correction lists the fields it sets, and
// also the fields it changes without naming them: a birth year sets a year-precision birth date,
// a new birth date sets the birth year, and new dates can move the death age. The server sends
// what approval stores for those fields (`next_fields`) and their current values in its snapshot
// (`previous_fields`), so the card never works the values out itself.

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
	draft: { fields?: Record<string, unknown> | null };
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
