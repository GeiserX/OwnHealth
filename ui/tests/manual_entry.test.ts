// Entering records by hand: no date is made up, a medicine can be marked as no longer taken without an
// end date, a procedure has its own form, and a half-typed form survives a switch of kind.
import { LANGS } from '../src/lib/i18n/langs.ts';
import { test } from 'node:test';
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { CHOICES, FIELDS, FRESH_CHOICES, MANUAL_RESULT_MAX_LENGTH, applyLabelledTitreComparator, askLater, changedMeanwhile, conditionEndMax, correctionLab, correctionValue, rangeClearing, displayComparator, draftAfterSave, fieldText, fieldsOf, manualValueToSend, medStatus, observationEffectiveAt, inlineComparator, parseManualValue, stripInlineComparator, pendingKind, recordBody, statusParts, switchKind, validateRefRange, type EntryKind, type Fields, toggleNoLonger, scheduleOf, scheduleLine, toggleDay, visitDayMax } from '../src/lib/logic/manual_entry.ts';
import { courseDates, historyGroups, medicationState, type MedRecord } from '../src/lib/logic/meds.ts';
import * as entry from '../src/lib/logic/manual_entry.ts';

import { tableOf, type Lang } from '../src/lib/i18n/langs.ts';

const today = '2026-11-10';
const required = (k: EntryKind) => FIELDS[k].filter(([, , , req]) => req).map(([f]) => f);

test('a medicine asks only for its name: since and until may stay empty', () => {
	assert.deepEqual(required('medication'), ['name']);
	const body = recordBody('medication', { kind: 'supplement', name: 'Vitamin D3', started: '', stopped: '' }, today);
	assert.equal(body.started, null, 'an unknown start is sent as null, never as today');
	assert.equal(body.stopped, null);
	assert.equal(body.med_status, 'active');
	assert.equal(body.kind, 'supplement');
});

test('"I no longer take this" stops a medicine with or without an end date', () => {
	assert.equal(medStatus({ no_longer: '1' }, today), 'stopped', 'no end date');
	assert.equal(medStatus({ no_longer: '1', stopped: '2026-02-01' }, today), 'stopped');
	assert.equal(medStatus({ stopped: '2026-02-01' }, today), 'stopped', 'an end date that has passed');
	assert.equal(medStatus({ stopped: '2026-12-01' }, today), 'active', 'an end date still to come');
	assert.equal(medStatus({}, today), 'active');
	const body = recordBody('medication', { name: 'Omeprazole', no_longer: '1' }, today);
	assert.deepEqual([body.med_status, body.stopped, body.started], ['stopped', null, null]);
	assert.ok(!('no_longer' in body), 'the box is not a record field');
});

test('a stored medicine opens with its box ticked only when it is stopped, so unticking can restart it', () => {
	assert.equal(fieldsOf('medication', { name: 'A', med_status: 'stopped' }).no_longer, '1');
	const f = fieldsOf('medication', { name: 'A', med_status: 'active', started: '2026-01-02' });
	assert.equal(f.no_longer, '');
	assert.equal(f.started, '2026-01-02');
	assert.equal(fieldsOf('medication', { name: 'A', started: null }).started, '');
	assert.equal(recordBody('medication', { ...fieldsOf('medication', { name: 'A', med_status: 'stopped' }), no_longer: '' }, today).med_status, 'active');
});

test('correcting a course on hold keeps it on hold, unless it is marked as no longer taken', () => {
	const f = fieldsOf('medication', { name: 'Metformin', med_status: 'on_hold', started: '2025-01-15' });
	assert.equal(f.no_longer, '', 'the box is not ticked for a pause');
	assert.equal(recordBody('medication', f, today).med_status, 'on_hold', 'an untouched box keeps the pause');
	assert.equal(recordBody('medication', { ...f, no_longer: '1' }, today).med_status, 'stopped');
	assert.equal(recordBody('medication', { ...f, stopped: '2026-01-01' }, today).med_status, 'stopped', 'an end date that has passed');
	assert.equal(recordBody('medication', fieldsOf('medication', { name: 'A', med_status: 'active' }), today).med_status, 'active');
});

test('a name correction keeps the stored medication status and its past end date', () => {
	for (const med_status of ['on_hold', 'active', 'stopped']) {
		const detail = { name: 'Synthetic A', med_status, stopped: '2026-01-01' };
		const f = { ...fieldsOf('medication', detail), name: 'Synthetic B' };
		const body = recordBody('medication', f, today, detail);
		assert.deepEqual([body.name, body.med_status, body.stopped], ['Synthetic B', med_status, detail.stopped]);
	}
	const detail = { name: 'Synthetic A', med_status: 'on_hold', stopped: '2026-01-01' };
	const f = fieldsOf('medication', detail);
	assert.equal(recordBody('medication', { ...f, stopped: '2026-02-01' }, today, detail).med_status, 'stopped');
	assert.equal(recordBody('medication', { ...f, no_longer: '1' }, today, detail).med_status, 'stopped');

	const stopped = { ...detail, med_status: 'stopped', stopped: null };
	assert.equal(recordBody('medication', { ...fieldsOf('medication', stopped), no_longer: '' }, today, stopped).med_status, 'active');
});

