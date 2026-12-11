// Shared ancestors for a person with a mouse (data-gap design 7): dates kept at the precision a
// person knows, facts with their sources and claims worded plainly, and a conflicting edit merged
// field by field. The server decides; this only words values and builds request bodies.
import type { Assertion, DatePrecision, FamilyMember, FieldValue, SharedClaim, SharedField } from '../api/family';
import { fieldKey, fieldValue } from './sharedFamily.ts';

type Word = (key: string, vars?: Record<string, string | number>) => string;

// ---- dates at the precision a person knows ----

/** A date from its parts: a year alone, a year and month, or a whole day. Null without a year. */
export function composeDate(year: number | null | undefined, month: string, day: number | null | undefined): string | null {
	if (year == null || !Number.isInteger(year) || year < 1) return null;
	const y = String(year).padStart(4, '0');
	if (!month) return y;
	if (day == null || !Number.isInteger(day) || day < 1) return `${y}-${month}`;
	return `${y}-${month}-${String(day).padStart(2, '0')}`;
}

/** The parts of a stored date ('1931', '1931-05' or '1931-05-02'); a bare year falls back to `year`. */
export function splitDate(date: string | null | undefined, year?: number | null): { year: number | null; month: string; day: number | null } {
	const m = /^(\d{4})(?:-(\d{2})(?:-(\d{2}))?)?$/.exec(date ?? '');
	if (!m) return { year: year ?? null, month: '', day: null };
	return { year: Number(m[1]), month: m[2] ?? '', day: m[3] ? Number(m[3]) : null };
}

export function precisionOf(date: string | null): DatePrecision | null {
	if (!date) return null;
	return date.length === 10 ? 'day' : date.length === 7 ? 'month' : 'year';
}

/** Whether a whole day is a real calendar day (no 31 April); a year or month alone always is. */
export function dateIsReal(date: string | null): boolean {
	if (!date || date.length < 10) return true;
	const [y, m, d] = date.split('-').map(Number);
	const t = new Date(Date.UTC(y, m - 1, d));
	return t.getUTCFullYear() === y && t.getUTCMonth() === m - 1 && t.getUTCDate() === d;
}

/**
 * The parts of a date a person is typing, kept consistent: no month without a year, no day without a
 * month. Clearing the year clears the month and day; clearing the month clears the day, so a full
 * date can always be cut back to a month or a year.
 */
export function dateParts(year: number | null | undefined, month: string, day: number | null | undefined): { year: number | null; month: string; day: number | null } {
	const y = year == null || Number.isNaN(year) ? null : year;
	const m = y == null ? '' : month;
	return { year: y, month: m, day: m ? (day ?? null) : null };
}

/** A date as a person reads it, never more exact than it was given: '1879', 'March 1879', '2 March 1879'. */
export function dateText(date: string | null | undefined, locale: string): string {
	const { year, month, day } = splitDate(date);
	if (year == null) return '';
	if (!month) return String(year);
	const at = new Date(Date.UTC(year, Number(month) - 1, day ?? 1));
	const opts: Intl.DateTimeFormatOptions = day ? { year: 'numeric', month: 'long', day: 'numeric', timeZone: 'UTC' } : { year: 'numeric', month: 'long', timeZone: 'UTC' };
	return new Intl.DateTimeFormat(locale, opts).format(at);
}

/** The month names of a locale, January first, for the month picker. */
export function monthNames(locale: string): string[] {
	const f = new Intl.DateTimeFormat(locale, { month: 'long', timeZone: 'UTC' });
	return Array.from({ length: 12 }, (_, i) => f.format(new Date(Date.UTC(2001, i, 1))));
}

// ---- facts, their sources and their claims ----

/** The label of a field: 'Born', 'Condition'. */
export const fieldLabel = (field: string, word: Word) => word(fieldKey(field));

/** One value as a person reads it. A date says how exact it is ('March 1879 · month and year only'). */
export function valueText(field: string, value: FieldValue, word: Word, locale: string): string {
	if ((field === 'born' || field === 'death') && value && typeof value === 'object' && !Array.isArray(value)) {
		const v = value as { date?: string; precision?: DatePrecision; age?: number };
		const parts: string[] = [];
		if (v.date) {
			parts.push(dateText(v.date, locale));
			const precision = v.precision ?? precisionOf(v.date);
			if (precision && precision !== 'day') parts.push(word(`sa_prec_${precision}`));
		}
		if (v.age != null) parts.push(word('i2_fs_age', { n: v.age }));
		return parts.join(' · ') || word('i2_mc_empty');
	}
	if (field === 'sex_at_birth' && typeof value === 'string') {
		const k = { female: 'i2_sex_f', male: 'i2_sex_m', unknown: 'i2_sex_u' }[value];
		if (k) return word(k);
	}
	return fieldValue(field, value, word);
}

