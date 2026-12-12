// The Wearables page with no device data: someone who manages the profile gets each way in by name
// (an export, a phone push or Nightscout in Inbox, Open Wearables); a viewer is told who can add data,
// never sent to a page that refuses them (devices-32).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';

const page = readFileSync(new URL('../src/routes/wearables/+page.svelte', import.meta.url), 'utf8');

test('the empty Wearables page names each way in for a manager and tells a viewer who can add data', () => {
	const empty = page.slice(page.indexOf("{t('h1_w_none')}"), page.indexOf('{:else if w.data}'));
	assert.match(empty, /\{#if profile\?\.can_manage\}/);
	const manager = empty.slice(0, empty.indexOf('{:else}'));
	for (const href of ['/import-review', '/inbox', '/connections/wearables']) assert.ok(manager.includes(`href="${href}"`), href);
	const viewer = empty.slice(empty.indexOf('{:else}'));
	assert.doesNotMatch(viewer, /href=/, 'a viewer gets no link to a page that needs management');
	assert.match(viewer, /tf\('h1_w_ask', \{ name: profile\?\.display_name \?\? '' \}\)/);
	assert.match(dict.en.h1_w_phone, /Nightscout/);
	assert.match(dict.en.h1_w_connect, /Open Wearables/);
	assert.match(dict.es.h1_w_ask, /\{name\}/);
});
