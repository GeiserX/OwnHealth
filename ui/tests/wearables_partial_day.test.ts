// A day whose source has data in clearly fewer hours than another device: the card counts such days among
// the days on screen, and the table names both devices with their hours. It never claims a device was off.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { gapText, partialDays } from '../src/lib/logic/health.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

const page = readFileSync(new URL('../src/routes/wearables/+page.svelte', import.meta.url), 'utf8');
const partial_day = { hours_with_data: 5, other_source_id: 2, other_device: 'iPhone', other_hours_with_data: 14, gaps: [{ from: '12:00', to: '21:00' }] };

test('only the days on screen that the server marks are counted', () => {
	const series = [{ partial_day }, {}, { partial_day }, {}];
	assert.equal(partialDays(series), 2);
	assert.equal(partialDays(series.slice(-1)), 0);
	assert.equal(partialDays([]), 0);
	assert.match(page, /partial: partialDays\(ser\)/);
});

test('the gaps read as the local hours the server gives', () => {
	assert.equal(gapText(partial_day.gaps), '12:00–21:00');
	assert.equal(gapText([{ from: '00:00', to: '07:00' }, { from: '22:00', to: '24:00' }]), '00:00–07:00, 22:00–24:00');
});

test('the card and the day in the table say it, in every language, with both hour counts and the gaps', () => {
	assert.match(page, /\{#if c\?\.partial\}/);
	assert.match(page, /tf\('h1_w_partial', \{ n: c\.partial \}\)/);
	assert.match(page, /tf\('h1_w_t_partial', \{ h: r\.partial\.hours_with_data, o: providerName\(r\.partial\.other_device\), m: r\.partial\.other_hours_with_data, g: gapText\(r\.partial\.gaps\) \}\)/);
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		assert.ok(table.h1_w_partial.includes('{n}'), l.code);
		for (const k of ['{h}', '{o}', '{m}', '{g}']) assert.ok(table.h1_w_t_partial.includes(k), `${l.code} ${k}`);
	}
});
