// Follow-ups of the family and import-review cars (#446): what the pages keep, label and say.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { pluralKey } from '../src/lib/logic/plural.ts';
import { newestAnswer, settleDecision, takeTold } from '../src/lib/logic/review_reload.ts';

const src = (p: string) => readFileSync(new URL(`../src/${p}`, import.meta.url), 'utf8');

test('an answer older than one already shown is dropped, and a failed newer one does not hold it back', () => {
	const ask = newestAnswer();
	const [first, second] = [ask(), ask()];
	assert.equal(second(), true);
	assert.equal(first(), false);
	const [third] = [ask(), ask()];
	assert.equal(third(), true);
	const s = src('routes/import-review/+page.svelte');
	// one order for the session: a page that is opened again knows the answers taken before
	assert.match(s, /const newest = reviewTotal\(\);/);
	assert.match(s, /app\.me === at && at\.user\.id === m\.user\.id && newest\(\)\) takeTold\(at, m\);/);
});

test('an answer about the person brings the count and the roles, and leaves the profiles alone while no role changed', () => {
	const told = (open: number, ...profiles: [string, string][]) =>
		({ review_open: open, profiles: profiles.map(([id, role]) => ({ id, role })) }) as unknown as Parameters<typeof takeTold>[0];
	const at = told(3, ['p-alex', 'owner'], ['p-lucia', 'caregiver']);
	const before = at.profiles;
	takeTold(at, told(2, ['p-alex', 'owner'], ['p-lucia', 'caregiver']));
	assert.equal(at.review_open, 2);
	assert.equal(at.profiles, before, 'the same roles: nothing that reads the profiles loads again');
	for (const now of [told(1, ['p-alex', 'owner'], ['p-lucia', 'viewer']), told(0, ['p-alex', 'owner'])]) {
		takeTold(at, now);
		assert.deepEqual(at, now);
	}
});

test('a result of an archive whose time is not kept says that the report may print a time in another zone, not that it does', () => {
	// an earlier version could give a result its date and not note whether the report printed such a time
	const may: Record<string, RegExp> = {
		en: /report may print a time in another time zone/,
		es: /Es posible que el informe indique una hora en otra zona horaria/,
		de: /Möglicherweise nennt der Bericht eine Uhrzeit in einer anderen Zeitzone/,
		fr: /Il est possible que le rapport indique une heure dans un autre fuseau horaire/,
		it: /È possibile che il referto riporti un'ora in un altro fuso orario/,
		pt: /É possível que o relatório indique uma hora noutro fuso horário/,
		ca: /És possible que l'informe indiqui una hora en una altra zona horària/
	};
	for (const l of LANGS) assert.match(l.table.arc_reason_clock_not_kept, may[l.code], l.code);
});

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
	assert.match(s, /const loadedHere = \$derived\(items\.filter\(\(i\) => i\.document_id === docId\)\.length\);/);
	assert.match(s, /const notLoaded = \$derived\(openCount == null \? 0 : Math\.max\(0, openCount - loadedHere\)\);/);
	// a document not among the listed summaries counts from its own detail, read again after each decision
	assert.match(s, /const own = doc\.data\?\.id === docId \? doc\.data : null;/);
	assert.match(s, /\(own && own\.read > \(queue\.data\?\.read \?\? 0\) \? own : \(inList \?\? own\)\)\?\.open_review \?\? null;/);
	assert.match(s, /settleDecision\(id, \{\n\t+readNow: !!id && \(!!shcDoc \|\| doc\.data\?\.id !== id\),\n\t+refresh: load,\n\t+listed,\n\t+open: \(\) => docId,\n\t+reloadDoc\n\t+\}\)\.then\(/);
	assert.doesNotMatch(s, /!listed\(id\)\)\) reloadDoc\(\);/);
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

test('after a decision, a document left out of the refreshed summaries is recounted from a fresh detail', async () => {
	// #472: the summaries listed the document before the decision; the refresh's list request failed (read as
	// empty), so the count must come from the document's own detail, read again after that refresh
	let docs = ['d1'];
	const reads: string[] = [];
	const run = (o: { readNow?: boolean; open?: string | null; after?: string[] }) =>
		settleDecision('d1', {
			readNow: o.readNow ?? false,
			refresh: async () => {
				reads.push('queue');
				docs = o.after ?? [];
			},
			listed: (id) => docs.includes(id),
			open: () => (o.open === undefined ? 'd1' : o.open),
			reloadDoc: () => reads.push('doc')
		});
	await run({});
	assert.deepEqual(reads, ['queue', 'doc']);
	// still listed after the refresh: the summary carries the count, no second read
	reads.length = 0;
	docs = ['d1'];
	await run({ after: ['d1'] });
	assert.deepEqual(reads, ['queue']);
	// another document opened meanwhile: nothing is read for the old one
	reads.length = 0;
	docs = ['d1'];
	await run({ open: 'd2' });
	assert.deepEqual(reads, ['queue']);
	// a card document (or a detail still loading) is read at once, and only once
	reads.length = 0;
	docs = ['d1'];
	await run({ readNow: true });
	assert.deepEqual(reads, ['doc', 'queue']);
});