test('a medicine stopped without an end date is not current and reads "end unknown", never "ongoing"', () => {
	const rec = (detail: Record<string, unknown>, status: MedRecord['status'] = 'current'): MedRecord => ({ id: 'x', title: 'X', detail: { name: 'X', ...detail }, status, status_reason: null, supersedes: null, recorded_at: '2026-11-01T10:00:00Z' });
	const undated = rec({ med_status: 'stopped', started: null, stopped: null });
	assert.equal(medicationState(undated, today), 'stopped');
	assert.deepEqual(courseDates(undated), { start: null, end: 'unknown' });
	assert.equal(historyGroups([undated], today)[0].state, 'stopped');
	assert.deepEqual(courseDates(rec({ med_status: 'active' })), { start: null, end: 'ongoing' }, 'no start: unknown, still taken');
	assert.equal(medicationState(rec({ med_status: 'active' }), today), 'active');
	assert.deepEqual(courseDates(rec({ med_status: 'stopped', started: '2022-06-20', stopped: '2025-12-01' })), { start: '2022-06-20', end: '2025-12-01' });
	assert.deepEqual(courseDates(rec({ med_status: 'active', started: '2025-01-01' }, 'superseded')), { start: '2025-01-01', end: null });
	assert.deepEqual(courseDates(rec({ med_status: 'on_hold', started: '2025-01-15' })), { start: '2025-01-15', end: 'unknown' }, 'a pause is not ongoing');
});

test('a procedure has its own form: what was done is required, the day is optional', () => {
	assert.deepEqual(
		FIELDS.procedure.map(([f, , type, req]) => [f, type, req]),
		[
			['text', 'text', true],
			['performed', 'date', false]
		]
	);
	assert.deepEqual(recordBody('procedure', { text: 'Appendectomy', performed: '' }, today), { text: 'Appendectomy', performed: null });
	assert.deepEqual(recordBody('procedure', { text: ' Knee arthroscopy ', performed: '2019-05-04' }, today), { text: 'Knee arthroscopy', performed: '2019-05-04' });
});

test('switching kind keeps what was typed, and coming back brings it again', () => {
	const drafts: Partial<Record<EntryKind, Fields>> = {};
	const fresh = (k: EntryKind): Fields => (k === 'medication' ? { kind: 'medication' } : {});
	let f: Fields = { kind: 'supplement', name: 'Magnesium', dose_text: '1 capsule' };
	f = switchKind(drafts, 'medication', f, 'condition', fresh);
	assert.deepEqual(f, {}, 'a kind never opened starts fresh');
	f = { ...f, text: 'Migraine' };
	f = switchKind(drafts, 'condition', f, 'medication', fresh);
	assert.deepEqual(f, { kind: 'supplement', name: 'Magnesium', dose_text: '1 capsule' });
	f = switchKind(drafts, 'medication', f, 'condition', fresh);
	assert.deepEqual(f, { text: 'Migraine' });
});

test('after a save, the form names the next kind that still holds something typed', () => {
	const kinds: EntryKind[] = ['medication', 'condition', 'allergy', 'procedure'];
	const fresh = (k: EntryKind): Fields => (k === 'medication' ? { kind: 'medication' } : {});
	assert.equal(pendingKind({}, kinds, fresh), undefined);
	// a kind opened and left as it started holds nothing to keep
	assert.equal(pendingKind({ medication: { kind: 'medication', name: ' ' }, allergy: {} }, kinds, fresh), undefined);
	// what the person set outside the fields counts too: the medicine type, the box, a note
	assert.equal(pendingKind({ medication: { kind: 'supplement' } }, kinds, fresh), 'medication');
	assert.equal(pendingKind({ medication: { kind: 'medication', no_longer: '1' } }, kinds, fresh), 'medication');
	const ofresh = (): Fields => ({ date: today, note: '' });
	assert.equal(pendingKind({ observation: { date: today, note: 'fasting' } }, ['observation'], ofresh), 'observation');
	assert.equal(pendingKind({ allergy: { substance: 'Penicillin' }, medication: { kind: 'medication', name: 'Vitamin D' } }, kinds, fresh), 'medication', 'in the order of the kinds');
	// the smoking answer is a code, kept like a field
	const sfresh = (): Fields => ({ date: today, code: '' });
	assert.equal(pendingKind({ smoking: { date: today, code: '' } }, ['observation', 'smoking'], sfresh), undefined);
	assert.equal(pendingKind({ smoking: { date: today, code: '8517006' } }, ['observation', 'smoking'], sfresh), 'smoking');
});

test('switching a freshly reset observation does not cache its saved date as a draft', () => {
	const drafts: Partial<Record<EntryKind, Fields>> = {};
	const kinds: EntryKind[] = ['observation', 'smoking'];
	const savedDate = '2025-02-03';
	const baseline = (k: EntryKind): Fields => k === 'observation' ? { date: savedDate, note: '' } : { date: today, code: '' };

	const smoking = switchKind(drafts, 'observation', { ...baseline('observation'), value: '' }, 'smoking', baseline);
	assert.deepEqual(smoking, baseline('smoking'));
	assert.equal(drafts.observation, undefined);
	assert.equal(pendingKind(drafts, kinds, baseline), undefined);

	switchKind(drafts, 'observation', { date: '2025-02-04' }, 'smoking', baseline);
	assert.equal(pendingKind(drafts, kinds, baseline), 'observation', 'a new date alone is an unsaved edit');
});

test('a save keeps only edits made after submission as a new draft', () => {
	const baseline = { date: '2025-02-03', note: 'From document' };
	const submitted = { ...baseline, name: 'Synthetic value', value: '2' };
	assert.equal(draftAfterSave(submitted, submitted, baseline), undefined);
	assert.deepEqual(
		draftAfterSave(submitted, { ...submitted, date: '2025-02-04', note: '' }, baseline),
		{ date: '2025-02-04', note: '' }
	);
	assert.equal(draftAfterSave({ ...submitted, note: 'Fasting' }, submitted, baseline), undefined);
});

