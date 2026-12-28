// #650: what Import & review shows of a changed value, and when its accept leads to the document first.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { amendedAsks, amendedValue, earlierFields } from '../src/lib/logic/amended_report.ts';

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
		name: 'Glucosa', after: '99 mg/dL', before: '92 mmol/L', corrected: false, day: '2025-03-11', beforeDay: '2025-03-12', takeOn: null
	});
	assert.equal(amendedValue({ kind: 'amended_report', payload: payload(true, null) }, write)?.before, null);
	assert.equal(amendedValue({ kind: 'candidate_row', payload: payload(true) }, write), null);
	assert.deepEqual(amendedValue({ kind: 'amended_report', payload: {} }, write), { name: '', after: '', before: null, corrected: false, day: '', beforeDay: '', takeOn: null });
});

test('a changed value without a read date shows no day, and its accept names the day of the value it replaces', () => {
	const shown = (detail: string, more: Record<string, unknown> = {}) => {
		const value = amendedValue({ kind: 'amended_report', payload: { ...payload(true), checks: [{ name: 'dates', ok: false, detail }], ...more } }, write);
		return [value?.day, value?.takeOn];
	};
	assert.deepEqual(shown('no collection date found'), ['', '2025-03-12']);
	// the earlier result was withdrawn: the server names no day, and there is none to accept the value on
	assert.deepEqual(shown('no collection date found', { old_effective_date: null }), ['', '']);
	assert.deepEqual(shown('collection date after report date'), ['2025-03-11', null]);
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

/** The earlier result as the server names it, equal to the new one of `card` in every field. */
const stored = {
	printed_name: 'Glucosa', effective_at: '2025-03-11T00:00:00+00:00', effective_precision: 'date', effective_offset_minutes: null,
	printed_ref_range: '70 - 100', ref_low: '70', ref_high: '100', printed_flag: null, loinc: '2345-7', alias_group: 'glucose@other',
	specimen: null, method: null, value_code: null
};
const card = (old: unknown, seen: Record<string, unknown> = {}, more: Record<string, unknown> = {}) => ({
	kind: 'amended_report',
	payload: {
		observation: {
			printed_name: 'Glucosa', effective_at: '2025-03-11T00:00:00+00:00', printed_ref_range: '70 - 100', ref_low: '70.0', ref_high: 100,
			loinc: '2345-7', alias_group: 'glucose@synthetic-lab', ...seen
		},
		effective_precision: 'date', old_fields: old, ...more
	}
});
const lines = (...args: Parameters<typeof card>) => earlierFields(card(...args), write).map((f) => [f.key, f.before, f.after]);

test('only the fields of the earlier result that read another way are shown', () => {
	assert.deepEqual(lines(stored), []);
	// the server names none, or the item is of another kind
	assert.deepEqual(lines(null), []);
	assert.deepEqual(earlierFields({ ...card({ ...stored, method: 'x' }), kind: 'candidate_row' }, write), []);
	for (const [field, key] of [['printed_flag', 'i2_ar_flag'], ['specimen', 'i2_ar_specimen'], ['method', 'i2_rd_f_method'], ['value_code', 'i2_ar_code']]) {
		assert.deepEqual(lines({ ...stored, [field]: 'H' }), [[key, 'H', '']], field);
		assert.deepEqual(lines(stored, { [field]: 'H' }), [[key, '', 'H']], field);
	}
	assert.deepEqual(lines({ ...stored, printed_name: 'Glucose', loinc: '2339-0', alias_group: 'glucose_blood@other' }), [
		['i2_h_name', 'Glucose', 'Glucosa'], ['i2_loinc_code', '2339-0', '2345-7'], ['i2_group_key', 'glucose_blood', 'glucose']
	]);
});

test('a range shows as printed, with its limits when the print alone does not tell the two apart', () => {
	assert.deepEqual(lines({ ...stored, printed_ref_range: '65 - 99', ref_low: '65', ref_high: '99' }), [['i2_range', '65 - 99 (65–99)', '70 - 100 (70–100)']]);
	assert.deepEqual(lines({ ...stored, ref_low: '65.5' }), [['i2_range', '70 - 100 (65,5–100)', '70 - 100 (70–100)']]);
	assert.deepEqual(lines({ ...stored, printed_ref_range: null, ref_low: null }), [['i2_range', '≤100', '70 - 100 (70–100)']]);
	// a hidden range and no range look the same, and the words fit both
	const [hidden] = earlierFields(card({ ...stored, printed_ref_range: null, ref_low: null, ref_high: null }), write);
	assert.deepEqual([hidden.before, hidden.absent], ['', 'i2_ar_no_range']);
});

test('a time shows as its place wrote it, and only when the source states one', () => {
	const at = (effective_at: string, effective_precision: string, effective_offset_minutes: number | null = null) => ({ ...stored, effective_at, effective_precision, effective_offset_minutes });
	const exact = { effective_precision: 'exact' };
	assert.deepEqual(lines(at('2025-03-11T08:15:00+00:00', 'exact', 60)), [['i2_a_time', '09:15', '']]);
	assert.deepEqual(lines(at('2025-03-11T08:15:00+00:00', 'exact', 60), { effective_at: '2025-03-11T09:15:00+01:00' }, exact), []);
	assert.deepEqual(lines(at('2025-03-11T08:15:30+00:00', 'exact', 60), { effective_at: '2025-03-11T09:15:00+01:00' }, exact), [['i2_a_time', '09:15:30', '09:15']]);
	// the same clock in two zones is not the same time
	assert.deepEqual(lines(at('2025-03-11T12:45:00+00:00', 'exact', -210), { effective_at: '2025-03-11T09:15:00+01:00' }, exact), [['i2_a_time', '09:15 -03:30', '09:15 +01:00']]);
	// a row without a read date holds the clock of its import, which is no time of the sample
	const undated = { effective_precision: 'unspecified', checks: [{ name: 'dates', ok: false, detail: 'no collection date found' }] };
	assert.deepEqual(lines(stored, { effective_at: '2026-01-07T16:42:09+00:00' }, undated), []);
	// a stated midnight is a time; an unspecified one is a day alone
	assert.deepEqual(lines(at('2025-03-11T00:00:00+00:00', 'exact', 0)), [['i2_a_time', '00:00', '']]);
	assert.deepEqual(lines(at('2025-03-11T00:00:00+00:00', 'unspecified')), []);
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
