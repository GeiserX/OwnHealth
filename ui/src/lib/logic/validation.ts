// The words for a field the browser finds invalid, in the reader's language. Every form of the app
// sets `novalidate` through the appForm action (src/lib/actions/appForm.ts) and shows these instead of
// the browser's own bubble, which follows the browser's language, not the app's.

/** The parts of a field this file reads: its ValidityState and a few attributes. */
export interface FieldFacts {
	validity: Pick<
		ValidityState,
		'valueMissing' | 'typeMismatch' | 'patternMismatch' | 'tooShort' | 'tooLong' | 'rangeUnderflow' | 'rangeOverflow' | 'stepMismatch' | 'badInput' | 'customError'
	>;
	/** `input`, `select` or `textarea`. */
	tag: string;
	/** The input's type (`text`, `date`, `number`, `checkbox`…). */
	type: string;
	value: string;
	min: string;
	max: string;
	/** The step attribute ('' when none). */
	step: string;
	minLength: number;
	maxLength: number;
	/** The app's own message, set with setCustomValidity (already translated). */
	custom: string;
	/** The dict key of the app's own message (setFieldError): looked up when the message shows. */
	customKey?: string | null;
	/** A dict key that says the expected format (`data-hint`), for pattern and type errors. */
	hint: string | null;
	/** The field's title, which the app writes as a format hint when it has a pattern. */
	title: string;
}

/** A dict key and its {placeholders}, or a ready text (custom messages, format hints). */
export type FieldMessage = { key: string; vars?: Record<string, string | number> } | { text: string };

const DATE_TYPES = new Set(['date', 'datetime-local', 'month', 'week', 'time']);

/** The message for an invalid field, or null when the field is valid. */
export function fieldMessage(f: FieldFacts): FieldMessage | null {
	const v = f.validity;
	const isDate = DATE_TYPES.has(f.type);
	if (v.customError && f.customKey) return { key: f.customKey };
	if (v.customError && f.custom) return { text: f.custom };
	if (v.badInput) return { key: isDate ? 'fv_date' : f.type === 'number' ? 'fv_number' : 'fv_format' };
	if (v.valueMissing) {
		if (f.tag === 'select' || f.type === 'radio') return { key: 'fv_required_choice' };
		if (f.type === 'checkbox') return { key: 'fv_required_check' };
		if (f.type === 'file') return { key: 'fv_required_file' };
		return { key: 'fv_required' };
	}
	if (v.typeMismatch || v.patternMismatch) {
		if (f.hint) return { key: f.hint };
		if (f.title.trim()) return { text: f.title.trim() };
		if (v.typeMismatch && f.type === 'email') return { key: 'fv_email' };
		if (v.typeMismatch && f.type === 'url') return { key: 'fv_url' };
		return { key: 'fv_format' };
	}
	if (v.tooShort) return { key: 'fv_too_short', vars: { n: f.minLength, len: [...f.value].length } };
	if (v.tooLong) return { key: 'fv_too_long', vars: { n: f.maxLength } };
	if (v.rangeUnderflow) return { key: isDate ? 'fv_min_date' : 'fv_min', vars: { min: f.min } };
	if (v.rangeOverflow) return { key: isDate ? 'fv_max_date' : 'fv_max', vars: { max: f.max } };
	if (v.stepMismatch) {
		if (f.type !== 'number') return { key: 'fv_format' };
		return !f.step || f.step === '1' ? { key: 'fv_whole' } : { key: 'fv_step', vars: { step: f.step } };
	}
	if (v.customError) return { key: 'fv_format' };
	return null;
}

/** Fill a dict text's {placeholders}. */
export function fillVars(text: string, vars: Record<string, string | number> = {}): string {
	return text.replace(/\{(\w+)\}/g, (m, k: string) => (k in vars ? String(vars[k]) : m));
}

/** The text of a message in a language, through that language's `t`. */
export function messageText(m: FieldMessage, t: (key: string) => string, num: (n: number) => string = String): string {
	if ('text' in m) return m.text;
	const vars: Record<string, string> = {};
	for (const [k, val] of Object.entries(m.vars ?? {})) vars[k] = typeof val === 'number' ? num(val) : val;
	return fillVars(t(m.key), vars);
}
