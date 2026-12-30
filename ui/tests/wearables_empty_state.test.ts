// The Wearables page with no device data: someone who manages the profile gets each way in by name
// (an export, a phone push or Nightscout in Inbox, Open Wearables); someone who may import but not
// manage (a caregiver) keeps the upload and is told who sets up the rest; a read-only grant is told
// why it cannot add data, never sent to a page that refuses it (devices-32).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';
import { canImport } from '../src/lib/logic/grants.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

const page = readFileSync(new URL('../src/routes/wearables/+page.svelte', import.meta.url), 'utf8');

test('the empty Wearables page names each way in for a manager, keeps the upload for an importer, and tells a reader why not', () => {
	const empty = page.slice(page.indexOf("{t('h1_w_none')}"), page.indexOf('{:else if w.data}'));
	assert.match(empty, /\{#if profile\?\.can_manage\}/);
	const manager = empty.slice(0, empty.indexOf('{:else if'));
	for (const href of ['/import-review', '/inbox', '/connections/wearables']) assert.ok(manager.includes(`href="${href}"`), href);
	const importer = empty.slice(empty.indexOf('{:else if'), empty.indexOf('{:else}'));
	assert.match(importer, /\{:else if profile && canImport\(profile\)\}/);
	assert.ok(importer.includes('href="/import-review"'), 'an importer keeps the upload');
	assert.ok(!importer.includes('href="/inbox"') && !importer.includes('href="/connections/wearables"'), 'inbox and connections stay with managers');
	assert.match(importer, /tf\('h1_w_more', \{ name: profile\.display_name \}\)/);
	const reader = empty.slice(empty.indexOf('{:else}'));
	assert.doesNotMatch(reader, /href=/, 'a read-only grant gets no link to a page that refuses it');
	assert.match(reader, /tf\('h1_w_read_only', \{ name: profile\?\.display_name \?\? '' \}\)/);
	assert.match(dict.en.h1_w_phone, /Nightscout/);
	assert.match(dict.en.h1_w_connect, /Open Wearables/);
});

test('uploading follows the roles the server lets import, not can_manage or read scopes', () => {
	// server/crates/ownhealth-core/src/access.rs can(): owner, guardian and caregiver import; a viewer
	// (also a break-glass-only reader, which the server makes a viewer) does not
	assert.deepEqual(['owner', 'guardian', 'caregiver', 'viewer'].filter((role) => canImport({ role })), ['owner', 'guardian', 'caregiver']);
});

test('every shipped language has the importer and reader lines, and none keeps "only a manager can add device data"', () => {
	for (const l of LANGS) {
		const tb = l.table as Record<string, string>;
		for (const k of ['h1_w_upload', 'h1_w_more', 'h1_w_read_only', 'cw_dir_vendor_none']) assert.ok(tb[k]?.trim(), `${l.code}.${k}`);
		for (const k of ['h1_w_more', 'h1_w_read_only']) assert.match(tb[k], /\{name\}/, `${l.code}.${k}`);
		assert.equal('h1_w_ask' in tb, false, `${l.code}.h1_w_ask`);
	}
});
