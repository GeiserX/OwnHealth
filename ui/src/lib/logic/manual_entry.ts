// Entering records by hand (ManualEntry.svelte): the fields each kind asks for, the body a form sends,
// and the half-typed forms kept per kind while the person switches between kinds.
import { rangeAfterEdit } from './date_range.ts';
import { visitPeriod } from './visit.ts';

export type EntryKind = 'observation' | 'medication' | 'condition' | 'allergy' | 'immunization' | 'visit' | 'procedure' | 'smoking';
// a number input binds a number, or null when it is empty, so a field is not always text
export type FieldValue = string | number | null | undefined;
export type Fields = Record<string, FieldValue>;
/** One field of a form: [field, dict key, input type, required]. */
export type Field = [string, string, string, boolean];

// The fields each kind asks for, in order. Only what names the record is required: a person who does not
// know a date leaves it empty, so no date is ever made up.
export const FIELDS: Record<EntryKind, Field[]> = {
	observation: [['name', 'me_f_name', 'text', true], ['value', 'me_f_value', 'text', true], ['unit', 'me_f_unit', 'text', false], ['date', 'me_f_date', 'date', true], ['time', 'i2_a_time', 'time', false], ['lab', 'me_f_lab', 'text', false]],
	// medication (slice 3): what, how much, when it is taken, since when, who prescribed it and why
	medication: [
		['name', 'med_f_name', 'text', true],
		['strength', 'me_f_strength', 'text', false],
		['dose_text', 'me_f_dose', 'text', false],
		['schedule_text', 'med_f_schedule', 'text', false],
		['started', 'me_f_start_lbl', 'date', false],
		['stopped', 'me_f_stop_lbl', 'date', false],
		['prescriber', 'med_f_prescriber', 'text', false],
		['reason_text', 'med_f_reason', 'text', false]
	],
	condition: [['text', 'me_f_cond', 'text', true], ['onset', 'me_f_onset', 'date', false], ['abatement', 'me_f_abate', 'date', false]],
	allergy: [['substance', 'me_f_subst', 'text', true], ['reaction_text', 'me_f_reaction', 'text', false]],
	immunization: [['vaccine', 'me_f_vaccine', 'text', true], ['occurred', 'me_f_occurred', 'date', false], ['dose_number', 'me_f_dosen', 'number', false]],
	// visit (slice 6): the day it happened, why, and where; it goes on the timeline on that day. What to
	// prepare and what came of it are optional, beside its status (#419).
	visit: [
		['period_start', 'tl_f_day', 'date', true],
		['reason_text', 'tl_f_reason', 'text', false],
		['provider_name', 'tl_f_provider', 'text', false],
		['prep', 'tl_f_prep', 'text', false],
		['outcome', 'tl_f_outcome', 'text', false]
	],
	// a procedure or an operation: what was done, and the day when it is known
	procedure: [['text', 'me_f_proc', 'text', true], ['performed', 'me_f_occurred', 'date', false]],
	// smoking status (slice 20): one answer and the day it was true; the risk calculators read it
	smoking: [['date', 'me_f_date', 'date', true]]
};

/**
 * The choices a condition or an allergy form offers besides its fields: each a field and its options as
 * [form value, dict key]. A diagnosis is active, resolved or inactive, and confirmed, confirmed by a doctor or suspected. An allergy is
 * confirmed or suspected, and its severity is low, high or not known (or not said: no button pressed).
 */
