// The rows of an agent's change on the review card. A correction lists the fields it sets, and
// also the fields it changes without naming them: approval clears a birth date when only the
// birth year changes, sets the birth year from a new birth date, and works out a date's precision
// from the new date. The server's snapshot (`previous_fields`) holds their current values.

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
}

/** The snapshot always keeps these so the reviewer knows which relative it is. */
const CONTEXT = new Set(['relationship', 'display_name']);

function precisionOf(date: unknown): string | null {
	if (typeof date !== 'string') return null;
	return ({ 4: 'year', 7: 'month', 10: 'day' } as Record<number, string>)[date.length] ?? null;
}

/** The value approval gives a field the proposal changes without naming it, or undefined. */
function impliedValue(field: string, fields: Record<string, unknown>): unknown {
	switch (field) {
		case 'born_year': {
			const date = fields.born_date;
			return typeof date === 'string' && /^\d{4}/.test(date) ? Number(date.slice(0, 4)) : null;
		}
		case 'born_date':
			return null;
		case 'born_precision':
			return 'born_date' in fields ? precisionOf(fields.born_date) : null;
		case 'death_precision':
			return precisionOf(fields.death_date);
		default:
			return undefined;
	}
}

export function changeRows(change: Change): ChangeRow[] {
	const before = change.previous_fields ?? {};
	const fields = change.draft.fields;
	if (!fields) {
		return Object.entries(before).map(([field, value]) => ({ field, hasBefore: false, after: value, implied: false }));
	}
	const rows: ChangeRow[] = Object.entries(fields).map(([field, value]) => ({
		field,
		before: before[field],
		hasBefore: field in before,
		after: value,
		implied: false,
	}));
	for (const [field, value] of Object.entries(before)) {
		if (field in fields || CONTEXT.has(field)) continue;
		const after = impliedValue(field, fields);
		if (after === undefined || after === value || (after === null && value == null)) continue;
		rows.push({ field, before: value, hasBefore: true, after, implied: true });
	}
	return rows;
}
