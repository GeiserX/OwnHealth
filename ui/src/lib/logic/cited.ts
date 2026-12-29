// Compares one answer that cites a source with what is printed on file. It runs in the browser on
// what the person typed: nothing here sends, stores or logs, and the page asks the server for the
// source id alone. It says whether two texts agree, never what a value means, and it converts nothing.

/** One result as printed (GET /api/sources/{id}/printed). */
export interface PrintedValue {
	name: string;
	value: string;
	unit: string | null;
	/** The calendar day on file. */
	date: string;
	date_precision: 'date' | 'exact' | 'unspecified';
	/** The time with its offset, only when both are on file. */
	at: string | null;
}

export type Verdict = 'same' | 'differs' | 'unsure';
/** Why, as the end of a `cc_w_` key; null when the two texts are the same. */
export type Why =
	| 'format' | 'mark' | 'sign' | 'number' | 'case' | 'text'
	| 'unit_missing' | 'unit_extra' | 'unit_spelling' | 'unit'
	| 'date_missing' | 'day' | 'day_only' | 'day_unsure' | 'zone' | 'instant' | 'date';
export interface FieldResult {
	verdict: Verdict;
	why: Why | null;
}
export interface Answer {
	value: string;
	unit: string;
	date: GivenDate | null;
}
export interface Comparison {
	verdict: Verdict;
	value: FieldResult;
	unit: FieldResult;
	date: FieldResult;
}

const same = (why: Why | null = null): FieldResult => ({ verdict: 'same', why });
const differs = (why: Why): FieldResult => ({ verdict: 'differs', why });
const unsure = (why: Why): FieldResult => ({ verdict: 'unsure', why });

/** The shape of a source id, as the server reads it. Any other text is never sent. */
export const isSourceId = (s: string): boolean => /^src_[a-z0-9_]+$/.test(s);

const tidy = (s: string): string => s.normalize('NFC').replace(/\s+/g, ' ').trim();

function plainNumber(whole: string, part: string, minus: boolean): string {
	const w = whole.replace(/^0+/, '') || '0';
	const f = part.replace(/0+$/, '');
	return (minus && (w !== '0' || f) ? '-' : '') + w + (f && '.' + f);
}

/**
 * A printed number: the sign before it, and each way to read it. '6.500' reads as 6.5 and as 6500,
 * because the mark can separate decimals or thousands. As text, so no digit is lost. Null: not a number.
 */
function numberOf(text: string): { sign: string; readings: string[] } | null {
	const m = /^(<=|>=|≤|≥|<|>)? ?([-−]?)([\d.,]+|[1-9]\d{0,2}(?: \d{3})+(?:[.,]\d+)?)$/.exec(text);
	if (!m) return null;
	const sign = (m[1] ?? '').replace('≤', '<=').replace('≥', '>=');
	const minus = m[2] !== '';
	const digits = m[3].replaceAll(' ', '');
	const readings = new Set<string>();
	const decimal = /^(\d*)[.,](\d+)$|^(\d+)$/.exec(digits);
	if (decimal) readings.add(plainNumber(decimal[1] ?? decimal[3], decimal[2] ?? '', minus));
	const grouped = /^([1-9]\d{0,2}(?:\.\d{3})+)(?:,(\d+))?$|^([1-9]\d{0,2}(?:,\d{3})+)(?:\.(\d+))?$/.exec(digits);
	if (grouped) readings.add(plainNumber((grouped[1] ?? grouped[3]).replace(/[.,]/g, ''), grouped[2] ?? grouped[4] ?? '', minus));
	return readings.size ? { sign, readings: [...readings] } : null;
}

export function compareValue(given: string, file: string): FieldResult {
	const [g, f] = [tidy(given), tidy(file)];
	if (g === f) return same();
	const [a, b] = [numberOf(g), numberOf(f)];
	if (a && b) {
		if (a.sign !== b.sign) return differs('sign');
		if (!a.readings.some((r) => b.readings.includes(r))) return differs('number');
		return a.readings.length === 1 && b.readings.length === 1 ? same('format') : unsure('mark');
	}
	return differs(g.toLowerCase() === f.toLowerCase() ? 'case' : 'text');
}

const RAISED = '⁰¹²³⁴⁵⁶⁷⁸⁹';

/**
 * One spelling for the ways to write one unit, for the comparison only: '10⁹/L', 'x10^9/L', '10*9/L',
 * 'm²' and 'm2', 'µg' and 'ug', 'mUI' and 'mIU', the two micro signs, spaces. A raised digit stays
 * apart from a plain one, and a space between two numbers stays, so '10⁹/L', '10 9/L' and '109/L' are
 * three texts. A 'u' is micro only right before a whole unit: not in a word, in an annotation ('{...}')
 * or alone ('u/L'). 'UI', the Spanish and French 'IU', is read only as a whole unit too.
 */