export const CHOICES: Partial<Record<EntryKind, { field: string; label: string; options: [string, string][]; optional?: boolean }[]>> = {
	condition: [
		{ field: 'clinical_status', label: 'me_f_cstatus', options: [['active', 'me_cs_active'], ['resolved', 'me_cs_resolved'], ['inactive', 'me_cs_inactive']] },
		{ field: 'verification_choice', label: 'me_f_verif', options: [['confirmed', 'me_vs_cond_generic'], ['doctor-confirmed', 'me_vs_cond_confirmed'], ['provisional', 'me_vs_suspected']] }
	],
	allergy: [
		{ field: 'verification_choice', label: 'me_f_verif', options: [['confirmed', 'me_vs_allergy_generic'], ['doctor-confirmed', 'me_vs_allergy_confirmed'], ['unconfirmed', 'me_vs_suspected']] },
		{ field: 'criticality', label: 'me_f_crit', options: [['low', 'me_crit_low'], ['high', 'me_crit_high'], ['unable-to-assess', 'me_crit_unknown']], optional: true }
	],
	// a visit is planned, took place or was cancelled; not said when no button is pressed
	visit: [
		{ field: 'visit_status', label: 'tl_f_status', options: [['planned', 'tl_vs_planned'], ['completed', 'tl_vs_completed'], ['cancelled', 'tl_vs_cancelled']], optional: true }
	]
};
/** The form starts with generic confirmation. A doctor confirmation requires an explicit choice. */
export const FRESH_CHOICES: Partial<Record<EntryKind, Fields>> = {
	condition: { clinical_status: 'active', verification_choice: 'confirmed' },
	allergy: { verification_choice: 'confirmed' }
};
// FHIR condition-clinical: the states that are still going on, and the ones that are over for now
const OVER = ['resolved', 'inactive', 'remission'];
const DATED_STATUS: Readonly<Record<string, string>> = {
	active: 'me_cs_active',
	recurrence: 'me_l_recurrence',
	relapse: 'me_l_relapse',
	inactive: 'me_l_inactive',
	remission: 'me_l_remission',
	resolved: 'me_l_resolved_dated'
};

/**
 * The status words of a stored condition or allergy for the line under its name, as dict keys with an
 * optional date: a condition that is over with no end date says the date is unknown, and a diagnosis or an
 * allergy nobody confirmed says so (`mark`: shown apart, so it never reads like a confirmed one).
 */
export function statusParts(kind: string, d: Record<string, unknown>): { k: string; d?: string; mark?: boolean }[] {
	const s = (k: string) => (typeof d[k] === 'string' && d[k] ? (d[k] as string) : null);
	const out: { k: string; d?: string; mark?: boolean }[] = [];
	const verification = s('verification_status');
	if (kind === 'condition') {
		const status = s('clinical_status');
		const end = s('abatement');
		if (status && end && Object.hasOwn(DATED_STATUS, status)) out.push({ k: DATED_STATUS[status] });
		else if (status && (OVER.includes(status) || status === 'recurrence' || status === 'relapse')) out.push({ k: `me_l_${status}` });
		if (end) out.push({ k: 'me_f_abate', d: end });
		if (verification === 'confirmed') out.push({ k: d.doctor_confirmed === true ? 'me_vs_cond_confirmed' : 'me_l_cond_confirmed' });
		if (verification && ['provisional', 'unconfirmed', 'differential'].includes(verification)) out.push({ k: 'me_l_suspected', mark: true });
	}
	if (kind === 'allergy') {
		const status = s('clinical_status');
		if (status === 'inactive') out.push({ k: 'me_l_allergy_inactive' });
		else if (status === 'resolved') out.push({ k: 'me_l_allergy_resolved' });
		const crit = s('criticality');
		if (crit && ['low', 'high', 'unable-to-assess'].includes(crit)) out.push({ k: crit === 'unable-to-assess' ? 'me_l_crit_unknown' : `me_l_crit_${crit}` });
		if (verification === 'confirmed') out.push({ k: d.doctor_confirmed === true ? 'me_vs_allergy_confirmed' : 'me_l_allergy_confirmed' });
		if (verification === 'unconfirmed' || verification === 'presumed') out.push({ k: 'me_l_suspected', mark: true });
	}
	if (verification === 'refuted') out.push({ k: 'me_l_refuted', mark: true });
	if (verification === 'entered-in-error') out.push({ k: 'me_l_error', mark: true });
	return out;
}

/** A field as trimmed text, or null when it is empty. A number is read as text first, so 0 is "0". */
export const fieldText = (v: FieldValue) => String(v ?? '').trim() || null;
const val = (f: Fields, k: string) => fieldText(f[k]);

/**
 * The "no longer taken" box of a medicine. Checked with no end date, the end becomes today; unchecked,
 * only that filled-in day goes again, so a day the person typed stays. `filled` is the day the box
 * filled in last time (null when it filled in none); the answer is the day it fills in now.
 */
export function toggleNoLonger(f: Fields, checked: boolean, today: string, filled: string | null): string | null {
	f.no_longer = checked ? '1' : '';
	if (checked) {
		if (val(f, 'stopped')) return null;
		f.stopped = today;
		return today;
	}
	if (filled != null && val(f, 'stopped') === filled) f.stopped = '';
	return null;
}

