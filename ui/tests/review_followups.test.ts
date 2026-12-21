// Follow-ups of the family and import-review cars (#446): what the pages keep, label and say.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';
import { pluralKey } from '../src/lib/logic/plural.ts';

const src = (p: string) => readFileSync(new URL(`../src/${p}`, import.meta.url), 'utf8');

test('the relative form takes the home country each time it opens, unless a name is already typed', () => {
	const s = src('routes/family/+page.svelte');
	assert.match(s, /const openRelative = \(\) => \{\s*form = 'relative';\s*error = null;\s*if \(!nr\.display_name\.trim\(\)\) nr\.country = homeCountry\(\);/);
	assert.match(s, /onclick=\{\(\) => \(form === 'relative' \? closeForm\(\) : openRelative\(\)\)\}/);
});

test('a member rename or removal reloads the emergency contacts in place, keeping an unrelated edit', () => {
	const page = src('routes/family/+page.svelte');
	// keyed on the profile only: a remount on every member change dropped the open form
	assert.match(page, /\{#key onScreen\.slug\}<BreakGlassOwner [^>]*refresh=\{membersChanged\} \/>\{\/key\}/);
	assert.doesNotMatch(page, /#key `\$\{onScreen\.slug\}:\$\{membersChanged\}`/);
	const owner = src('routes/family/BreakGlassOwner.svelte');
	assert.match(owner, /\$effect\(\(\) => \{\s*void refresh;\s*load\(\);\s*\}\);/);
	// only an edit whose contact is gone closes
	assert.match(owner, /if \(editing && !v\.contacts\.some\(\(c\) => c\.user_id === editing\)\) editing = null;/);
	assert.match(owner, /else if \(!editing && who && !choices\.some\(\(c\) => c\.user_id === who\)\) who = '';/);
});

test('the select-all words are a label of the box, and the box says when it covers only the rows shown', () => {
	const s = src('routes/import-review/+page.svelte');
	assert.match(s, /<input id="i2-select-all" type="checkbox"/);
	assert.match(s, /<label class="sa-l" for="i2-select-all"/);
	assert.doesNotMatch(s, /<span class="sa-l"/);
	assert.match(s, /return d \? Math\.max\(0, d\.open_review - items\.filter\(\(i\) => i\.document_id === docId\)\.length\) : 0;/);
	// a document not among the listed summaries counts from its own detail, read again after each decision
	assert.match(s, /\.find\(\(x\) => x\.id === docId\) \?\? \(doc\.data && doc\.data\.id === docId \? doc\.data : null\);/);
	assert.match(s, /if \(id && \(shcDoc \|\| doc\.data\?\.id !== id \|\| !listed\(id\)\)\) reloadDoc\(\);/);
	assert.match(s, /\{#if tickable\.length && notLoaded\}<div class="note" role="note"[^>]*>\{tp\('i2_sa_more', notLoaded,/);
});

test('the not-loaded note has both plural forms in every language, under the keys tp() reads', () => {
	for (const lang of ['en', 'es'] as const) {
		const d = dict[lang] as Record<string, string>;
		for (const n of [1, 2, 7]) {
			const key = pluralKey(lang, n, 'i2_sa_more', (k) => k in dict.en);
			assert.ok(d[key], `${lang} ${n}: ${key} is missing`);
			assert.equal(d[key].includes('{n}'), n !== 1, `${lang} ${n}: ${key}`);
		}
	}
	for (const lang of ['de', 'fr', 'ca', 'it', 'pt']) {
		const s = src(`lib/i18n/${lang}.ts`);
		assert.match(s, /i2_sa_more_one: "[^"]+",/, `${lang} one`);
		assert.match(s, /\ti2_sa_more: "[^"]*\{n\}[^"]*",/, `${lang} other`);
	}
});
