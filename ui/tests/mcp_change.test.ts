// An agent's family correction can change fields it does not name. The review card lists them
// with their current values and the values approval stores, as the server sends them.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { changeRows } from '../src/lib/logic/mcp_change.ts';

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