/** The form sends a visit day at noon UTC. Use the same calendar day as the server. */
export function visitDayMax(status: FieldValue, now = new Date()): string | undefined {
	return status === 'planned' ? undefined : now.toISOString().slice(0, 10);
}

/** Leave an unchanged future end date valid when correcting an existing diagnosis. */
export function conditionEndMax(end: FieldValue, today: string, storedEnd?: unknown): string | undefined {
	return typeof storedEnd === 'string' && storedEnd > today && end === storedEnd ? undefined : today;
}

/**
 * A correction keeps the stored status if the checkbox and end date are unchanged. Otherwise, a
 * checked box or a past end date means stopped. A remaining hold stays on hold.
 */
export function medStatus(f: Fields, today: string, stored?: Record<string, unknown>): 'active' | 'stopped' | 'on_hold' {
	const stopped = val(f, 'stopped');
	const noLonger = f.no_longer === '1';
	const status = stored?.med_status;
	if (
		(status === 'active' || status === 'stopped' || status === 'on_hold') &&
		noLonger === (status === 'stopped') &&
		stopped === (stored?.stopped ?? null)
	) return status;
	if (noLonger || (stopped != null && stopped <= today)) return 'stopped';
	return f.held === '1' ? 'on_hold' : 'active';
}

/**
 * Ask once typing has stopped for `delay` ms, and hand over the answer (null when it failed). The returned
 * function calls the question off: an answer already on its way is dropped, so a slow one for an earlier
 * name never replaces or clears what the current name got.
 */
export function askLater<T>(ask: () => Promise<T>, answer: (found: T | null) => void, delay = 350): () => void {
	let live = true;
	const say = (found: T | null) => {
		if (live) answer(found);
	};
	const timer = setTimeout(() => void ask().then(say, () => say(null)), delay);
	return () => {
		live = false;
		clearTimeout(timer);
	};
}

/** The days a structured schedule names, in week order (the server's WEEKDAYS). */
export const WEEKDAYS = ['mon', 'tue', 'wed', 'thu', 'fri', 'sat', 'sun'] as const;

/**
 * A medicine's structured schedule from the form: the days pressed, in week order, and the times typed
 * as HH:MM ("8:00" becomes "08:00"), each once and sorted. Nothing pressed or typed sends null. A time
 * that is not HH:MM is sent as typed, so the server's check names it instead of the form dropping it.
 */
export function scheduleOf(f: Fields): { days: string[]; times: string[] } | null {
	const days = WEEKDAYS.filter((d) => String(f.sched_days ?? '').split(',').includes(d));
	const times = [...new Set(String(f.sched_times ?? '').split(/[\s,;]+/).filter(Boolean).map((x) => (/^\d:\d\d$/.test(x) ? '0' + x : x)))].sort();
	return days.length || times.length ? { days, times } : null;
}

/** A stored schedule as one line: "Mon, Wed · 08:00, 20:00", or null when there is none. */
export function scheduleLine(sched: unknown, t: (k: string) => string): string | null {
	const v = sched as { days?: unknown; times?: unknown } | null | undefined;
	const days = Array.isArray(v?.days) ? v.days.map((d) => t('med_day_' + d)).join(', ') : '';
	const times = Array.isArray(v?.times) ? v.times.join(', ') : '';
	return [days, times].filter(Boolean).join(' · ') || null;
}

/** Press or release one day of a schedule. */
export function toggleDay(f: Fields, day: string): void {
	const on = new Set(String(f.sched_days ?? '').split(',').filter(Boolean));
	if (on.has(day)) on.delete(day);
	else on.add(day);
	f.sched_days = WEEKDAYS.filter((d) => on.has(d)).join(',');
}

/**
 * The body a record form sends: every field of its kind, an empty one as null. A medicine adds its status
 * and its type; a condition its clinical status and whether a doctor confirmed it; an allergy whether it is
 * confirmed and how severe it is; a visit its period (a correction on the same day keeps the
 * stored start, visitPeriod).
 */
