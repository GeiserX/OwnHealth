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

test('a changed value shows both values, each with its own unit and day', () => {
	assert.deepEqual(amendedValue({ kind: 'amended_report', payload: payload(true) }), {
		name: 'Glucosa', after: '99 mg/dL', before: '92 mmol/L', day: '2025-03-11', beforeDay: '2025-03-12'
	});
	assert.equal(amendedValue({ kind: 'amended_report', payload: payload(true, null) })?.before, null);
	assert.equal(amendedValue({ kind: 'candidate_row', payload: payload(true) }), null);
	assert.deepEqual(amendedValue({ kind: 'amended_report', payload: {} }), { name: '', after: '', before: null, day: '', beforeDay: '' });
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