test('a vaccine dose typed in a number field is sent as a number', () => {
	// a number input binds a number, not text: the form must not fail on it
	const f = { vaccine: 'Tetanus', occurred: '', dose_number: 2 } as unknown as Fields;
	assert.deepEqual(recordBody('immunization', f, today), { vaccine: 'Tetanus', occurred: null, dose_number: 2 });
	assert.equal(recordBody('immunization', { vaccine: 'Tetanus', dose_number: null } as unknown as Fields, today).dose_number, null);
});

test('a field is read as text whatever the input bound: a number, 0, null or blank', () => {
	assert.equal(fieldText(2), '2');
	assert.equal(fieldText(0), '0', '0 is a value, not an empty field');
	assert.equal(fieldText('  Tetanus '), 'Tetanus');
	for (const v of [null, undefined, '', '   ']) assert.equal(fieldText(v), null);
	assert.equal(recordBody('immunization', { vaccine: 'Tetanus', dose_number: 0 }, today).dose_number, 0);
});

test('a diagnosis can be resolved with no end date, and an Active choice clears the end date', () => {
	const fresh = { text: 'Bronchitis', clinical_status: 'active', verification_choice: 'confirmed' };
	assert.equal(recordBody('condition', fresh, today).clinical_status, 'active');
	const over = recordBody('condition', { ...fresh, clinical_status: 'resolved', abatement: '' }, today);
	assert.deepEqual([over.clinical_status, over.abatement], ['resolved', null], 'resolved, and no day is made up');
	assert.equal(recordBody('condition', { ...fresh, clinical_status: 'inactive' }, today).clinical_status, 'inactive');
	const corrected = recordBody('condition', { ...fresh, abatement: '2024-03-01' }, today);
	assert.deepEqual([corrected.clinical_status, corrected.abatement], ['active', null]);
	assert.equal(recordBody('condition', { ...fresh, clinical_status: 'inactive', abatement: '2024-03-01' }, today).clinical_status, 'inactive');
	assert.equal(recordBody('condition', { text: 'Bronchitis' }, today).clinical_status, 'active', 'no choice: active, as before');
});

test('an active diagnosis can keep, correct or clear its stored end while an Active choice clears it', () => {
	const stored = { clinical_status: 'active', onset: '2020-02-01', abatement: '2019-01-01' };
	const fields = fieldsOf('condition', stored);
	assert.equal(recordBody('condition', fields, today, stored).abatement, stored.abatement);
	fields.abatement = '2020-03-01';
	assert.equal(recordBody('condition', fields, today, stored).abatement, '2020-03-01');
	assert.equal(recordBody('condition', fields, today, { ...stored, clinical_status: 'resolved' }).abatement, null);
	fields.abatement = '';
	assert.equal(recordBody('condition', fields, today, stored).abatement, null);
});

test('a diagnosis typed by hand says whether a doctor confirmed it; a stored status the form does not offer is kept', () => {
	assert.equal(recordBody('condition', { text: 'Asthma', verification_choice: 'confirmed' }, today).verification_status, 'confirmed');
	assert.equal(recordBody('condition', { text: 'Asthma', verification_choice: 'provisional' }, today).verification_status, 'provisional');
	// a correction opens with the stored choices, so a differential diagnosis or a remission stays as it was
	const stored = { text: 'Asthma', clinical_status: 'remission', verification_status: 'differential', onset: null, abatement: null };
	const f = fieldsOf('condition', stored);
	assert.deepEqual([f.clinical_status, f.verification_choice], ['remission', '']);
	const body = recordBody('condition', f, today, stored);
	assert.ok(!('verification_status' in body), 'nothing chosen: the stored one stays');
	const corrected = { ...stored, ...body };
	assert.deepEqual([corrected.clinical_status, corrected.verification_status], ['remission', 'differential']);
});

test('an allergy says whether it is confirmed and how severe it is, and the severity may stay unsaid', () => {
	assert.deepEqual(recordBody('allergy', { substance: 'Penicillin', reaction_text: '', verification_choice: 'unconfirmed', criticality: 'high' }, today), {
		substance: 'Penicillin',
		reaction_text: null,
		verification_status: 'unconfirmed',
		criticality: 'high'
	});
	assert.equal(recordBody('allergy', { substance: 'Latex', verification_choice: 'confirmed', criticality: '' }, today).criticality, null);
	const f = fieldsOf('allergy', { substance: 'Latex', reaction_text: null, verification_status: 'confirmed', criticality: 'unable-to-assess' });
	assert.deepEqual([f.verification_choice, f.criticality], ['confirmed', 'unable-to-assess']);
	assert.equal(fieldsOf('allergy', { substance: 'Latex', criticality: null }).criticality, '');
});

test('a new diagnosis starts active and both forms start with generic confirmation', () => {
	assert.deepEqual(FRESH_CHOICES.condition, { clinical_status: 'active', verification_choice: 'confirmed' });
	assert.deepEqual(FRESH_CHOICES.allergy, { verification_choice: 'confirmed' });
	for (const [kind, choices] of Object.entries(CHOICES)) {
		for (const c of choices!) {
			const start = FRESH_CHOICES[kind as EntryKind]?.[c.field];
			if (c.optional) assert.equal(start, undefined, `${kind}.${c.field} starts unsaid`);
			else assert.ok(c.options.some(([v]) => v === start), `${kind}.${c.field} starts on one of its options`);
		}
	}
});