export function recordBody(kind: EntryKind, f: Fields, today: string, stored?: Record<string, unknown>): Record<string, unknown> {
	const out: Record<string, unknown> = {};
	for (const [k, , type] of FIELDS[kind]) out[k] = type === 'number' ? (val(f, k) ? Number(val(f, k)) : null) : val(f, k);
	if (kind === 'medication') {
		out.med_status = medStatus(f, today, stored);
		out.kind = f.kind === 'supplement' ? 'supplement' : 'medication';
		out.schedule = scheduleOf(f);
	}
	if (kind === 'condition') {
		const status = typeof f.clinical_status === 'string' && f.clinical_status === stored?.clinical_status
			? f.clinical_status
			: val(f, 'clinical_status') ?? 'active';
		out.clinical_status = status;
		// Choosing Active clears the end in the form. An already active diagnosis can still
		// have a stored end to correct. Only a new Active choice overrides that edit.
		const dates = rangeAfterEdit(
			{ start: stored?.onset, end: stored?.abatement },
			{ start: 'onset' in f ? out.onset : undefined, end: 'abatement' in f ? out.abatement : undefined }
		);
		out.onset = dates.start ?? null;
		out.abatement = status === 'active' && stored?.clinical_status !== status ? null : dates.end ?? null;
	}
	if (kind === 'condition' || kind === 'allergy') {
		// a stored status the form does not offer is kept as it was (a correction merges the stored record)
		const verification = f.verification_choice;
		if (verification) {
			out.verification_status = verification === 'doctor-confirmed' ? 'confirmed' : verification;
			if (out.verification_status === 'confirmed') out.doctor_confirmed = verification === 'doctor-confirmed';
		}
	}
	if (kind === 'allergy') out.criticality = val(f, 'criticality');
	if (kind === 'visit') {
		Object.assign(out, visitPeriod(val(f, 'period_start'), stored));
		out.visit_status = val(f, 'visit_status');
	}
	return out;
}

/** What a stored medicine says about its drug besides its name: the codes and the ingredient. */
export function savedIdentity(stored: Record<string, unknown> | undefined): string[] {
	const others = Array.isArray(stored?.codes) ? stored.codes.map((c) => (c as { code?: unknown })?.code) : [];
	return [...new Set([stored?.code, stored?.ingredient, ...others].filter(Boolean).map(String))];
}

/**
 * Whether a correction gives another name to a medicine with a saved code or ingredient. These may then be
 * another drug's, and the checks read them before the name, so the form asks before it keeps them.
 */
export function renamedIdentified(stored: Record<string, unknown> | undefined, name: string): boolean {
	return savedIdentity(stored).length > 0 && name.trim() !== String(stored?.name ?? '').trim();
}

/**
 * What a medicine form sends over the stored codes and ingredient: the drug table's match when the person
 * takes it; none of them when the name changed and the person did not keep them; else nothing, so they stay.
 * The codes the source sent and the ingredient go with the old code, because they name the old drug too.
 */
export function medicineCode(
	stored: Record<string, unknown> | undefined,
	name: string,
	match: { code_system: string; code: string } | null,
	keepSaved: boolean
): { code_system?: string | null; code?: string | null; codes?: null; ingredient?: null } {
	const old = renamedIdentified(stored, name) ? { codes: null, ingredient: null } : {};
	if (match) return { ...old, code_system: match.code_system, code: match.code };
	return 'codes' in old && !keepSaved ? { ...old, code_system: null, code: null } : {};
}

/** A form's fields from a stored record: its values as text, and for a medicine its type and whether it is stopped or on hold. */
export function fieldsOf(kind: EntryKind, detail: Record<string, unknown>): Fields {
	const out: Fields = Object.fromEntries(
		// a visit's day is the date part of its start
		FIELDS[kind].map(([f]) => [f, detail[f] == null ? '' : f === 'period_start' ? String(detail[f]).slice(0, 10) : String(detail[f])])
	);
	if (kind === 'medication') {
		out.kind = String(detail.kind ?? 'medication');
		out.no_longer = detail.med_status === 'stopped' ? '1' : '';
		out.held = detail.med_status === 'on_hold' ? '1' : '';
		const sched = detail.schedule as { days?: string[]; times?: string[] } | null | undefined;
		out.sched_days = (sched?.days ?? []).join(',');
		out.sched_times = (sched?.times ?? []).join(', ');
	}
	for (const { field, options } of CHOICES[kind] ?? []) {
		if (field === 'verification_choice') {
			// The doctor option represents an attestation, separate from the stored verification code.
			const status = detail.verification_status;
			out[field] = status === 'confirmed' && detail.doctor_confirmed === true
				? 'doctor-confirmed'
				: options.find(([value]) => value !== 'doctor-confirmed' && value === status)?.[0] ?? '';
		} else {
			out[field] = detail[field] == null ? '' : String(detail[field]);
		}
	}
	return out;
}

