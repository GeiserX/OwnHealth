// A new profile's dashboard offers the ways data comes in as buttons, and "Add a value by hand" opens the form.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';

const read = (p: string) => readFileSync(new URL(p, import.meta.url), 'utf8');

test('the empty dashboard leads with an upload button and the other ways in', () => {
	const dash = read('../src/routes/+page.svelte');
	const card = dash.slice(dash.indexOf('{#if blank}'), dash.indexOf('{/if}', dash.indexOf('class="go"')));
	assert.match(card, /<a class="btn pri" href="\/import-review">\{t\('h1_go_upload'\)\}<\/a>/);
	for (const to of ['/biomarkers?add=1', '/inbox', '/genome', '/family']) assert.ok(card.includes(`href="${to}"`), to);
	// a viewer cannot add data, so sees no buttons
	assert.match(card, /\{#if profile\.role !== 'viewer'\}/);
});

test('?add=1 opens the hand-entry form on Biomarkers', () => {
	assert.match(read('../src/routes/biomarkers/+page.svelte'), /let adding = \$state\(page\.url\.searchParams\.get\('add'\) === '1'\)/);
});

test('every button label exists in English and Spanish', () => {
	for (const k of ['h1_go_upload', 'h1_go_manual', 'h1_go_inbox', 'h1_go_genome', 'h1_go_family', 'h1_go_d'] as const) assert.ok(dict.en[k] && dict.es[k], k);
});