test('the list says a resolved diagnosis with no date is resolved, date unknown, and marks what nobody confirmed', () => {
	assert.deepEqual(statusParts('condition', { clinical_status: 'resolved', abatement: null, verification_status: 'confirmed' }), [{ k: 'me_l_resolved' }, { k: 'me_l_cond_confirmed' }]);
	for (const status of ['resolved', 'inactive', 'remission']) {
		assert.deepEqual(statusParts('condition', { clinical_status: status, abatement: '2024-03-01' }), [
			{ k: status === 'resolved' ? 'me_l_resolved_dated' : `me_l_${status}` },
			{ k: 'me_f_abate', d: '2024-03-01' }
		]);
	}
	assert.deepEqual(statusParts('condition', { clinical_status: 'inactive', verification_status: 'provisional' }), [{ k: 'me_l_inactive' }, { k: 'me_l_suspected', mark: true }]);
	assert.deepEqual(statusParts('condition', { clinical_status: 'active', verification_status: 'confirmed' }), [{ k: 'me_l_cond_confirmed' }]);
	for (const status of ['recurrence', 'relapse']) {
		assert.deepEqual(statusParts('condition', { clinical_status: status, abatement: null }), [{ k: `me_l_${status}` }]);
	}
	assert.deepEqual(statusParts('allergy', { clinical_status: 'inactive', criticality: 'low' }), [{ k: 'me_l_allergy_inactive' }, { k: 'me_l_crit_low' }]);
	assert.deepEqual(statusParts('allergy', { clinical_status: 'resolved' }), [{ k: 'me_l_allergy_resolved' }]);
	assert.deepEqual(statusParts('allergy', { clinical_status: 'active' }), []);
	assert.deepEqual(statusParts('allergy', { criticality: 'high', verification_status: 'confirmed' }), [{ k: 'me_l_crit_high' }, { k: 'me_l_allergy_confirmed' }]);
	assert.deepEqual(statusParts('allergy', { criticality: 'unable-to-assess', verification_status: 'unconfirmed' }), [{ k: 'me_l_crit_unknown' }, { k: 'me_l_suspected', mark: true }]);
	assert.deepEqual(statusParts('allergy', { criticality: null, verification_status: 'refuted' }), [{ k: 'me_l_refuted', mark: true }]);
	assert.deepEqual(statusParts('medication', { med_status: 'active' }), []);
});

test('generic confirmation and an explicit doctor confirmation round-trip distinctly', () => {
	for (const [kind, detail] of [['condition', { text: 'Asthma' }], ['allergy', { substance: 'Latex' }]] as const) {
		const generic = fieldsOf(kind, { ...detail, verification_status: 'confirmed' });
		assert.equal(generic.verification_choice, 'confirmed');
		const doctor = fieldsOf(kind, { ...detail, verification_status: 'confirmed', doctor_confirmed: true });
		assert.equal(doctor.verification_choice, 'doctor-confirmed');
		const saved = recordBody(kind, doctor, today);
		assert.deepEqual([saved.verification_status, saved.doctor_confirmed], ['confirmed', true]);
	}
});

test('a legacy allergy verification code is kept until a choice is made', () => {
	const stored = { substance: 'Synthetic latex', verification_status: 'doctor-confirmed' };
	const f = fieldsOf('allergy', stored);
	const choice = CHOICES.allergy!.find((c) => c.label === 'me_f_verif')!;
	const unchanged = { ...stored, ...recordBody('allergy', f, today, stored) };
	assert.equal(unchanged.verification_status, 'doctor-confirmed');
	assert.equal(unchanged.doctor_confirmed, undefined);
	assert.ok(choice.options.every(([value]) => value !== f[choice.field]));

	const changed = { ...stored, ...recordBody('allergy', { ...f, [choice.field]: 'unconfirmed' }, today, stored) };
	assert.equal(changed.verification_status, 'unconfirmed');
	assert.equal(changed.doctor_confirmed, undefined);
});

test('the diagnosis end date limit accepts a stored future date only when it is unchanged', () => {
	const stored = '2099-01-01';
	assert.equal(conditionEndMax(stored, today, stored), undefined);
	assert.equal(conditionEndMax('2099-01-02', today, stored), today);
	assert.equal(conditionEndMax(stored, today), today);
	assert.equal(conditionEndMax('2025-01-01', today, '2025-01-01'), today);
});

test('manual observations offer an optional time of day and distinguish date-only from exact times', () => {
	const timeField = FIELDS.observation.find(([name]) => name === 'time');
	assert.deepEqual(timeField, ['time', 'i2_a_time', 'time', false]);
	assert.equal(observationEffectiveAt('2026-11-10', ''), '2026-11-10');
	assert.equal(observationEffectiveAt('2026-11-10', null), '2026-11-10');
	assert.equal(observationEffectiveAt('2026-11-10', '  '), '2026-11-10');
	assert.equal(observationEffectiveAt('2026-11-10', '08:30', 60), '2026-11-10T08:30:00+01:00');
	assert.equal(observationEffectiveAt('2026-11-10', '00:30', 120), '2026-11-10T00:30:00+02:00');
	assert.equal(observationEffectiveAt('2026-11-10', '23:45', -300), '2026-11-10T23:45:00-05:00');
	assert.equal(observationEffectiveAt('2026-11-10', '12:00:15', 0), '2026-11-10T12:00:15+00:00');
});

test('a hand-entered observation can name its lab, and need not', () => {
	assert.deepEqual(FIELDS.observation.find(([name]) => name === 'lab'), ['lab', 'me_f_lab', 'text', false]);
});