function hasEdits(fields: Fields, baseline: Fields): boolean {
	return Object.keys({ ...baseline, ...fields }).some((key) => val(fields, key) !== val(baseline, key));
}

/** Keep fields edited during the request on top of the baseline for the next entry. */
export function draftAfterSave(submitted: Fields, typed: Fields, baseline: Fields): Fields | undefined {
	const draft = { ...baseline };
	let rangeEdited = false;
	for (const key of Object.keys({ ...submitted, ...typed })) {
		if (val(typed, key) !== val(submitted, key)) {
			draft[key] = typed[key];
			// a range bound or text typed during the save, not one cleared
			if (key !== 'ref_mode' && key.startsWith('ref_') && val(typed, key)) rangeEdited = true;
		}
	}
	// a range typed during the save keeps the mode it was typed in, even when that mode did not change
	if (rangeEdited && 'ref_mode' in typed) draft.ref_mode = typed.ref_mode;
	return hasEdits(draft, baseline) ? draft : undefined;
}

/** The first kind with edits relative to its initial or post-save fields, if any. */
export function pendingKind(drafts: Partial<Record<EntryKind, Fields>>, kinds: EntryKind[], baseline: (k: EntryKind) => Fields): EntryKind | undefined {
	return kinds.find((k) => {
		const draft = drafts[k];
		return draft && hasEdits(draft, baseline(k));
	});
}

/** Keep unsaved edits for the kind being left, then restore the next kind's draft or baseline fields. */
export function switchKind(drafts: Partial<Record<EntryKind, Fields>>, from: EntryKind, typed: Fields, to: EntryKind, baseline: (k: EntryKind) => Fields): Fields {
	if (hasEdits(typed, baseline(from))) drafts[from] = typed;
	else delete drafts[from];
	return drafts[to] ?? baseline(to);
}

/**
 * Build the `effective_at` string a manual observation sends: a plain ISO calendar date when no
 * time of day was entered (date-only), or an RFC 3339 timestamp with the entered local date, time
 * and UTC offset when a time of day was entered. A nonexistent local time returns null.
 */
export function observationEffectiveAt(date: string, time: string | null | undefined, offsetMinutes?: number): string | null {
	const t = time?.trim() ?? '';
	if (!t) return date;
	const parts = t.split(':');
	const hh = (parts[0] ?? '00').padStart(2, '0');
	const mm = (parts[1] ?? '00').padStart(2, '0');
	const ss = (parts[2] ?? '00').slice(0, 2).padStart(2, '0');
	let mins = offsetMinutes;
	if (mins === undefined) {
		const [year, month, day] = date.split('-').map(Number);
		const local = new Date(date + 'T' + hh + ':' + mm + ':' + ss);
		if (
			local.getFullYear() !== year || local.getMonth() + 1 !== month || local.getDate() !== day ||
			local.getHours() !== Number(hh) || local.getMinutes() !== Number(mm) || local.getSeconds() !== Number(ss)
		) return null;
		mins = -local.getTimezoneOffset();
	}
	const sign = mins < 0 ? '-' : '+';
	const abs = Math.abs(Math.trunc(mins));
	const oh = String(Math.floor(abs / 60)).padStart(2, '0');
	const om = String(abs % 60).padStart(2, '0');
	return `${date}T${hh}:${mm}:${ss}${sign}${oh}:${om}`;
}

export type Comparator = '<' | '<=' | '>' | '>=' ;

export function normalizeComparator(s: string | null | undefined): Comparator | null {
	switch (s?.trim()) {
		case '<': return '<';
		case '<=' : case '=<' : case '≤': return '<=' ;
		case '>': return '>';
		case '>=' : case '=>' : case '≥': return '>=' ;
		default: return null;
	}
}

export function displayComparator(c: string | null | undefined): string {
	switch (normalizeComparator(c)) {
		case '<': return '<';
		case '<=' : return '≤';
		case '>': return '>';
		case '>=' : return '≥';
		default: return '';
	}
}

export const MANUAL_RESULT_MAX_LENGTH = 100;

const WHITESPACE = /\p{White_Space}/u;

function trimEdges(s: string, member: (c: string) => boolean): string {
	let start = 0;
	let end = s.length;
	while (start < end && member(s[start])) start++;
	while (end > start && member(s[end - 1])) end--;
	return s.slice(start, end);
}

function trimSpace(s: string): string {
	return trimEdges(s, (c) => WHITESPACE.test(c));
}

