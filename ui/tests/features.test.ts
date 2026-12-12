// Optional features (GET /api/me `features`, server ownhealth-core features.rs): a feature that is off
// says so where its form or file picker would be, before anything is filled in, and names the
// settings that turn it on. One primitive (`isOn` and FeatureOff) at every entry point.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { FEATURES, FEATURE_DOCS, featureOffId, featureOn, featureSettings, offAttrs } from '../src/lib/logic/features.ts';
import { dict } from '../src/lib/i18n/dict.ts';
import { errKey } from '../src/lib/logic/errors.ts';

const read = (p: string) => readFileSync(new URL(p, import.meta.url), 'utf8');

test('only an explicit off turns a feature off', () => {
	// /me still loading, or an older server without the list: nothing is blocked
	assert.equal(featureOn(undefined, 'sharing'), true);
	assert.equal(featureOn({}, 'imaging'), true);
	assert.equal(featureOn({ sharing: { on: true, settings: [] } }, 'sharing'), true);
	assert.equal(featureOn({ sharing: { on: false, settings: ['OWNHEALTH_SHARE_URL'] } }, 'sharing'), false);
	assert.deepEqual(featureSettings({ sharing: { on: false, settings: ['OWNHEALTH_SHARE_URL'] } }, 'sharing'), ['OWNHEALTH_SHARE_URL']);
	assert.deepEqual(featureSettings(null, 'ocr'), []);
});

test('the UI knows exactly the features the server reports', () => {
	const rs = read('../../server/crates/ownhealth-core/src/features.rs');
	const keys = [...rs.matchAll(/Feature::\w+ => "([a-z_]+)"/g)].map((m) => m[1]);
	assert.deepEqual([...keys].sort(), [...FEATURES].sort());
	// control: the pattern finds the keys it should
	assert.ok(keys.includes('sharing') && keys.includes('inbox_folder'), keys.join());
});

test('every feature has its off text, in plain words, and a setup link', () => {
	const en = dict.en as Record<string, string>;
	for (const f of FEATURES) {
		for (const part of ['_t', '_d']) assert.ok(en['feat_off_' + f + part]?.trim(), f + part);
		assert.match(FEATURE_DOCS[f], /^https:\/\/github\.com\/GeiserX\/OwnHealth\/blob\/main\//, f);
	}
	assert.ok(en.feat_off_settings && en.feat_off_docs);
});

test('every entry point reads the feature before it offers a form or a file picker', () => {
	const sites: [string, string][] = [
		['../src/routes/links/+page.svelte', 'sharing'],
		['../src/routes/summary/IceCard.svelte', 'sharing'],
		['../src/routes/imaging/+page.svelte', 'imaging'],
		['../src/lib/components/pages2/UploadPanel.svelte', 'ocr'],
		['../src/lib/components/inbox/SourceForm.svelte', 'inbox_folder'],
		['../src/routes/connections/wearables/[[provider]]/+page.svelte', 'wearables']
	];
	for (const [file, f] of sites) {
		const src = read(file);
		assert.ok(src.includes(`isOn('${f}')`), `${file} reads ${f}`);
		assert.ok(src.includes(`<FeatureOff feature="${f}"`), `${file} shows ${f} off`);
	}
	// the sharing form is replaced, never shown and then refused
	const links = read('../src/routes/links/+page.svelte');
	assert.ok(links.indexOf(`{#if !isOn('sharing')}`) < links.indexOf('<section class="card p2form"'));
	// the imaging buttons stay off with the feature
	const imaging = read('../src/routes/imaging/+page.svelte');
	assert.equal((imaging.match(/\|\| !isOn\('imaging'\)\}/g) ?? []).length, 2);
});

test('a control a feature turns off points at the note that says why', () => {
	assert.deepEqual(offAttrs(true, 'imaging', 'Imaging is off.'), {});
	assert.deepEqual(offAttrs(false, 'imaging', 'Imaging is off.'), { 'aria-describedby': 'feat-off-imaging', title: 'Imaging is off.' });
	// the note carries that id
	const note = read('../src/lib/components/FeatureOff.svelte');
	assert.match(note, /id = featureOffId\(feature\)/);
	assert.match(note, /<div \{id\} /);
	assert.equal(featureOffId('inbox_folder'), 'feat-off-inbox_folder');
	// the imaging buttons and the watched folder's Add button carry the attributes
	const imaging = read('../src/routes/imaging/+page.svelte');
	assert.equal((imaging.match(/\{\.\.\.imagingOff\}/g) ?? []).length, 2);
	assert.match(imaging, /offAttrs\(isOn\('imaging'\), 'imaging', t\('feat_off_imaging_t'\)\)/);
	const form = read('../src/lib/components/inbox/SourceForm.svelte');
	assert.match(form, /offAttrs\(!addBlocked, 'inbox_folder', t\('feat_off_inbox_folder_t'\)\)/);
});

test('an existing watched folder still saves while the folder is off', () => {
	const form = read('../src/lib/components/inbox/SourceForm.svelte');
	// only a new folder source is blocked; an edit (rename, turn off) still saves
	assert.match(form, /const addBlocked = \$derived\(folderOff && !editing\)/);
	assert.match(form, /disabled=\{busy \|\| addBlocked\}/);
	assert.doesNotMatch(form, /disabled=\{busy \|\| folderOff\}/);
});

test('the server cannot use its keys: the page says who must act', () => {
	assert.equal(errKey('keys_unavailable', 'x', (k) => k in dict.en), 'err_keys_unavailable');
	assert.match(dict.en.err_keys_unavailable, /whoever runs OwnHealth/);
	assert.doesNotMatch(dict.es.err_keys_unavailable, /falló/);
});

test('the home page has no button that never works', () => {
	const home = read('../src/routes/+page.svelte');
	assert.doesNotMatch(home, /aria-disabled="true"/);
	assert.match(home, /href="\/summary#ice-title"/);
});
