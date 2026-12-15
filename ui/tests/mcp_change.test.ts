// An agent's family correction can change fields it does not name. The review card lists them
// with their current values and the values approval stores, as the server sends them.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { changeRows, dailySeriesLabel, storedValuesUnknown } from '../src/lib/logic/mcp_change.ts';
import { dict } from '../src/lib/i18n/dict.ts';

const shown = (rows: ReturnType<typeof changeRows>) =>
	rows.map((r) => [r.field, r.hasBefore ? r.before : '—', r.after]);

test('a birth year change shows the year-precision date approval stores', () => {
	const rows = changeRows({
		draft: { fields: { born_year: 1880 } },
		previous_fields: { relationship: 'FTH', born_year: 1881, born_date: '1881-05-10', born_precision: 'day' },
		next_fields: { born_year: 1880, born_date: '1880', born_precision: 'year' },
	});
	assert.deepEqual(shown(rows), [
		['born_year', 1881, 1880],
		['born_date', '1881-05-10', '1880'],
		['born_precision', 'day', 'year'],
	]);
	assert.deepEqual(rows.map((r) => r.implied), [false, true, true]);
});

test('a new birth date shows the birth year it sets, also when there was none', () => {
	const rows = changeRows({
		draft: { fields: { born_date: '1879-03' } },
		previous_fields: { relationship: 'MTH', born_year: null, born_date: null, born_precision: null },
		next_fields: { born_year: 1879, born_date: '1879-03', born_precision: 'month' },
	});
	assert.deepEqual(shown(rows), [
		['born_date', null, '1879-03'],
		['born_year', null, 1879],
		['born_precision', null, 'month'],
	]);
});

test('a new birth date shows the death age the dates now imply', () => {
	const rows = changeRows({
		draft: { fields: { born_date: '1879-03' } },
		previous_fields: { born_year: 1881, born_date: '1881-05-10', born_precision: 'day', death_age: 69 },
		next_fields: { born_year: 1879, born_date: '1879-03', born_precision: 'month', death_age: 71 },
	});
	assert.deepEqual(rows.at(-1), { field: 'death_age', before: 69, hasBefore: true, after: 71, implied: true });
});

test('a field approval leaves as it is gets no row', () => {
	// the server sends no next value for the birth year or the death precision
	const rows = changeRows({
		draft: { fields: { born_date: '1881-02-01', death_date: '1950-06-02' } },
		previous_fields: { born_date: '1881-05-10', death_date: '1950-01-01' },
		next_fields: { born_date: '1881-02-01', death_date: '1950-06-02' },
	});
	assert.deepEqual(
		rows.map((r) => r.field),
		['born_date', 'death_date'],
	);
});

test('a retraction lists the snapshot without before values', () => {
	const rows = changeRows({ draft: { fields: null }, previous_fields: { relationship: 'FTH', notes: 'Synthetic' } });
	assert.deepEqual(shown(rows), [
		['relationship', '—', 'FTH'],
		['notes', '—', 'Synthetic'],
	]);
});

test('a relative proposed before the server sent stored values says it cannot show them', () => {
	const old = {
		draft: { record_kind: 'family_member', fields: { death_date: '1950' } },
		previous_fields: { relationship: 'FTH', deceased: false },
	};
	assert.equal(storedValuesUnknown(old), true);
	assert.equal(storedValuesUnknown({ ...old, next_fields: null }), true);
	// a change that only attaches a file stores no field, and the server says so with an empty map
	assert.equal(
		storedValuesUnknown({
			...old,
			draft: { record_kind: 'family_member', fields: { attach_document_ids: ['synthetic-doc'] } },
			next_fields: {},
		}),
		false,
	);
	assert.equal(
		storedValuesUnknown({ ...old, next_fields: { deceased: true, death_date: '1950', death_precision: 'year' } }),
		false,
	);
	// a retraction stores nothing, and other kinds never send stored values
	assert.equal(storedValuesUnknown({ ...old, draft: { record_kind: 'family_member', fields: null } }), false);
	assert.equal(storedValuesUnknown({ ...old, draft: { record_kind: 'procedure', fields: { text: 'x' } } }), false);
});

test('a death date on a living relative shows the deceased flag approval sets', () => {
	const rows = changeRows({
		draft: { record_kind: 'family_member', fields: { death_date: '1950' } },
		previous_fields: { relationship: 'FTH', deceased: false, death_date: null, death_precision: null },
		next_fields: { deceased: true, death_date: '1950', death_precision: 'year' },
	});
	assert.deepEqual(shown(rows), [
		['death_date', null, '1950'],
		['deceased', false, true],
		['death_precision', null, 'year'],
	]);
});

test('every field of a relative change has a heading of its own', () => {
	// the fields `get_family_history` changes accept (family_records.rs MEMBER_FIELDS); every
	// other language must carry the same keys (langs.test.ts)
	const fields = [
		'ancestor_record', 'relationship', 'display_name', 'sex_at_birth', 'born_year', 'born_date', 'born_precision',
		'born_place', 'deceased', 'death_age', 'death_date', 'death_precision', 'death_place', 'notes',
		'attach_document_ids', 'detach_document_ids', 'linked_profile', 'conditions', 'sensitivity',
	];
	const missing = fields.filter((f) => !(`i2_mc_${f}` in dict.en) || !(`i2_mc_${f}` in dict.es));
	assert.deepEqual(missing, []);
});

test('a daily correction card names the series it corrects', () => {
	const change = (previous: Record<string, unknown>) => ({
		draft: { record_kind: 'wearable_derived_day', fields: { value: 41 } },
		previous_fields: { date: '2026-03-29', metric: 'steps', statistic: 'sum', unit: 'count', row: 2, value: 560, ...previous }
	});
	assert.equal(
		dailySeriesLabel(change({ source: 'Sample phone', method_key: 'step-sum', method_version: '1' })),
		'Sample phone · step-sum (1)'
	);
	assert.equal(dailySeriesLabel(change({})), null);
	assert.equal(dailySeriesLabel({ draft: { record_kind: 'condition' }, previous_fields: { source: 'x', method_key: 'y' } }), null);
});