function foldResult(s: string): string {
	return trimSpace(s.normalize('NFD').replace(/\p{M}/gu, '').toLowerCase().replace(/\p{White_Space}+/gu, ' '));
}

function foldWord(s: string): string {
	const text = trimEdges(foldResult(s), (c) => ' .:*'.includes(c));
	return trimEdges(text, (c) => '() '.includes(c));
}

const QUALITATIVE_WORDS = new Set([
	'negativo', 'negativa', 'negatiu', 'negative', 'negativ', 'negatif', 'neg', '-',
	'no reactivo', 'no reactiva', 'non-reactive', 'nonreactive', 'non reactive',
	'nicht reaktiv', 'non reactif', 'no reactiu', 'non reattivo', 'non reattiva',
	'nao reativo', 'nao reativa',
	'positivo', 'positiva', 'positiu', 'positive', 'positiv', 'positif', 'pos',
	'+', '++', '+++', '++++',
	'reactivo', 'reactiva', 'reactive', 'reaktiv', 'reactif', 'reactiu',
	'reattivo', 'reattiva', 'reativo', 'reativa',
	'detectado', 'detectable', 'detected', 'nachweisbar', 'detecte', 'detectat',
	'rilevato', 'detetado', 'presente', 'present',
	'indetectable', 'indetetavel', 'indetectavel', 'no detectado', 'no detectable',
	'no detectat', 'not detected', 'undetectable', 'nicht nachweisbar', 'non detecte',
	'non rilevato', 'non rilevabile', 'nao detetado', 'nao detectado',
	'absence', 'absent', 'ausencia', 'ausente', 'assente',
	'trazas', 'indicios', 'trace', 'traces', 'spuren', 'tracce', 'vestigios', 'tracos'
]);

const BARE_TITRE_RE = /^(<=|>=|=<|=>|≤|≥|<|>|=)? *1 *[/∶:] *([1-9]\d*)$/;
const LABELLED_TITRE_RE = /^([\p{L} -]+?) *:? *(\()? *(<=|>=|=<|=>|≤|≥|<|>|=)? *1 *[/∶:] *([1-9]\d*) *(\))?$/u;
const TITRE_FLAG_TAIL = / *(?:\*+|[↑↓]|\([hl+-]\)|\b[hl]\b) *$/;
const NON_TITRE_WORDS = new Set(['-', 'trazas', 'indicios', 'trace', 'traces', 'spuren', 'tracce', 'vestigios', 'tracos']);
const CMP_PREFIX_RE = /^(<=|>=|=<|=>|≤|≥|<|>)([\s\S]*)$/;
const TITRE_VALUE_RE = /(?:(?:<=|>=|=<|=>|≤|≥|<|>|=)\p{White_Space}*)?(1\p{White_Space}*[/∶:]\p{White_Space}*[1-9]\d*)/u;
const MANUAL_NUM_RE = /^[+-−]?(?:\d+(?:[.,]\d*)?|[.,]\d+)$/;
const TEXT_RANGE_NUM_SRC = '[+-−]?(?:\\d+(?:[.,]\\d+)?|[.,]\\d+)';
const TEXT_RANGE_ONE_RE = new RegExp('^(<=|>=|=<|=>|≤|≥|<|>)\\p{White_Space}*(' + TEXT_RANGE_NUM_SRC + ')$', 'u');
const TEXT_RANGE_SPAN_RE = new RegExp('^(' + TEXT_RANGE_NUM_SRC + ')\\p{White_Space}*(?:-|–|—)\\p{White_Space}*(' + TEXT_RANGE_NUM_SRC + ')$', 'u');

function manualDecimal(raw: string): string | null {
	const text = trimSpace(raw);
	if (!MANUAL_NUM_RE.test(text)) return null;
	const normalized = text.replace(/^\+/, '').replace('−', '-').replace(',', '.');
	const [whole, fraction = ''] = normalized.split('.');
	const digits = whole.replace('-', '') + fraction;
	if (fraction.length > 28 || BigInt(digits) > 79228162514264337593543950335n) return null;
	return normalized.endsWith('.') ? whole : normalized;
}

function decimalOrder(low: string, high: string): boolean {
	const scale = Math.max(low.split('.')[1]?.length ?? 0, high.split('.')[1]?.length ?? 0);
	const scaled = (s: string) => {
		const [whole, fraction = ''] = s.split('.');
		return BigInt(whole + fraction.padEnd(scale, '0'));
	};
	return scaled(low) < scaled(high);
}

