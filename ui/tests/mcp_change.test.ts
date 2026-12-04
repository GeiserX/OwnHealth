// An agent's family correction can change fields it does not name. The review card lists them
// with their current values, so the reviewer sees what approval clears or sets.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { changeRows } from '../src/lib/logic/mcp_change.ts';

const shown = (rows: ReturnType<typeof changeRows>) =>
	rows.map((r) => [r.field, r.hasBefore ? r.before : '—', r.after]);

test('a birth year change shows the birth date and precision it clears', () => {
	const rows = changeRows({
		draft: { fields: { born_year: 1880 } },
		previous_fields: { relationship: 'FTH', born_year: 1881, born_date: '1881-05-10', born_precision: 'day' },
	});
	assert.deepEqual(shown(rows), [
		['born_year', 1881, 1880],
		['born_date', '1881-05-10', null],
		['born_precision', 'day', null],
	]);
	assert.deepEqual(rows.map((r) => r.implied), [false, true, true]);
});

test('a new birth date shows the birth year and precision it sets', () => {
	const rows = changeRows({
		draft: { fields: { born_date: '1879-03' } },
		previous_fields: { relationship: 'FTH', born_year: 1881, born_date: '1881-05-10', born_precision: 'day' },
	});
	assert.deepEqual(shown(rows), [
		['born_date', '1881-05-10', '1879-03'],
		['born_year', 1881, 1879],
		['born_precision', 'day', 'month'],
	]);
});

test('a field approval leaves as it is gets no row', () => {
	// same birth year, and a death date whose precision stays the same
	const rows = changeRows({
		draft: { fields: { born_date: '1881-02-01', death_date: '1950-06-02' } },
		previous_fields: { born_year: 1881, born_date: '1881-05-10', born_precision: 'day', death_date: '1950-01-01', death_precision: 'day' },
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