const unitKey = (u: string): string =>
	u
		.replaceAll('\u00b5', '\u03bc')
		.replaceAll('−', '-')
		.replace(/(?<![A-Za-z\u03bc])u(?=(?:g|l|L|m|mol|M|kat|IU|UI|U|Eq|eq|s|V|Sv|Ci)(?![A-Za-z]))(?![^{]*\})/g, '\u03bc')
		.replace(/(?<![A-Za-z\u03bc])([kmn\u03bc]?)UI(?![A-Za-z\u03bc])(?![^{]*\})/g, '$1IU')
		.replace(/[⁰¹²³⁴⁵⁶⁷⁸⁹⁻]+/g, (s) => '^' + [...s].map((c) => (c === '⁻' ? '-' : RAISED.indexOf(c))).join(''))
		.replace(/(?<![\d.,]) | (?![\d.,])/g, '')
		.replace(/(?<![\d.,])10\*(?=-?\d)/g, '10^')
		.replace(/[x×*](?=10\^)/gi, '×')
		.replace(/^×/, '')
		.replace(/(?<![A-Za-z\u03bc])([cdkm\u03bc]?m)([23])(?![\w^])/g, '$1^$2');

export function compareUnit(given: string, file: string | null): FieldResult {
	const [g, f] = [tidy(given), tidy(file ?? '')];
	if (g === f) return same();
	if (!g) return unsure('unit_missing');
	if (!f) return differs('unit_extra');
	const [a, b] = [unitKey(g), unitKey(f)];
	if (a === b) return same('unit_spelling');
	return differs(a.toLowerCase() === b.toLowerCase() ? 'case' : 'unit');
}

export interface GivenDate {
	day: string;
	/** The clock as written, in whole microseconds as if it were UTC, the finest the server keeps; null when
	 *  only a day was given. */
	clock: number | null;
	/** The smallest step the clock was written with, in microseconds: a minute, a second or a part of one. */
	step: number;
	/** Minutes east of UTC; null when no time zone was given. */
	offset: number | null;
}

const SECOND = 1_000_000;
const MINUTE = 60 * SECOND;
const DATE = /^(\d{4}-\d{2}-\d{2})(?:[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d+))?)?(?: ?(?:(Z)|([+-])(\d{2}):?(\d{2})))?)?$/i;

/** '2026-09-14', '2026-09-14T08:30' or '2026-09-14T08:30:00+02:00'. Null for any other text: a date
 *  such as 03/04/2026 can be read in two ways, so it is not read at all. */
export function readDate(text: string): GivenDate | null {
	const m = DATE.exec(tidy(text));
	if (!m) return null;
	const [, day, hour, minute, second, fraction, utc, way, oh, om] = m;
	const start = Date.parse(day + 'T00:00:00Z');
	if (Number.isNaN(start) || new Date(start).toISOString().slice(0, 10) !== day) return null;
	if (hour === undefined) return { day, clock: null, step: MINUTE, offset: null };
	const [h, min, s] = [Number(hour), Number(minute), Number(second ?? 0)];
	if (h > 23 || min > 59 || s > 59) return null;
	let offset: number | null = utc ? 0 : null;
	if (way) {
		const minutes = Number(oh) * 60 + Number(om);
		// the server keeps offsets from -14:00 to +14:00
		if (Number(om) > 59 || minutes > 14 * 60) return null;
		offset = way === '-' ? -minutes : minutes;
	}
	const micros = Number((fraction ?? '').slice(0, 6).padEnd(6, '0'));
	const step = fraction ? 10 ** Math.max(0, 6 - fraction.length) : second ? SECOND : MINUTE;
	return { day, clock: start * 1000 + ((h * 60 + min) * 60 + s) * SECOND + micros, step, offset };
}

export function compareDate(given: GivenDate | null, file: Pick<PrintedValue, 'date' | 'date_precision' | 'at'>): FieldResult {
	if (!given) return unsure('date_missing');
	const at = file.at ? readDate(file.at) : null;
	if (at?.clock == null || at.offset === null) {
		// a date sent as a month or a year stands on file as its first day
		if (file.date_precision === 'unspecified') return unsure('day_unsure');
		if (given.day !== file.date) return differs('date');
		return given.clock === null ? same() : unsure('day_only');
	}
	if (given.clock === null) return given.day === file.date ? same('day') : differs('date');
	// an answer is compared as finely as it was written: to the minute, the second or a part of one
	const equal = (a: number, b: number) => Math.floor(a / given.step) === Math.floor(b / given.step);
	const instant = at.clock - at.offset * MINUTE;
	if (given.offset === null) return equal(given.clock, at.clock) || equal(given.clock, instant) ? unsure('zone') : differs('date');
	if (!equal(given.clock - given.offset * MINUTE, instant)) return differs('date');
	return given.offset === at.offset ? same() : same('instant');
}

export function compareAnswer(answer: Answer, file: PrintedValue): Comparison {
	const value = compareValue(answer.value, file.value);
	const unit = compareUnit(answer.unit, file.unit);
	const date = compareDate(answer.date, file);
	const all = [value.verdict, unit.verdict, date.verdict];
	return { verdict: all.includes('differs') ? 'differs' : all.includes('unsure') ? 'unsure' : 'same', value, unit, date };
}

/** A source can stand behind several results: the one that agrees best comes first, and it stands
 *  alone when it agrees in full. */
export function compareAll<T extends PrintedValue>(answer: Answer, files: T[]): { file: T; result: Comparison }[] {
	const rank: Record<Verdict, number> = { same: 0, unsure: 1, differs: 2 };
	const rows = files.map((file) => ({ file, result: compareAnswer(answer, file) }));
	rows.sort((a, b) => rank[a.result.verdict] - rank[b.result.verdict]);
	return rows[0]?.result.verdict === 'same' ? rows.slice(0, 1) : rows;
}