function fitsTitreDenominator(den: string): boolean {
	const max = '18446744073709551615';
	return den.length < max.length || (den.length === max.length && den <= max);
}

function parseTitreUi(raw: string): { labelled: boolean; operator: string | undefined } | null {
	const f = trimSpace(foldResult(raw).replace(TITRE_FLAG_TAIL, ''));
	const bare = BARE_TITRE_RE.exec(f);
	if (bare && fitsTitreDenominator(bare[2])) return { labelled: false, operator: bare[1] };
	const lab = LABELLED_TITRE_RE.exec(f);
	if (lab && Boolean(lab[2]) === Boolean(lab[5]) && fitsTitreDenominator(lab[4])) {
		const label = lab[1].trim();
		if (QUALITATIVE_WORDS.has(label) && !NON_TITRE_WORDS.has(label)) {
			return { labelled: true, operator: lab[3] };
		}
	}
	return null;
}

/** The comparator typed into the value box, including inside a labelled titre. */
export function inlineComparator(raw: string): Comparator | null {
	if (raw.length > MANUAL_RESULT_MAX_LENGTH) return null;
	const v = trimSpace(raw);
	const titre = parseTitreUi(v);
	if (titre) return normalizeComparator(titre.operator);
	return normalizeComparator(CMP_PREFIX_RE.exec(v)?.[1]);
}

/** Remove the typed comparator before a selector change, keeping the titre label and flag. */
export function stripInlineComparator(raw: string): string {
	if (raw.length > MANUAL_RESULT_MAX_LENGTH) return raw;
	const v = trimSpace(raw);
	if (parseTitreUi(v)?.operator) return v.replace(TITRE_VALUE_RE, '$1');
	const m = CMP_PREFIX_RE.exec(v);
	return m ? trimSpace(m[2]) : raw;
}

/** A labelled titre carries the selector's operator next to the dilution in the printed text. */
export function applyLabelledTitreComparator(raw: string, comparator: Comparator): string | null {
	if (raw.length > MANUAL_RESULT_MAX_LENGTH || !parseTitreUi(raw)?.labelled) return null;
	return raw.replace(TITRE_VALUE_RE, (_match, dilution: string) => comparator + dilution);
}

export type ParsedManualValue =
	| { kind: 'number'; value: string; comparator: Comparator | null }
	| { kind: 'qualitative'; text: string }
	| { kind: 'titre'; text: string; comparator: Comparator | null };

/** A correction's choice to clear the range, read once when it is sent: the request asks for it and
 * the answer is judged against it, whatever the checkbox says by the time the answer lands. */
export function rangeClearing(clear: boolean): {
	field: { clear_range?: true };
	kept: (saved: { range_cleared?: boolean }) => boolean;
} {
	return {
		field: clear ? { clear_range: true } : {},
		// a server that does not know `clear_range` saves the correction and keeps the range
		kept: (saved) => clear && saved.range_cleared !== true
	};
}

/** Whether the server refused a correction or a withdrawal because the value is no longer the current
 * version: someone else, or a new judgement of the stored results, replaced or withdrew it while the
 * form was open (409 `conflict`). Nothing was saved. */
export function changedMeanwhile(e: unknown): boolean {
	const x = e as { status?: unknown; code?: unknown } | null;
	return x?.status === 409 && x.code === 'conflict';
}

/** Seed a correction in the manual grammar. A report can use grouping commas ("5,000"),
 * while a manual comma is always decimal. Preserve exact digits when they already agree with
 * the reported number, and never send grouping separators or an exponent to the manual parser. */
export function correctionValue(value: number | null, comparator: Comparator | null | undefined, printed: string): string {
	if (value == null) return printed;
	const parsed = parseManualValue(printed);
	const digits = parsed?.kind === 'number' && Number(parsed.value) === value
		? parsed.value
		: value.toLocaleString('en-US', { useGrouping: false, maximumSignificantDigits: 21 });
	return (comparator ?? '') + digits;
}

/**
 * The lab a value correction sends: the lab typed in the form when it differs from the stored one, else
 * nothing, so the server keeps the stored lab. An emptied field also sends nothing: a correction keeps
 * the lab it does not name.
 */
export function correctionLab(typed: string, stored: string | null | undefined): string | undefined {
	const lab = trimSpace(typed);
	return lab && lab !== trimSpace(stored ?? '') ? lab : undefined;
}

