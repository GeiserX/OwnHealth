// A health term handed to Documents, Genome, Biomarkers or the drug check lives in page state only,
// never in the address (#490): a document term, a gene, an rsID, a lab name or a drug reaches no copied
// link, bookmark or history list. Each top-bar search is a new navigation with a new state, so the same
// search after a Clear applies again (#487).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { docsFilter, searchNav, searchTarget } from '../src/lib/logic/search.ts';
import { docSuggestions, medSuggestions } from '../src/lib/logic/suggest.ts';

const src = (f: string) => readFileSync(new URL(`../src/${f}`, import.meta.url), 'utf8');

test('the top bar opens every term target with no term in the address; the term travels in page state', () => {
	for (const [term, path, key] of [
		['blood report', '/documents', 'q'],
		['labnorte', '/documents', 'q'],
		['CYP2C19', '/genome', 'q'],
		['rs4244285', '/genome', 'q'],
		['APOE e4', '/genome', 'q'],
		['LDL', '/biomarkers', 'q'],
		['ferritin', '/biomarkers', 'q'],
		['clopidogrel', '/drug-check', 'drug'],
		['warfarin 5 mg', '/drug-check', 'drug']
	]) {
		const to = searchNav(searchTarget(term)!);
		assert.equal(to.url, path, term);
		assert.equal(new URL(to.url, 'https://h').search, '', `${term}: no query in ${to.url}`);
		assert.deepEqual(to.state, { [key]: term }, term);
	}
	// a document row the top bar suggests opens the same way
	const [row] = docSuggestions([{ id: 'a1b2c3d4e5', name: 'lab-2026.pdf', day: '2026-02-03' }], 'ferritin lab');
	const to = searchNav(row.href);
	assert.equal(to.url, '/documents');
	assert.deepEqual(to.state, { q: 'ferritin lab' });
	// so does a medicine row: the drug check is asked about the drug the record is, else its ingredient
	const [med] = medSuggestions([{ title: 'Plavix', detail: { name: 'Plavix', ingredient: 'clopidogrel' } }], 'plav');
	assert.deepEqual(searchNav(med.href), { url: '/drug-check', state: { drug: 'clopidogrel' } });
	const [coded] = medSuggestions([{ title: 'Zorvexil', detail: { name: 'Zorvexil' }, drug_identity: { drug: 'clopidogrel', conflict: null } }], 'zorv');
	assert.deepEqual(searchNav(coded.href), { url: '/drug-check', state: { drug: 'clopidogrel' } });
});

test('every other target opens as before, with nothing in page state', () => {
	for (const href of ['/biomarkers?code=lipids', '/documents', '/genome', '/biomarkers', '/drug-check', '/settings', '/timeline?q=x'])
		assert.deepEqual(searchNav(href), { url: href, state: {} }, href);
});

test('a navigation to Documents with no term clears an earlier filter; one with a term sets it', () => {
	assert.deepEqual(docsFilter({}), { q: '', applied: '' });
	assert.deepEqual(docsFilter({ q: '  ferritin lab ' }), { q: '  ferritin lab ', applied: 'ferritin lab' });
	// the plain Documents view the top bar opens carries no term
	assert.deepEqual(docsFilter(searchNav('/documents').state), { q: '', applied: '' });
});

test('the top bar navigates only through searchNav', () => {
	const s = src('lib/components/SearchBox.svelte');
	assert.match(s, /const to = searchNav\(s\.href\);\s*goto\(to\.url, \{ state: to\.state \}\);/);
	assert.deepEqual([...s.matchAll(/goto\(([^)]*)\)/g)].map((m) => m[1]), ['to.url, { state: to.state }']);
});

test('Documents and Genome read the term from page state and never write or read ?q=', () => {
	const d = src('routes/documents/+page.svelte');
	assert.match(d, /\$effect\(\(\) => \{\s*const f = docsFilter\(page\.state\);\s*untrack\(\(\) => \{\s*q = f\.q;\s*applied = f\.applied;\s*\}\);\s*\}\);/);
	assert.match(d, /function search\(term: string\) \{\s*applied = term\.trim\(\);\s*\}/);
	assert.match(d, /e\.preventDefault\(\);\s*search\(q\);/);
	assert.match(d, /onclick=\{\(\) => \{ q = ''; search\(''\); \}\}/);
	assert.doesNotMatch(d, /goto\(|searchParams/);
	const g = src('routes/genome/+page.svelte');
	assert.match(g, /const query = \$derived\(genomeQuery\(page\.state\.q\)\);/);
	assert.doesNotMatch(g, /searchParams\.get\('q'\)/);
});

test('Biomarkers and the drug check read the term from page state and never put it in the address', () => {
	const b = src('routes/biomarkers/+page.svelte');
	assert.match(b, /const query = \$derived\(page\.state\.q \?\? ''\);/);
	assert.doesNotMatch(b, /searchParams\.get\('q'\)/);
	const card = src('lib/components/DrugCheckCard.svelte');
	assert.match(card, /const drug = \$derived\(page\.state\.drug \?\? ''\);/);
	assert.match(card, /function checkDrug\(name: string\) \{\s*goto\(page\.url\.pathname, \{ state: \{ drug: name \} \}\);\s*\}/);
	assert.match(card, /if \(q\) checkDrug\(q\);/);
	const meds = src('routes/drug-check/+page.svelte');
	assert.match(meds, /goto\('\/drug-check#check', \{ state: \{ drug: drugOf\(r\) \} \}\);/);
	for (const [f, s] of [['DrugCheckCard', card], ['drug-check page', meds]]) {
		assert.doesNotMatch(s, /\?drug=|searchParams/, `${f} puts or reads a drug in the address`);
	}
});
