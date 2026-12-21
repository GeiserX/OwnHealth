// The Documents filter and ?q= agree (#487): searching and Clear write the address, so the same
// top-bar search after a Clear changes the address again and the page filters again.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { withDocsQuery } from '../src/lib/logic/documents.ts';

const page = () => readFileSync(new URL('../src/routes/documents/+page.svelte', import.meta.url), 'utf8');

test('a search term sets ?q= and a blank one removes it, keeping the rest of the address', () => {
	assert.equal(withDocsQuery({ href: 'https://h/documents' }, ' blood test '), '/documents?q=blood+test');
	assert.equal(withDocsQuery({ href: 'https://h/documents?q=old&x=1#top' }, 'new'), '/documents?q=new&x=1#top');
	assert.equal(withDocsQuery({ href: 'https://h/documents?q=old&x=1' }, ''), '/documents?x=1');
	assert.equal(withDocsQuery({ href: 'https://h/documents?q=old' }, '   '), '/documents');
});

test('after Clear the same top-bar search is a new address, so the page applies it again', () => {
	const searched = withDocsQuery({ href: 'https://h/documents' }, 'ferritin');
	const cleared = withDocsQuery({ href: `https://h${searched}` }, '');
	assert.notEqual(cleared, searched);
	assert.equal(new URL(searched, 'https://h').searchParams.get('q'), 'ferritin');
});

test('the search box and Clear both write the term to the address', () => {
	const s = page();
	assert.match(s, /function search\(term: string\) \{\s*applied = term\.trim\(\);\s*goto\(withDocsQuery\(page\.url, term\), \{ replace: true, reset: false \}\);\s*\}/);
	assert.match(s, /e\.preventDefault\(\);\s*search\(q\);/);
	assert.match(s, /onclick=\{\(\) => \{ q = ''; search\(''\); \}\}/);
	assert.doesNotMatch(s, /applied = q\.trim\(\);|applied = ''; \}\}/);
});