/** The value a manual observation sends: a number as typed (trimmed), so the stored printed value is what the person saw; its comparator travels apart. */
export function manualValueToSend(raw: string, parsed: ParsedManualValue): string {
	return parsed.kind === 'number' ? trimSpace(raw) : raw;
}

/**
 * Parse a hand-entered observation value: a number (with optional inline or separate comparator),
 * a qualitative word in any shipped UI language, or a serology titre (`1/160`, `<1/80`, `Positivo 1/320`).
 */
export function parseManualValue(raw: string, selectedCmp?: Comparator | null): ParsedManualValue | null {
	if (raw.length > MANUAL_RESULT_MAX_LENGTH) return null;
	const v = trimSpace(raw);
	if (!v) return null;
	const extCmp = normalizeComparator(selectedCmp);
	if (QUALITATIVE_WORDS.has(foldWord(v))) {
		if (extCmp) return null;
		return { kind: 'qualitative', text: v };
	}
	const titre = parseTitreUi(v);
	if (titre) {
		const inlineCmp = normalizeComparator(titre.operator);
		if (extCmp && (titre.operator === '=' || (titre.labelled && !inlineCmp))) return null;
		if (inlineCmp && extCmp && inlineCmp !== extCmp) return null;
		const cmp = inlineCmp ?? extCmp;
		const text = !inlineCmp && extCmp ? extCmp + v : v;
		return { kind: 'titre', text, comparator: cmp };
	}
	const m = CMP_PREFIX_RE.exec(v);
	const inlineCmp = m ? normalizeComparator(m[1]) : null;
	const rest = m ? trimSpace(m[2]) : v;
	const dec = manualDecimal(rest);
	if (dec == null) return null;
	if (inlineCmp && extCmp && inlineCmp !== extCmp) return null;
	return { kind: 'number', value: dec, comparator: inlineCmp ?? extCmp };
}

export type RefRangeCheck =
	| { ok: true; ref_low: string | null; ref_high: string | null; ref_text: string | null }
	| { ok: false; errKey: 'err_decimal' | 'err_ref_order' | 'err_ref_text'; field: 'ref_low' | 'ref_high' | 'ref_bounds' | 'ref_text' };

export function validateRefRange(
	mode: 'number' | 'text',
	lowRaw: string,
	highRaw: string,
	textRaw: string,
	isTextResult = false
): RefRangeCheck {
	if (mode === 'text') {
		if (textRaw.length > MANUAL_RESULT_MAX_LENGTH) {
			return { ok: false, errKey: 'err_ref_text', field: 'ref_text' };
		}
		const t = trimSpace(textRaw);
		if (!t) return { ok: true, ref_low: null, ref_high: null, ref_text: null };
		if (QUALITATIVE_WORDS.has(foldWord(t)) || parseTitreUi(t) != null) {
			return { ok: true, ref_low: null, ref_high: null, ref_text: t };
		}
		if (!isTextResult) {
			const one = TEXT_RANGE_ONE_RE.exec(t);
			if (one && manualDecimal(one[2]) != null) {
				return { ok: true, ref_low: null, ref_high: null, ref_text: t };
			}
			const span = TEXT_RANGE_SPAN_RE.exec(t);
			if (span) {
				const lo = manualDecimal(span[1]);
				const hi = manualDecimal(span[2]);
				if (lo != null && hi != null) {
					if (!decimalOrder(lo, hi)) return { ok: false, errKey: 'err_ref_order', field: 'ref_text' };
					return { ok: true, ref_low: null, ref_high: null, ref_text: t };
				}
			}
		}
		return { ok: false, errKey: 'err_ref_text', field: 'ref_text' };
	}
	const loStr = lowRaw.trim();
	const hiStr = highRaw.trim();
	const lo = loStr ? manualDecimal(loStr) : null;
	if (loStr && lo == null) return { ok: false, errKey: 'err_decimal', field: 'ref_low' };
	const hi = hiStr ? manualDecimal(hiStr) : null;
	if (hiStr && hi == null) return { ok: false, errKey: 'err_decimal', field: 'ref_high' };
	if (lo != null && hi != null && !decimalOrder(lo, hi)) {
		return { ok: false, errKey: 'err_ref_order', field: 'ref_bounds' };
	}
	return { ok: true, ref_low: lo, ref_high: hi, ref_text: null };
}
