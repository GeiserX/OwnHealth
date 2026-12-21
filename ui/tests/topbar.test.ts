// The top bar's "As of" showed the UTC day, so near midnight it read yesterday or tomorrow; and
// "To review 0" stayed amber when nothing waited.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { todayIso } from '../src/lib/logic/people.ts';

const layout = readFileSync(new URL('../src/routes/+layout.svelte', import.meta.url), 'utf8');

test('"As of" is the local calendar day', () => {
	assert.match(layout, /const today = todayIso\(\);/);
	assert.doesNotMatch(layout, /toISOString\(\)\.slice\(0, 10\)/);
	// 23:30 local on 31 Dec is still 31 Dec, whatever the UTC day
	assert.equal(todayIso(new Date(2026, 11, 31, 23, 30)), '2026-12-31');
	assert.equal(todayIso(new Date(2027, 0, 1, 0, 15)), '2027-01-01');
});

test('the review count is amber only while something waits', () => {
	assert.match(layout, /stroke=\{me\?\.review_open \? '#e0a84a' : 'currentColor'\}/);
	assert.match(layout, /style:color=\{me\.review_open \? 'var\(--watch\)' : undefined\}/);
});