test('manual observations reject local times in a daylight saving gap', () => {
	const tz = process.env.TZ;
	process.env.TZ = 'America/New_York';
	try {
		assert.equal(observationEffectiveAt('2017-03-12', '02:30'), null);
		assert.equal(observationEffectiveAt('2017-03-12', '01:30'), '2017-03-12T01:30:00-05:00');
		assert.equal(observationEffectiveAt('2017-03-12', '03:30:15'), '2017-03-12T03:30:15-04:00');
		assert.equal(observationEffectiveAt('2017-03-12', ''), '2017-03-12');
	} finally {
		if (tz === undefined) delete process.env.TZ;
		else process.env.TZ = tz;
	}
});

test('parseManualValue accepts numbers, comparators, multilingual qualitative results and titres, and rejects nonsense', () => {
	assert.deepEqual(parseManualValue('5,4'), { kind: 'number', value: '5.4', comparator: null });
	assert.deepEqual(parseManualValue('<10'), { kind: 'number', value: '10', comparator: '<' });
	assert.deepEqual(parseManualValue('≤ 14,5'), { kind: 'number', value: '14.5', comparator: '<=' });
	assert.deepEqual(parseManualValue('10', '<'), { kind: 'number', value: '10', comparator: '<' });
	assert.deepEqual(parseManualValue('>=0.3'), { kind: 'number', value: '0.3', comparator: '>=' });

	for (const w of ['Negativo', 'Positivo', 'Negative', 'Positive', 'Negativ', 'Négatif', 'Negatiu', 'Non rilevato', 'Não detetado', 'Trazas', 'Indetectable']) {
		assert.deepEqual(parseManualValue(w), { kind: 'qualitative', text: w }, w);
	}

	assert.deepEqual(parseManualValue('1/160'), { kind: 'titre', text: '1/160', comparator: null });
	assert.deepEqual(parseManualValue('1:320'), { kind: 'titre', text: '1:320', comparator: null });
	assert.deepEqual(parseManualValue('<1/80'), { kind: 'titre', text: '<1/80', comparator: '<' });
	assert.deepEqual(parseManualValue('1/80', '<'), { kind: 'titre', text: '<1/80', comparator: '<' });

	assert.equal(parseManualValue('abc'), null);
	assert.equal(parseManualValue('1/0'), null);
	assert.equal(parseManualValue('10 - 20'), null);
	assert.equal(parseManualValue('Negativo', '<'), null);
	assert.equal(parseManualValue('<10', '>'), null);
});

test('validateRefRange validates numeric bounds and text ranges', () => {
	assert.deepEqual(validateRefRange('number', '70', '110', ''), { ok: true, ref_low: '70', ref_high: '110', ref_text: null });
	assert.deepEqual(validateRefRange('number', '', '14', ''), { ok: true, ref_low: null, ref_high: '14', ref_text: null });
	assert.deepEqual(validateRefRange('number', '3,5', '', ''), { ok: true, ref_low: '3.5', ref_high: null, ref_text: null });
	assert.deepEqual(validateRefRange('number', '20', '10', ''), { ok: false, errKey: 'err_ref_order', field: 'ref_bounds' });
	assert.deepEqual(validateRefRange('number', '2,5', '1,5', ''), { ok: false, errKey: 'err_ref_order', field: 'ref_bounds' });
	assert.deepEqual(validateRefRange('number', 'abc', '', ''), { ok: false, errKey: 'err_decimal', field: 'ref_low' });
	assert.deepEqual(validateRefRange('number', '', 'abc', ''), { ok: false, errKey: 'err_decimal', field: 'ref_high' });

	assert.deepEqual(validateRefRange('text', '', '', 'Negativo'), { ok: true, ref_low: null, ref_high: null, ref_text: 'Negativo' });
	assert.deepEqual(validateRefRange('text', '', '', '<1/80'), { ok: true, ref_low: null, ref_high: null, ref_text: '<1/80' });
	assert.deepEqual(validateRefRange('text', '', '', '>=1/80'), { ok: true, ref_low: null, ref_high: null, ref_text: '>=1/80' });
	assert.deepEqual(validateRefRange('text', '', '', '<.5', false), { ok: true, ref_low: null, ref_high: null, ref_text: '<.5' });
	assert.deepEqual(validateRefRange('text', '', '', 'junk <14', false), { ok: false, errKey: 'err_ref_text', field: 'ref_text' });
	assert.deepEqual(validateRefRange('text', '', '', '3-9', true), { ok: false, errKey: 'err_ref_text', field: 'ref_text' });
	assert.deepEqual(validateRefRange('text', '', '', 'gibberish'), { ok: false, errKey: 'err_ref_text', field: 'ref_text' });

	assert.deepEqual(parseManualValue('Positivo 1/320'), { kind: 'titre', text: 'Positivo 1/320', comparator: null });
	assert.deepEqual(parseManualValue('Negativo (<1/80)'), { kind: 'titre', text: 'Negativo (<1/80)', comparator: '<' });
	assert.equal(parseManualValue('<>1/80'), null);
	assert.equal(inlineComparator('<10'), '<');
	assert.equal(inlineComparator('≤ 1/80'), '<=');
	assert.equal(inlineComparator('10'), null);
	assert.equal(stripInlineComparator('<10'), '10');

	assert.equal(displayComparator('<'), '<');
	assert.equal(displayComparator('<=' ), '≤');
	assert.equal(displayComparator('>'), '>');
	assert.equal(displayComparator('>=' ), '≥');
	assert.equal(displayComparator(null), '');
});

