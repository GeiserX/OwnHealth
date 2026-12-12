// A wearable that stopped syncing: the last days of its series hold no value, older ones do. The chart
// says when the latest value was and can show the days up to it, instead of a bare "no values".
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { chartDays, staleLatest } from '../src/routes/wearables/scores.ts';

const day = (i: number, value: number | null) => ({ date: `2026-10-${String(i).padStart(2, '0')}`, value });
// values on 1 to 10 October, nothing from 11 to 30
const series = Array.from({ length: 30 }, (_, i) => day(i + 1, i < 10 ? 60 + i : null));

test('an empty window with older values names the latest day', () => {
	assert.equal(staleLatest(series, 7), '2026-10-10');
	assert.equal(staleLatest(series, 25), null);
	assert.equal(staleLatest(series.map((p) => ({ ...p, value: null })), 7), null);
});

test('the chart can show the days that end on the latest value', () => {
	assert.deepEqual(chartDays(series, 7, false).map((p) => p.date), series.slice(-7).map((p) => p.date));
	const older = chartDays(series, 7, true);
	assert.equal(older.length, 7);
	assert.equal(older[0].date, '2026-10-04');
	assert.equal(older[6].date, '2026-10-10');
	// fewer days than asked when the series starts later
	assert.equal(chartDays(series, 20, true).length, 10);
});
