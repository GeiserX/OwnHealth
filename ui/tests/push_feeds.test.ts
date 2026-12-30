// The phone feeds on the Connections screen: how long a feed may bring no new readings before a notice
// opens, and the line the Wearables page shows while a feed is silent.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { MAX_HOURS, MIN_HOURS, SUGGESTED_HOURS, expectedHours, hourChoices, hoursText, withExpected } from '../src/lib/logic/push_feeds.ts';

const read = (p: string) => readFileSync(new URL(`../src/${p}`, import.meta.url), 'utf8');

test('a feed names its interval, or has none; a value the server refuses is none', () => {
	assert.equal(expectedHours({ expected_hours: 12 }), 12);
	for (const config of [undefined, null, {}, { expected_hours: null }, { expected_hours: '12' }, { expected_hours: 5 }, { expected_hours: 721 }, { expected_hours: 12.5 }])
		assert.equal(expectedHours(config), null, JSON.stringify(config));
});

test('the select offers only intervals the server takes, and keeps one set through the API', () => {
	assert.ok(hourChoices(null).includes(SUGGESTED_HOURS));
	assert.ok(hourChoices(null).every((h) => Number.isInteger(h) && h >= MIN_HOURS && h <= MAX_HOURS));
	assert.deepEqual(hourChoices(24), hourChoices(null));
	assert.deepEqual(
		hourChoices(100).filter((h) => !hourChoices(null).includes(h)),
		[100]
	);
	assert.deepEqual(hourChoices(100), [...hourChoices(100)].sort((a, b) => a - b));
});

test('saving an interval keeps every other setting, and no notice removes the key', () => {
	const stored = { note: 'kept', expected_hours: 12 };
	assert.deepEqual(withExpected(stored, 48), { note: 'kept', expected_hours: 48 });
	assert.deepEqual(withExpected(stored, null), { note: 'kept' });
	assert.deepEqual(withExpected(null, 6), { expected_hours: 6 });
	assert.deepEqual(stored, { note: 'kept', expected_hours: 12 }, 'the stored config is not changed');
});

test('an interval reads in hours up to two days and in days after that', () => {
	assert.equal(hoursText(SUGGESTED_HOURS, 'en'), '36 hours');
	assert.equal(hoursText(48, 'en'), '2 days');
	assert.equal(hoursText(100, 'en'), '100 hours');
	assert.equal(hoursText(168, 'es'), '7 días');
});

test('the bounds are the server rule, and the server has no interval of its own', () => {
	const rust = readFileSync(new URL('../../server/crates/ownhealth-core/src/feeds.rs', import.meta.url), 'utf8');
	assert.match(rust, new RegExp(`EXPECTED_HOURS: RangeInclusive<i64> = ${MIN_HOURS}\\.\\.=${MAX_HOURS};`));
	assert.doesNotMatch(rust, /DEFAULT_EXPECTED/);
});

test('the Connections and Wearables screens show it, in every language, and never guess about the person', () => {
	assert.match(read('routes/connections/+page.svelte'), /<PushFeeds \/>/);
	const card = read('lib/components/PushFeeds.svelte');
	assert.match(card, /<option value="">\{t\('pf_none'\)\}/, 'a feed without an interval reads as no notice');
	assert.match(card, /h === SUGGESTED_HOURS \? tf\('pf_suggested'/);
	assert.match(read('routes/wearables/+page.svelte'), /no_new_readings/);
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		for (const key of ['pf_h', 'pf_sub', 'pf_expect', 'pf_none', 'pf_suggested', 'pf_off', 'pf_saved', 'pf_quiet']) assert.ok(table[key]?.trim(), `${l.code}: ${key}`);
		assert.ok(table.pf_quiet.includes('{name}') && table.pf_quiet.includes('{since}'), l.code);
		assert.ok(table.pf_suggested.includes('{time}'), l.code);
	}
	const en = LANGS.find((l) => l.code === 'en')?.table as Record<string, string>;
	assert.doesNotMatch(en.pf_quiet + en.pf_sub, /\b(wear|wore|worn|not used|did not use)\b/i);
});