test('a value correction sends the lab only when the person changed it', () => {
	assert.equal(correctionLab('Synthetic Lab South', 'Synthetic Lab North'), 'Synthetic Lab South');
	assert.equal(correctionLab('  Synthetic Lab South ', null), 'Synthetic Lab South', 'a lab added to a value with none');
	assert.equal(correctionLab('Synthetic Lab North', 'Synthetic Lab North'), undefined, 'unchanged: the stored lab stays');
	assert.equal(correctionLab(' Synthetic Lab North ', 'Synthetic Lab North'), undefined, 'spaces alone are no change');
	assert.equal(correctionLab('', 'Synthetic Lab North'), undefined, 'an emptied field keeps the stored lab');
	assert.equal(correctionLab('', null), undefined);
});

test('a correction uses the reported number and comparator, keeping nonnumeric text and exact digits', () => {
	assert.equal(correctionValue(5000, null, '5,000'), '5000');
	assert.equal(correctionValue(5000, '<=', '≤5,000'), '<=5000');
	assert.equal(correctionValue(0, '>', '0'), '>0');
	assert.equal(correctionValue(1e-7, null, '1E-7'), '0.0000001');
	assert.equal(correctionValue(1.2345678901234567, null, '1.23456789012345678'), '1.23456789012345678');
	assert.equal(correctionValue(null, null, 'Negative'), 'Negative');
	assert.equal(correctionValue(null, '<', '<1/160'), '<1/160');
});

const grammarVectors: {
	values: [string, string | null, string | null][];
	reference_ranges: [string, boolean][];
} = JSON.parse(readFileSync(new URL('../../fixtures/manual-result-grammar.json', import.meta.url), 'utf8'));

test('manual reference ranges match the shared grammar vectors', () => {
	for (const [raw, valid] of grammarVectors.reference_ranges) {
		assert.equal(validateRefRange('text', '', '', raw).ok, valid, raw);
	}
});

test('manual values match the shared grammar vectors', () => {
	for (const [raw, kind, comparator] of grammarVectors.values) {
		const got = parseManualValue(raw);
		assert.equal(got?.kind ?? null, kind, raw);
		assert.equal(got && got.kind !== 'qualitative' ? got.comparator : null, comparator, raw);
	}
});

test('the form rejects overlength results and ranges before folding them', () => {
	const wrapped = '('.repeat(MANUAL_RESULT_MAX_LENGTH - 'Negativo'.length) + 'Negativo';
	assert.equal(parseManualValue(wrapped)?.kind, 'qualitative');
	assert.equal(parseManualValue('(' + wrapped), null);
	assert.equal(parseManualValue(wrapped + ' '), null);
	assert.equal(validateRefRange('text', '', '', '(' + wrapped, true).ok, false);
});

test('changing a titre comparator preserves the label, dilution and flag', () => {
	assert.equal(stripInlineComparator('Negativo (≤ 1/80)*'), 'Negativo (1/80)*');
	assert.equal(applyLabelledTitreComparator('Negativo (1/80)*', '>'), 'Negativo (>1/80)*');
	assert.equal(stripInlineComparator('=1/80'), '1/80');
	assert.equal(parseManualValue('=1/80', '<'), null);
});

test('a range typed during a save keeps its text mode in the next draft', () => {
	const baseline: Fields = { ref_mode: 'number', ref_low: '', ref_high: '', ref_text: '' };
	const submitted: Fields = { ...baseline, ref_mode: 'text', ref_text: '' };
	const typed: Fields = { ...submitted, ref_text: '<5' };
	const draft = draftAfterSave(submitted, typed, baseline);
	assert.equal(draft?.ref_text, '<5');
	assert.equal(draft?.ref_mode, 'text');
	// a range left alone during the save still opens in the baseline mode
	assert.equal(draftAfterSave(submitted, { ...submitted, note: 'x' }, baseline)?.ref_mode, 'number');
});

test('a typed number is sent as typed, its comparator apart', () => {
	const parsed = parseManualValue(' ≤ 0,50 ', '<=');
	assert.ok(parsed?.kind === 'number');
	assert.equal(manualValueToSend(' ≤ 0,50 ', parsed), '≤ 0,50');
	const plain = parseManualValue('0,50', '<');
	assert.ok(plain);
	assert.equal(manualValueToSend('0,50', plain), '0,50');
	const text = parseManualValue('Negativo');
	assert.ok(text);
	assert.equal(manualValueToSend('Negativo', text), 'Negativo');
});

test('a range cleared during a save leaves no draft behind', () => {
	const baseline: Fields = { ref_mode: 'number', ref_low: '', ref_high: '', ref_text: '' };
	const submitted: Fields = { ...baseline, ref_mode: 'text', ref_text: '<5' };
	const typed: Fields = { ...submitted, ref_text: '' };
	assert.equal(draftAfterSave(submitted, typed, baseline), undefined);
});

test('allergy status agrees with the feminine noun in each applicable language', () => {
	const expected: readonly [Lang, string, string][] = [
		['es', 'inactiva', 'resuelta'],
		['it', 'inattiva', 'risolta'],
		['pt', 'inativa', 'resolvida'],
		['fr', 'inactive', 'résolue'],
		['ca', 'inactiva', 'resolta']
	];
	for (const [lang, inactive, resolved] of expected) {
		const table = tableOf(lang) as Readonly<Record<string, string>>;
		const label = (status: string) => table[statusParts('allergy', { clinical_status: status })[0].k];
		assert.deepEqual([label('inactive'), label('resolved')], [inactive, resolved], lang);
	}
});

