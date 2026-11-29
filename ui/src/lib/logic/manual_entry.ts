// Entering records by hand (ManualEntry.svelte): the fields each kind asks for, the body a form sends,
// and the half-typed forms kept per kind while the person switches between kinds.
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
	observation: [['name', 'me_f_name', 'text', true], ['value', 'me_f_value', 'text', true], ['unit', 'me_f_unit', 'text', false], ['date', 'me_f_date', 'date', true]],
	// medication (slice 3): what, how much, when it is taken, since when, who prescribed it and why
	medication: [
		['name', 'med_f_name', 'text', true],
		['strength', 'me_f_strength', 'text', false],
		['dose_text', 'me_f_dose', 'text', false],
		['schedule_text', 'med_f_schedule', 'text', false],
		['started', 'me_f_start', 'date', false],
		['stopped', 'me_f_stop', 'date', false],
		['prescriber', 'med_f_prescriber', 'text', false],
		['reason_text', 'med_f_reason', 'text', false]
	],
	condition: [['text', 'me_f_cond', 'text', true], ['onset', 'me_f_onset', 'date', false], ['abatement', 'me_f_abate', 'date', false]],
	allergy: [['substance', 'me_f_subst', 'text', true], ['reaction_text', 'me_f_reaction', 'text', false]],
	immunization: [['vaccine', 'me_f_vaccine', 'text', true], ['occurred', 'me_f_occurred', 'date', false], ['dose_number', 'me_f_dosen', 'number', false]],
	// visit (slice 6): the day it happened, why, and where; it goes on the timeline on that day
	visit: [['period_start', 'tl_f_day', 'date', true], ['reason_text', 'tl_f_reason', 'text', false], ['provider_name', 'tl_f_provider', 'text', false]],
	// a procedure or an operation: what was done, and the day when it is known
	procedure: [['text', 'me_f_proc', 'text', true], ['performed', 'me_f_occurred', 'date', false]],
	// smoking status (slice 20): one answer and the day it was true; the risk calculators read it
	smoking: [['date', 'me_f_date', 'date', true]]
};

/** A field as trimmed text, or null when it is empty. A number is read as text first, so 0 is "0". */
export const fieldText = (v: FieldValue) => String(v ?? '').trim() || null;
const val = (f: Fields, k: string) => fieldText(f[k]);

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
 * The body a record form sends: every field of its kind, an empty one as null. A medicine adds its status
 * and its type; a condition its clinical status; a visit its period (a correction on the same day keeps the
 * stored start, visitPeriod).
 */
export function recordBody(kind: EntryKind, f: Fields, today: string, stored?: Record<string, unknown>): Record<string, unknown> {
	const out: Record<string, unknown> = {};
	for (const [k, , type] of FIELDS[kind]) out[k] = type === 'number' ? (val(f, k) ? Number(val(f, k)) : null) : val(f, k);
	if (kind === 'medication') {
		out.med_status = medStatus(f, today, stored);
		out.kind = f.kind === 'supplement' ? 'supplement' : 'medication';
	}
	if (kind === 'condition') out.clinical_status = val(f, 'abatement') ? 'resolved' : 'active';
	if (kind === 'visit') Object.assign(out, visitPeriod(val(f, 'period_start'), stored));
	return out;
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
	}
	return out;
}

function hasEdits(fields: Fields, baseline: Fields): boolean {
	return Object.keys({ ...baseline, ...fields }).some((key) => val(fields, key) !== val(baseline, key));
}

/** Keep fields edited during the request on top of the baseline for the next entry. */
export function draftAfterSave(submitted: Fields, typed: Fields, baseline: Fields): Fields | undefined {
	const draft = { ...baseline };
	for (const key of Object.keys({ ...submitted, ...typed })) {
		if (val(typed, key) !== val(submitted, key)) draft[key] = typed[key];
	}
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
