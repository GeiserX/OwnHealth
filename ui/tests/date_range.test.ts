// One rule for every record with a start and an end: the end is never before the start. The forms check
// it with the same table the server uses, so a person sees it before saving, in their language.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { RANGES, endBeforeStart, endMin, rangeError, rangeFields } from '../src/lib/logic/date_range.ts';
import { validityKey } from '../src/lib/logic/validity.ts';
import { LANGS } from '../src/lib/i18n/langs.ts';

test('the forms list the same record kinds and fields as the server', () => {
	const rust = readFileSync(new URL('../../server/crates/ownhealth-core/src/date_range.rs', import.meta.url), 'utf8');
	const server = [...rust.matchAll(/\("(\w+)", "(\w+)", "(\w+)"\)/g)].map((m) => [m[1], m[2], m[3]]);
	assert.ok(server.length >= 5, 'the Rust table was not found');
	assert.deepEqual(RANGES.map((r) => [...r]), server);
});

test('an end before the start is caught, the same day and unknown dates are fine', () => {
	assert.equal(rangeError('condition', { onset: '2020-02-01', abatement: '2019-01-01' }), 'abatement');
	assert.equal(rangeError('medication', { started: '2020-02-01', stopped: '2020-02-01' }), null);
	assert.equal(rangeError('medication', { started: null, stopped: '2020-02-01' }), null);
	assert.equal(rangeError('supplement_plan', { starts_on: '2024-05-02', ends_on: '2024-05-01' }), 'ends_on');
	assert.equal(rangeError('allergy', { onset: '2020-02-01' }), null);
	assert.deepEqual(rangeFields('visit'), { start: 'period_start', end: 'period_end' });
	// times compare as instants; a day against a time, by the day
	assert.ok(endBeforeStart('2026-05-12T10:00:00+01:00', '2026-05-12T08:30:00Z'));
	assert.ok(!endBeforeStart('2026-05-12T10:00:00+01:00', '2026-05-12T09:30:00Z'));
	assert.ok(!endBeforeStart('2026-05-12', '2026-05-12T00:30:00Z'));
	assert.ok(endBeforeStart('2026-05-12', '2026-05-11T23:30:00Z'));
	assert.equal(endMin('2020-02-01'), '2020-02-01');
	assert.equal(endMin(''), undefined);
});

test('the date range error is said in every language', () => {
	for (const l of LANGS) {
		const w = (l.table as Record<string, string>).err_date_range;
		assert.ok(w && w.trim(), `${l.code}: no words`);
	}
});

// The browser's own bubble follows the browser's language; ours follows the page.
test('a field that fails gets our words, with the limit it broke', () => {
	assert.deepEqual(validityKey({ valueMissing: true }, { type: 'text' }), { key: 'val_required' });
	assert.deepEqual(validityKey({ rangeUnderflow: true }, { type: 'date', min: '2020-02-01' }), { key: 'val_date_min', vars: { min: '2020-02-01' } });
	assert.deepEqual(validityKey({ rangeOverflow: true }, { type: 'number', max: '68' }), { key: 'val_num_max', vars: { max: '68' } });
	// a date with a time names the time too: an end at 09:00 on the start's day reads "on or after ... 10:00"
	assert.deepEqual(validityKey({ rangeOverflow: true }, { type: 'datetime-local', max: '2026-05-12T10:00' }), { key: 'val_date_max', vars: { max: '2026-05-12 10:00' } });
	assert.deepEqual(validityKey({ rangeUnderflow: true }, { type: 'datetime-local', min: '2026-05-12T10:00' }), { key: 'val_date_min', vars: { min: '2026-05-12 10:00' } });
	assert.deepEqual(validityKey({ patternMismatch: true }, { type: 'text' }), { key: 'val_format' });
	assert.equal(validityKey({}, { type: 'text' }), null);
	for (const l of LANGS) {
		for (const k of ['val_required', 'val_date_min', 'val_date_max', 'val_num_min', 'val_num_max', 'val_format']) {
			assert.ok((l.table as Record<string, string>)[k]?.trim(), `${l.code}: ${k}`);
		}
	}
});
