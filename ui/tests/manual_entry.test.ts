// Entering records by hand: no date is made up, a medicine can be marked as no longer taken without an
// end date, a procedure has its own form, and a half-typed form survives a switch of kind.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { FIELDS, draftAfterSave, fieldText, fieldsOf, medStatus, pendingKind, recordBody, switchKind, type EntryKind, type Fields } from '../src/lib/logic/manual_entry.ts';
import { courseDates, historyGroups, medicationState, type MedRecord } from '../src/lib/logic/meds.ts';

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
