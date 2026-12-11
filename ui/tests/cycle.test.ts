import assert from 'node:assert/strict';
import test from 'node:test';
import type { CycleEntry, CyclePeriod, ImportPlan } from '../src/lib/api/cycle.ts';
import {
	addDays,
	bound,
	conflictLines,
	dayState,
	entriesByDay,
	entryBody,
	entryIsEmpty,
	monthGrid,
	monthOf,
	painIsValid,
	periodCycles,
	shiftMonth,
	storedBound,
	writes
} from '../src/routes/cycle/cycle.ts';

const version = { lifecycle: 'current', status_reason: null, supersedes: null, src: 'src_t', recorded_at: '2026-09-01T10:00:00Z' } as const;
const entry = (id: string, date: string, lifecycle: CycleEntry['lifecycle'] = 'current'): CycleEntry => ({
	...version,
	lifecycle,
	id,
	date,
	flow: 'light',
	pain: null,
	symptoms: [],
	note: null
});
const period = (start_on: string, end_on: string | null, start_precision: CyclePeriod['start_precision'] = 'day'): CyclePeriod => ({
	...version,
	id: 'p-' + start_on,
	start_on,
	end_on,
	start_precision,
	end_precision: end_on ? start_precision : null,
	classification: 'reported'
});

test('a month grid starts on Monday and pads both ends', () => {
	const weeks = monthGrid('2026-09');
	assert.equal(weeks[0][0], null); // 1 September 2026 is a Tuesday
	assert.equal(weeks[0][1], '2026-09-01');
	assert.equal(weeks.at(-1)?.filter(Boolean).at(-1), '2026-09-30');
	assert.ok(weeks.every((w) => w.length === 7));
	assert.deepEqual(monthOf('2024-02-10'), { month: '2024-02', first: '2024-02-01', last: '2024-02-29' });
	assert.equal(shiftMonth('2026-01', -1), '2025-12');
	assert.equal(shiftMonth('2026-12', 1), '2027-01');
	assert.equal(addDays('2026-02-28', 1), '2026-03-01');
});

test('a stored period never turns its days into logged days, and a day with nothing is unknown', () => {
	const entries = entriesByDay([entry('a', '2026-09-01'), entry('b', '2026-09-02', 'superseded')]);
	const periods = [period('2026-09-01', '2026-09-05'), period('2026-08-01', '2026-08-31', 'month')];
	const today = '2026-09-20';
	assert.equal(dayState('2026-09-01', today, entries, periods), 'logged');
	// the superseded version is no current entry
	assert.equal(dayState('2026-09-02', today, entries, periods), 'period');
	assert.equal(dayState('2026-09-06', today, entries, periods), 'unknown');
	// a period known only by its month says nothing about one day
	assert.equal(dayState('2026-08-10', today, entries, periods), 'unknown');
	assert.equal(dayState('2026-09-21', today, entries, periods), 'future');
	// an open period has no known days
	assert.equal(dayState('2026-09-11', today, entries, [period('2026-09-10', null)]), 'unknown');
});

test('a coarse bound shows as precisely as it is known and stores its widest day', () => {
	assert.equal(bound('2019-01-01', 'year', 'en-GB'), '2019');
	assert.equal(bound('2025-11-01', 'month', 'en-GB'), 'November 2025');
	assert.equal(bound('2025-11-01', 'month', 'es-ES'), 'noviembre de 2025');
	assert.equal(storedBound('2025-11', 'month', false), '2025-11-01');
	assert.equal(storedBound('2025-11', 'month', true), '2025-11-30');
	assert.equal(storedBound('2019', 'year', true), '2019-12-31');
	assert.equal(storedBound('2025-11-14', 'day', true), '2025-11-14');
});

test('the entry form sends empty fields as null and symptoms in catalogue order', () => {
	const body = entryBody('2026-09-01', { flow: '', pain: ' ', symptoms: new Set(['fatigue', 'cramps']), note: '  ' }, ['cramps', 'headache', 'fatigue']);
	assert.deepEqual(body, { date: '2026-09-01', flow: null, pain: null, symptoms: ['cramps', 'fatigue'], note: null });
	assert.equal(entryIsEmpty(body), false);
	assert.equal(entryIsEmpty({ ...body, symptoms: [] }), true);
	assert.equal(entryBody('2026-09-01', { flow: 'heavy', pain: '0', symptoms: new Set(), note: 'x' }, []).pain, 0);
	assert.ok(painIsValid('') && painIsValid('0') && painIsValid('10'));
	assert.ok(!painIsValid('11') && !painIsValid('2.5') && !painIsValid('-1') && !painIsValid('x'));
});

test('only new, matching and replaced rows write; a kept difference writes nothing', () => {
	const row = (line: number, action: ImportPlan['rows'][number]['action']) => ({
		line,
		record: 'day' as const,
		item_id: null,
		action,
		values: null,
		existing: null,
		problems: [],
		ignored: []
	});
	const plan = {
		sha256: '',
		columns: [],
		unknown_columns: [],
		fingerprint: 'f',
		counts: { days: 5, periods: 0, new: 1, unchanged: 1, corroborate: 1, conflict: 2, invalid: 0 },
		rows: [row(2, 'new'), row(3, 'unchanged'), row(4, 'corroborate'), row(5, 'conflict'), row(6, 'conflict')]
	} satisfies ImportPlan;
	assert.deepEqual(conflictLines(plan), [5, 6]);
	assert.equal(writes(plan, {}), 2);
	assert.equal(writes(plan, { 5: 'replace', 6: 'keep' }), 3);
	assert.equal(writes({ ...plan, rows: [row(3, 'unchanged'), row(5, 'conflict')] }, { 5: 'keep' }), 0);
});

test('cycles run between period starts, newest first, and a long stretch is a gap', () => {
	const cycles = periodCycles([period('2026-09-01', '2026-09-05'), period('2026-08-04', '2026-08-08'), period('2026-01-01', '2026-01-31', 'month')]);
	assert.deepEqual(
		cycles.map((c) => [c.start_on, c.length_days, c.gap, c.uncertain]),
		[
			['2026-08-04', 28, false, false],
			['2026-01-01', 215, true, true]
		]
	);
});
