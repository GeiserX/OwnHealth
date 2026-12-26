// #650: what Import & review shows of a changed value, and when its accept leads to the document first.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { amendedAsks, amendedValue } from '../src/lib/logic/amended_report.ts';

const payload = (ok: boolean, before: unknown = '92') => ({
	observation: { printed_name: 'Glucosa', printed_value: '99', printed_unit: 'mg/dL', effective_at: '2025-03-11T00:00:00+00:00' },
	checks: [{ name: 'dates', ok }],
	old_printed_value: before,
	old_printed_unit: 'mmol/L',
	old_effective_date: '2025-03-12'
});

const write = (value: number, decimals: number) => value.toFixed(decimals).replace('.', ',');

test('a changed value shows both values, each with its own unit and day', () => {
	assert.deepEqual(amendedValue({ kind: 'amended_report', payload: payload(true) }, write), {
		name: 'Glucosa', after: '99 mg/dL', before: '92 mmol/L', corrected: false, day: '2025-03-11', beforeDay: '2025-03-12'
	});
	assert.equal(amendedValue({ kind: 'amended_report', payload: payload(true, null) }, write)?.before, null);
	assert.equal(amendedValue({ kind: 'candidate_row', payload: payload(true) }, write), null);
	assert.deepEqual(amendedValue({ kind: 'amended_report', payload: {} }, write), { name: '', after: '', before: null, corrected: false, day: '', beforeDay: '' });
});

test('a value corrected by hand shows as it is stored, and says so', () => {
	const shown = (corrected: boolean, value: Record<string, unknown>) => {
		const seen = amendedValue({ kind: 'amended_report', payload: { ...payload(true), old_corrected: corrected, old_value: value } }, write);
		return [seen?.before, seen?.corrected];
	};
	const stored = { printed_value: '92', printed_unit: 'mmol/L', value_num: 89.5, value_cmp: null, value_text: null, unit_ucum: null };
	assert.deepEqual(shown(true, stored), ['89,5 mmol/L', true]);
	assert.deepEqual(shown(true, { ...stored, value_num: 0.005, value_cmp: '<=', unit_ucum: '10*3/uL' }), ['≤0,005 ×10³/µL', true]);
	assert.deepEqual(shown(true, { ...stored, value_num: 1e-7 }), ['0,0000001 mmol/L', true]);
	assert.deepEqual(shown(true, { ...stored, value_num: null, value_text: 'negative' }), ['negative mmol/L', true]);
	// not corrected: as its report prints it, in the version that is stored now
	assert.deepEqual(shown(false, { ...stored, printed_value: '92.0', value_num: 92 }), ['92.0 mmol/L', false]);
});

test('its accept leads to the document while the date order may wait', () => {
	// the document is not read: only the date check of the row says something
	assert.equal(amendedAsks(payload(false), null), true);
	assert.equal(amendedAsks(payload(true), null), false);
	assert.equal(amendedAsks({}, null), false);
	// the document is read: its answer counts
	assert.equal(amendedAsks(payload(false), false), false);
	assert.equal(amendedAsks(payload(true), true), true);
});