// Checking "no longer taken" on a medicine with no end fills in today; unchecking it takes that day
// back, so the medicine saves as still taken. A day the person typed stays either way.
test('the no-longer-taken box takes back only the end date it filled in', () => {
	const today = '2026-12-11';
	const f: Record<string, string> = { name: 'Synthetic zinc', stopped: '' };
	let filled = toggleNoLonger(f, true, today, null);
	assert.deepEqual([f.no_longer, f.stopped, filled], ['1', today, today]);
	filled = toggleNoLonger(f, false, today, filled);
	assert.deepEqual([f.no_longer, f.stopped, filled], ['', '', null]);
	assert.equal(medStatus(f, today), 'active');
	// a typed end is not the box's: it stays when the box is unchecked
	const typed: Record<string, string> = { stopped: '2026-12-20' };
	filled = toggleNoLonger(typed, true, today, null);
	assert.equal(filled, null);
	toggleNoLonger(typed, false, today, filled);
	assert.equal(typed.stopped, '2026-12-20');
	// the filled-in day, changed by the person afterwards, is theirs too
	const changed: Record<string, string> = { stopped: '' };
	filled = toggleNoLonger(changed, true, today, null);
	changed.stopped = '2026-12-01';
	toggleNoLonger(changed, false, today, filled);
	assert.equal(changed.stopped, '2026-12-01');
});

test('only a planned visit can take a future day', () => {
	const now = new Date('2026-11-11T00:30:00+01:00');
	const f: Fields = { period_start: '2026-11-11', visit_status: 'planned' };
	assert.equal(visitDayMax(f.visit_status, now), undefined);
	assert.equal(recordBody('visit', f, today).period_start, '2026-11-11T12:00:00Z');
	for (const status of ['completed', 'cancelled', '', null, undefined]) {
		f.visit_status = status;
		assert.equal(visitDayMax(f.visit_status, now), today);
	}
});

test('a visit can hold what to prepare, its status and its outcome, all optional', () => {
	assert.deepEqual(required('visit'), ['period_start']);
	const fields = FIELDS.visit.map(([f]) => f);
	assert.ok(fields.includes('prep') && fields.includes('outcome'));
	const status = CHOICES.visit?.find((c) => c.field === 'visit_status');
	assert.deepEqual(status?.options.map(([v]) => v), ['planned', 'completed', 'cancelled']);
	assert.equal(status?.optional, true);
	const plain = recordBody('visit', { period_start: '2027-02-03' }, today);
	assert.equal(plain.prep, null);
	assert.equal(plain.outcome, null);
	assert.equal(plain.visit_status, null, 'no status chosen is sent as none, never as planned');
	const planned = recordBody('visit', { period_start: '2027-02-03', prep: 'Bring the last lab report', visit_status: 'planned' }, today);
	assert.equal(planned.prep, 'Bring the last lab report');
	assert.equal(planned.visit_status, 'planned');
	const back = fieldsOf('visit', { period_start: '2027-02-03T09:30:00Z', prep: 'Bring it', visit_status: 'completed', outcome: 'Repeat in six months' });
	assert.equal(back.visit_status, 'completed');
	assert.equal(back.outcome, 'Repeat in six months');
	for (const lang of ['en', 'es', 'ca', 'de', 'fr', 'it', 'pt'] as Lang[]) {
		const table = tableOf(lang) as Record<string, string>;
		for (const key of ['tl_f_prep', 'tl_f_outcome', 'tl_f_status', 'tl_vs_planned', 'tl_vs_completed', 'tl_vs_cancelled']) {
			assert.ok(table[key], `${lang} ${key}`);
		}
	}
});

test('a correction reads its range-clearing choice once, when it is sent', () => {
	let clearRange = true;
	const clearing = rangeClearing(clearRange);
	clearRange = false; // the checkbox toggled while the request is in flight
	assert.equal(clearRange, false);
	assert.deepEqual(clearing.field, { clear_range: true });
	assert.equal(clearing.kept({}), true);
	assert.equal(clearing.kept({ range_cleared: true }), false);
	const keeping = rangeClearing(false);
	assert.deepEqual(keeping.field, {});
	assert.equal(keeping.kept({}), false);
	// the editor sends and judges through that one reading, and the box is locked while it saves
	const src = readFileSync(new URL('../src/lib/components/ObservationFix.svelte', import.meta.url), 'utf8');
	const afterSend = src.slice(src.indexOf('await addManualObservation('), src.indexOf("done(t('bio_done_correct'))"));
	assert.ok(afterSend.length > 0 && !afterSend.includes('clearRange'), afterSend);
	assert.match(src, /bind:checked=\{clearRange\} disabled=\{!row \|\| busy\}/);
});

test('a value that changed while its form was open is reported in words and loaded again', () => {
	assert.equal(changedMeanwhile({ status: 409, code: 'conflict' }), true);
	for (const other of [{ status: 409, code: 'upload_removed' }, { status: 422, code: 'conflict' }, { status: 404, code: 'unknown' }, new Error('Failed to fetch'), null]) {
		assert.equal(changedMeanwhile(other), false, JSON.stringify(other));
	}
	// the page's save callback closes the form, shows the line and loads the values again
	const src = readFileSync(new URL('../src/lib/components/ObservationFix.svelte', import.meta.url), 'utf8');
	assert.match(src, /if \(changedMeanwhile\(err\)\) done\(t\('bio_fix_changed'\), true\);/);
	const page = readFileSync(new URL('../src/routes/biomarkers/+page.svelte', import.meta.url), 'utf8');
	assert.match(page, /if \(open \|\| !refused\) fixed = what;\s+load\(\);/, 'a refusal of a cancelled form replaces no newer line');
	for (const lang of ['en', 'es', 'ca', 'de', 'fr', 'it', 'pt'] as Lang[]) {
		assert.ok((tableOf(lang) as Record<string, string>).bio_fix_changed, lang);
	}
});

