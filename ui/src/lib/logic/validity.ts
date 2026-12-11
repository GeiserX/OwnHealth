// The words of the browser's own validation bubble ("Please fill out this field."), in the app's
// language instead of the browser's: the bubble follows the browser, so a Spanish page showed English.
// Pure, so the tests read it; the action in #lib/actions/appValidity puts it on a form's fields.

/** The flags of a field's ValidityState this file reads. */
export interface Flags {
	valueMissing?: boolean;
	rangeUnderflow?: boolean;
	rangeOverflow?: boolean;
	typeMismatch?: boolean;
	badInput?: boolean;
	patternMismatch?: boolean;
	stepMismatch?: boolean;
	tooLong?: boolean;
	tooShort?: boolean;
}

/** A date field's limit as the person reads it: the day, and the time too for a date with a time,
 * so a same-day limit ("on or after 2026-05-12 10:00") never reads as the day already picked. */
function when(type: string, limit: string): string {
	return type === 'datetime-local' ? limit.replace('T', ' ').slice(0, 16) : limit.slice(0, 10);
}

/** The dict key and its values for a field that fails, or null when nothing of ours applies. `min`
 * and `max` are the field's attributes; the field's type says whether they are days or times. */
export function validityKey(
	v: Flags,
	field: { type: string; min?: string; max?: string }
): { key: string; vars?: Record<string, string> } | null {
	const dated = field.type === 'date' || field.type === 'datetime-local';
	if (v.valueMissing) return { key: 'val_required' };
	if (v.rangeUnderflow && field.min) return dated ? { key: 'val_date_min', vars: { min: when(field.type, field.min) } } : { key: 'val_num_min', vars: { min: field.min } };
	if (v.rangeOverflow && field.max) return dated ? { key: 'val_date_max', vars: { max: when(field.type, field.max) } } : { key: 'val_num_max', vars: { max: field.max } };
	if (v.typeMismatch || v.badInput || v.patternMismatch || v.stepMismatch || v.tooLong || v.tooShort) return { key: 'val_format' };
	return null;
}