/** Where the value on screen comes from, in words. */
export function sourceText(f: Pick<SharedField, 'from' | 'files'>, word: Word): string {
	if (f.from === 'person') return word('sa_from_person');
	if (f.from === 'files') return word(f.files === 1 ? 'sa_from_file' : 'sa_from_files', { n: f.files });
	return word('sa_from_none');
}

/** How a field stands, worst first: disputed (a claim or files that disagree), documented, reported, or nothing said. */
export function standing(f: Pick<SharedField, 'claims' | 'conflict'>): Assertion | 'conflict' | null {
	const has = (a: Assertion) => f.claims.some((c) => c.assertion === a);
	if (has('disputed')) return 'disputed';
	if (f.conflict && f.conflict.values.length > 1) return 'conflict';
	if (has('documented')) return 'documented';
	if (has('reported')) return 'reported';
	return null;
}

/** One claim in words: 'Documented by register-1879.pdf', 'Disputed: A letter gives 1880.' */
export function claimText(c: Pick<SharedClaim, 'assertion' | 'filename' | 'note'>, word: Word): string {
	const head = c.filename ? word(`sa_claim_${c.assertion}_file`, { file: c.filename }) : word(`sa_claim_${c.assertion}`);
	return c.note ? `${head}: ${c.note}` : head;
}

/** The assertions an editor may add on a field: documented only when the relative has a file. */
export const assertionChoices = (hasFiles: boolean): Assertion[] => (hasFiles ? ['documented', 'reported', 'disputed'] : ['reported', 'disputed']);

// ---- a conflicting edit, merged field by field ----

/** The facts of a relative a person edits, flat, so two versions compare field by field. */
export interface EditFacts {
	display_name: string;
	sex_at_birth: string;
	born_date: string;
	born_place: string;
	death_date: string;
	death_age: string;
	death_place: string;
	notes: string;
	conditions: string;
}
export const EDIT_FIELDS = ['display_name', 'sex_at_birth', 'born_date', 'born_place', 'death_date', 'death_age', 'death_place', 'notes', 'conditions'] as const;
export type EditField = (typeof EDIT_FIELDS)[number];

/** The label key of an edit field, the same words the facts list uses. */
export const editFieldKey = (f: EditField) =>
	({ born_date: 'i2_fs_f_born', death_date: 'i2_fs_f_death', death_age: 'fam_death_age', conditions: 'fam_conds' })[f as string] ?? fieldKey(f);

const condKey = (c: { kind: string; text?: string | null; onset_age?: number | null; onset_approx?: boolean; code_system?: string | null; code?: string | null }) =>
	JSON.stringify([c.kind, c.text?.trim() || null, c.onset_age ?? null, !!c.onset_approx, c.code_system ?? null, c.code ?? null]);

export function factsOf(m: Pick<FamilyMember, 'display_name' | 'sex_at_birth' | 'born_year' | 'death_age' | 'conditions'> & Partial<FamilyMember>): EditFacts {
	return {
		display_name: (m.display_name ?? '').trim(),
		sex_at_birth: m.sex_at_birth ?? '',
		born_date: m.born_date ?? (m.born_year != null ? String(m.born_year).padStart(4, '0') : ''),
		born_place: (m.born_place ?? '').trim(),
		death_date: m.death_date ?? '',
		death_age: m.death_age == null ? '' : String(m.death_age),
		death_place: (m.death_place ?? '').trim(),
		notes: (m.notes ?? '').trim(),
		conditions: JSON.stringify((m.conditions ?? []).map(condKey))
	};
}

export interface EditClash {
	field: EditField;
	/** What the relative held when the form opened. */
	before: string;
	mine: string;
	theirs: string;
}

/**
 * Compare a refused save with the version that won. `clashes` are the fields both people changed to
 * different values: the person chooses each one. A field only one of them changed keeps that change.
 */