test('a medicine form sends its days and times as a structured schedule and reads it back', () => {
	const f: Fields = { name: 'Methotrexate' };
	assert.equal(recordBody('medication', f, '2026-05-01').schedule, null);
	toggleDay(f, 'fri');
	toggleDay(f, 'mon');
	toggleDay(f, 'wed');
	toggleDay(f, 'wed');
	f.sched_times = '20:00, 8:00 20:00';
	assert.deepEqual(scheduleOf(f), { days: ['mon', 'fri'], times: ['08:00', '20:00'] });
	assert.deepEqual(recordBody('medication', f, '2026-05-01').schedule, { days: ['mon', 'fri'], times: ['08:00', '20:00'] });
	const back = fieldsOf('medication', { name: 'Methotrexate', schedule: { days: ['mon', 'fri'], times: ['08:00', '20:00'] } });
	assert.equal(back.sched_days, 'mon,fri');
	assert.deepEqual(scheduleOf(back), { days: ['mon', 'fri'], times: ['08:00', '20:00'] });
	assert.equal(scheduleLine({ days: ['mon', 'fri'], times: ['08:00'] }, (k) => k.slice(-3)), 'mon, fri · 08:00');
	assert.equal(scheduleLine(null, (k) => k), null);
});

test('a late answer for an earlier name neither replaces nor clears the match of the current one', async () => {
	const pause = (ms: number) => new Promise((r) => setTimeout(r, ms));
	let match: string | null = null;
	const answer = (m: string | null) => (match = m);
	const slow = Promise.withResolvers<string>();
	const failing = Promise.withResolvers<string>();
	let asked = 0;
	// two names asked about, each typed over before its answer came
	for (const p of [slow, failing]) {
		const stop = askLater(() => (asked++, p.promise), answer, 0);
		await pause(5);
		stop();
	}
	assert.equal(asked, 2, 'both questions were on their way');
	askLater(async () => 'clopidogrel', answer, 0);
	await pause(5);
	assert.equal(match, 'clopidogrel');
	slow.resolve('warfarin');
	await pause(5);
	assert.equal(match, 'clopidogrel', 'a late match');
	failing.reject(new Error('drug_unknown'));
	await pause(5);
	assert.equal(match, 'clopidogrel', 'a late refusal');
	// a name typed over before the pause ends is never asked about, and a current refusal clears the match
	askLater(async () => (asked++, 'x'), answer, 20)();
	askLater(() => Promise.reject(new Error('drug_unknown')), answer, 0);
	await pause(40);
	assert.deepEqual([asked, match], [2, null]);
	// the form asks through it, so its effect calls the question off when the name changes
	const src = readFileSync(new URL('../src/lib/components/ManualEntry.svelte', import.meta.url), 'utf8');
	assert.match(src, /return askLater\(\s*\(\) => lookupDrug\(name\)/);
});

test('a renamed medicine keeps its saved code only when the person says so', () => {
	const code = (entry as Record<string, unknown>).medicineCode as typeof entry.medicineCode | undefined;
	const sent = (...a: Parameters<typeof entry.medicineCode>) => (code ? code(...a) : {});
	const stored = { name: 'Zocor', code_system: 'rxnorm', code: '36567' };
	const match = { code_system: 'http://www.nlm.nih.gov/research/umls/rxnorm', code: '11289' };
	// a name the drug table does not know: the old code would name the old drug, and the checks read it first
	assert.deepEqual(sent(stored, 'Zorvexil', null, false), { code_system: null, code: null, codes: null, ingredient: null });
	assert.deepEqual(sent(stored, 'Zorvexil', null, true), {}, 'kept: the stored code stays');
	assert.deepEqual(sent(stored, 'Warfarin', match, false), { ...match, codes: null, ingredient: null }, 'the match replaces it');
	assert.deepEqual(sent(undefined, 'Warfarin', match, false), match, 'a new medicine has no old codes');
	// an ingredient names the old drug as well as a code does
	const named = { name: 'Zocor', ingredient: 'simvastatin' };
	assert.deepEqual(sent(named, 'Zorvexil', null, false), { code_system: null, code: null, codes: null, ingredient: null });
	assert.deepEqual(sent(named, 'Zorvexil', null, true), {});
	assert.deepEqual(entry.savedIdentity({ ...stored, ...named, codes: [{ code: '36567' }, { code: 'C10AA01' }] }), ['36567', 'simvastatin', 'C10AA01']);
	for (const l of LANGS) assert.ok((l.table as Record<string, string>).med_code_keep?.includes('{saved}'), l.code);
	// another field corrected, a medicine with no code, and a new medicine: nothing is sent
	assert.deepEqual(sent(stored, ' Zocor ', null, false), {});
	assert.deepEqual(sent({ name: 'Zocor' }, 'Zorvexil', null, false), {});
	assert.deepEqual(sent(undefined, 'Zorvexil', null, false), {});
	const src = readFileSync(new URL('../src/lib/components/ManualEntry.svelte', import.meta.url), 'utf8');
	assert.match(src, /\{#if renamed && !\(match && useMedCode\)\}/, 'the form shows the choice');
	assert.match(src, /med_code_keep/);
	// taking the match removes the saved ingredient and the other codes: the form names them
	assert.match(src, /\{:else if replaced\.length\}\s*<div class="mecheck">\{tf\('med_code_goes'/);
	for (const l of LANGS) assert.ok((l.table as Record<string, string>).med_code_goes?.includes('{saved}'), l.code);
	// the answer belongs to the name it was given for: a late match does not undo it, a new name asks again
	assert.match(src, /if \(m\) useMedCode = keepFor !== name;/);
	assert.match(src, /const keepSavedCode = \$derived\(keepFor !== null && keepFor === /);
});
