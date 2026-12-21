// The top-bar search sends a gene or an rsID to /genome?q=… (#486): the page uses the term.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { genomeQuery } from '../src/lib/logic/genome.ts';
import { searchTarget } from '../src/lib/logic/search.ts';

const page = () => readFileSync(new URL('../src/routes/genome/+page.svelte', import.meta.url), 'utf8');

test('a term is read as an rsID to look up, a gene to find, or nothing', () => {
	assert.deepEqual(genomeQuery('rs4244285'), { rsid: 'rs4244285' });
	assert.deepEqual(genomeQuery(' RS4244285 '), { rsid: 'rs4244285' });
	assert.deepEqual(genomeQuery('CYP2C19'), { gene: 'CYP2C19' });
	assert.deepEqual(genomeQuery('cyp2c19'), { gene: 'CYP2C19' });
	assert.deepEqual(genomeQuery('HLA-B'), { gene: 'HLA-B' });
	for (const q of ['genome', 'Genoma', 'gen', 'gene', 'apoe e4', '', null, undefined]) assert.equal(genomeQuery(q), null, String(q));
});

test('every term the top bar sends here asks the page for something, unless it only names the page', () => {
	for (const term of ['rs4244285', 'CYP2C19', 'apoe', 'HFE']) {
		const to = searchTarget(term);
		assert.ok(to?.startsWith('/genome?q='), `${term} -> ${to}`);
		assert.notEqual(genomeQuery(new URL(to!, 'https://h').searchParams.get('q')), null, term);
	}
	assert.equal(genomeQuery(new URL(searchTarget('genome')!, 'https://h').searchParams.get('q')), null);
});

test('the genome page reads ?q=: an rsID runs the lookup, a gene is marked or said missing', () => {
	const s = page();
	assert.match(s, /const query = \$derived\(genomeQuery\(page\.url\.searchParams\.get\('q'\)\)\);/);
	assert.match(s, /if \(!q \|\| !\('rsid' in q\) \|\| !slug \|\| !canRaw\) return;\s*untrack\(\(\) => \{\s*rsid = q\.rsid;\s*lookupOpen = true;\s*lookup\.run\(\(\) => lookupVariant\(slug, q\.rsid\)/);
	assert.match(s, /<li class="gcell"[^>]*class:qhit=\{geneHit\(r\.gene\)\}>/);
	assert.match(s, /<tr id="f-\{f\.id\}"[^>]*class:qhit=\{geneHit\(f\.gene\)\}>/);
	assert.match(s, /\{#if qMissing\}<div class="note" role="status"[^>]*>\{tf\('gen_q_none', \{ gene: qGene \?\? '' \}\)\}<\/div>\{\/if\}/);
});