export function compareEdits(before: EditFacts, mine: EditFacts, theirs: EditFacts): { clashes: EditClash[]; theirsOnly: EditField[]; mineOnly: EditField[] } {
	const clashes: EditClash[] = [];
	const theirsOnly: EditField[] = [];
	const mineOnly: EditField[] = [];
	for (const f of EDIT_FIELDS) {
		const iChanged = mine[f] !== before[f];
		const theyChanged = theirs[f] !== before[f];
		if (iChanged && theyChanged && mine[f] !== theirs[f]) clashes.push({ field: f, before: before[f], mine: mine[f], theirs: theirs[f] });
		else if (iChanged && !theyChanged) mineOnly.push(f);
		else if (theyChanged && !iChanged) theirsOnly.push(f);
	}
	return { clashes, theirsOnly, mineOnly };
}

/** The fields to save after a clash: theirs, with my other changes and my choice on each clash. */
export function mergeEdits(before: EditFacts, mine: EditFacts, theirs: EditFacts, keepMine: Partial<Record<EditField, boolean>>): EditFacts {
	const out = { ...theirs };
	for (const f of EDIT_FIELDS) {
		const iChanged = mine[f] !== before[f];
		const theyChanged = theirs[f] !== before[f];
		if (iChanged && (!theyChanged || keepMine[f])) out[f] = mine[f];
	}
	return out;
}

/** The draft keys that hold each edit field: a date is its year, month and day. */
export const EDIT_FIELD_KEYS: Record<EditField, readonly string[]> = {
	display_name: ['display_name'],
	sex_at_birth: ['sex_at_birth'],
	born_date: ['born_year', 'born_month', 'born_day'],
	born_place: ['born_place'],
	death_date: ['death_year', 'death_month', 'death_day'],
	death_age: ['death_age'],
	death_place: ['death_place'],
	notes: ['notes'],
	conditions: ['conditions']
};

const same = (a: unknown, b: unknown) => JSON.stringify(a ?? null) === JSON.stringify(b ?? null);

/**
 * The values to save after a clash, built on the version that won (`theirs`, a draft made from the
 * server's fresh record). Only what this person changed since the form opened (`mine` against
 * `before`) is laid on top; a field both changed takes their choice in `keepMine`. A value the clash
 * list does not compare (a sensitivity label, the relationship) is compared as it is: one this person
 * left alone keeps theirs, so nothing the form does not show is ever turned back.
 */
export function rebaseEdit<D extends Record<string, unknown>>(
	before: D,
	mine: D,
	theirs: D,
	facts: (d: D) => EditFacts,
	keepMine: Partial<Record<EditField, boolean>>
): D {
	const out = { ...theirs } as Record<string, unknown>;
	const fb = facts(before);
	const fm = facts(mine);
	const ft = facts(theirs);
	const covered = new Set<string>();
	for (const f of EDIT_FIELDS) {
		for (const k of EDIT_FIELD_KEYS[f]) covered.add(k);
		const iChanged = fm[f] !== fb[f];
		const theyChanged = ft[f] !== fb[f];
		if (iChanged && (!theyChanged || keepMine[f])) for (const k of EDIT_FIELD_KEYS[f]) out[k] = mine[k];
	}
	for (const k of Object.keys(theirs)) {
		if (!covered.has(k) && !same(mine[k], before[k])) out[k] = mine[k];
	}
	// plain copies: the caller assigns them into its own draft
	return JSON.parse(JSON.stringify(out)) as D;
}

/**
 * The `editor` of a request that shows a shared relative on another profile: only its creator decides
 * who else edits, so only the creator sends it, and only to grant. Anyone else leaves it out, which
 * keeps whatever right the profile's login already has.
 */
export const linkEditor = (creator: boolean, editor: boolean): true | undefined => (creator && editor ? true : undefined);

/** A value of an edit field as a person reads it in the clash list; `condName` words a catalog condition. */
export function editValueText(f: EditField, v: string, word: Word, locale: string, condName: (kind: string) => string = (k) => k): string {
	if (!v) return word('i2_mc_empty');
	if (f === 'born_date' || f === 'death_date') {
		const p = precisionOf(v);
		return p && p !== 'day' ? `${dateText(v, locale)} · ${word(`sa_prec_${p}`)}` : dateText(v, locale);
	}
	if (f === 'conditions') {
		const list = JSON.parse(v) as string[];
		return list.length ? list.map((k) => (JSON.parse(k) as [string, string | null])).map(([kind, text]) => text || condName(kind)).join(', ') : word('i2_mc_empty');
	}
	return v;
}
