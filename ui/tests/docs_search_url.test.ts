// A top-bar search term for Documents or Genome lives in page state only, never in the address (#490):
// a document term, a gene or an rsID reaches no link, bookmark or browser history. Each top-bar search
// is a new navigation with a new state, so the same search after a Clear applies again (#487).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { searchNav, searchTarget } from '../src/lib/logic/search.ts';
import { docSuggestions } from '../src/lib/logic/suggest.ts';

const src = (f: string) => readFileSync(new URL(`../src/${f}`, import.meta.url), 'utf8');

test('the top bar opens Documents and Genome with no term in the address; the term travels in page state', () => {
	for (const [term, path] of [
		['blood report', '/documents'],
		['labnorte', '/documents'],
		['CYP2C19', '/genome'],
		['rs4244285', '/genome'],
		['APOE e4', '/genome']
	]) {
		const to = searchNav(searchTarget(term)!);
		assert.equal(to.url, path, term);
		assert.equal(new URL(to.url, 'https://h').search, '', `${term}: no query in ${to.url}`);
		assert.deepEqual(to.state, { q: term }, term);
	}
	// a document row the top bar suggests opens the same way
	const [row] = docSuggestions([{ id: 'a1b2c3d4e5', name: 'lab-2026.pdf', day: '2026-02-03' }], 'ferritin lab');
	const to = searchNav(row.href);
	assert.equal(to.url, '/documents');
	assert.deepEqual(to.state, { q: 'ferritin lab' });
});

test('every other target opens as before, with nothing in page state', () => {
	for (const href of ['/biomarkers?q=LDL', '/drug-check?drug=clopidogrel', '/biomarkers?code=lipids', '/documents', '/genome', '/settings'])
		assert.deepEqual(searchNav(href), { url: href, state: {} }, href);
});

test('the top bar navigates only through searchNav', () => {
	const s = src('lib/components/SearchBox.svelte');
	assert.match(s, /const to = searchNav\(s\.href\);\s*goto\(to\.url, \{ state: to\.state \}\);/);
	assert.deepEqual([...s.matchAll(/goto\(([^)]*)\)/g)].map((m) => m[1]), ['to.url, { state: to.state }']);
});

test('Documents and Genome read the term from page state and never write or read ?q=', () => {
	const d = src('routes/documents/+page.svelte');
	assert.match(d, /\$effect\(\(\) => \{\s*const term = page\.state\.q;\s*if \(!term\) return;\s*untrack\(\(\) => \{\s*q = term;\s*applied = term\.trim\(\);\s*\}\);\s*\}\);/);
	assert.match(d, /function search\(term: string\) \{\s*applied = term\.trim\(\);\s*\}/);
	assert.match(d, /e\.preventDefault\(\);\s*search\(q\);/);
	assert.match(d, /onclick=\{\(\) => \{ q = ''; search\(''\); \}\}/);
	assert.doesNotMatch(d, /goto\(|searchParams/);
	const g = src('routes/genome/+page.svelte');
	assert.match(g, /const query = \$derived\(genomeQuery\(page\.state\.q\)\);/);
	assert.doesNotMatch(g, /searchParams\.get\('q'\)/);
});
