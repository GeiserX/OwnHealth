// The top-bar search did nothing until Enter. It now suggests views, biomarkers, medicines and
// documents while the person types, and Enter with no row chosen still runs the old search.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { boundRows, docSuggestions, keptWhileAsking, markerSuggestions, matches, medSuggestions, moveActive, suggestKey, viewSuggestions } from '../src/lib/logic/suggest.ts';

test('matching ignores case and accents, and an empty term matches nothing', () => {
	assert.ok(matches('Hemoglobína glicada', 'hemoglobina'));
	assert.ok(matches('Colesterol total', 'COLEST'));
	assert.ok(!matches('Ferritin', 'ldl'));
	assert.ok(!matches('Ferritin', '   '));
});

test('one row per biomarker, with its newest day, opening its detail', () => {
	const rows = markerSuggestions([
		{ name: 'LDL cholesterol', alias_group: 'ldl', date: '2025-01-10' },
		{ name: 'LDL cholesterol', alias_group: 'ldl', date: '2026-02-03' },
		{ name: 'HDL cholesterol', alias_group: 'hdl', date: '2026-02-03' }
	]);
	assert.deepEqual(rows.map((r) => [r.label, r.hint, r.href]), [
		['HDL cholesterol', '2026-02-03', '/biomarkers?code=hdl'],
		['LDL cholesterol', '2026-02-03', '/biomarkers?code=ldl']
	]);
});

test('medicines match by name or ingredient, once each, and open the drug check', () => {
	const rows = medSuggestions(
		[
			{ title: 'Plavix 75 mg', detail: { name: 'Plavix', ingredient: 'clopidogrel' } },
			{ title: 'Plavix 75 mg', detail: { name: 'Plavix', ingredient: 'clopidogrel' } },
			{ title: 'Vitamin D3', detail: { name: 'Vitamin D3', kind: 'supplement' } }
		],
		'clopi'
	);
	assert.deepEqual(rows, [{ id: 'med:plavix', kind: 'med', label: 'Plavix', href: '/drug-check?drug=clopidogrel' }]);
});

test('a medicine opens the drug check for the drug its record is, and is found by it', () => {
	const coded = { title: 'Zorvexil', detail: { name: 'Zorvexil', ingredient: 'zorvexilum' }, drug_identity: { drug: 'clopidogrel', conflict: null } };
	for (const term of ['zorvexil', 'zorvexilum', 'clopi'])
		assert.deepEqual(medSuggestions([coded], term), [{ id: 'med:zorvexil', kind: 'med', label: 'Zorvexil', href: '/drug-check?drug=clopidogrel' }], term);
	assert.deepEqual(medSuggestions([coded], 'warfarin'), []);
	// no identity: the ingredient, then the name, as before
	const [plain] = medSuggestions([{ title: 'Zorvexil', detail: { name: 'Zorvexil' }, drug_identity: null }], 'zorv');
	assert.equal(plain.href, '/drug-check?drug=Zorvexil');
});

test('views match by their label; documents open the list searched for the term', () => {
	const views = [{ path: '/biomarkers', label: 'Biomarkers' }, { path: '/genome', label: 'Genome' }];
	assert.deepEqual(viewSuggestions(views, 'geno').map((v) => v.href), ['/genome']);
	const docs = docSuggestions([{ id: 'a1b2c3d4e5', name: '', day: null }, { id: 'x', name: 'lab-2026.pdf', day: '2026-02-03' }], ' lab ');
	assert.deepEqual(docs.map((d) => [d.label, d.hint, d.href]), [['a1b2c3d4', undefined, '/documents?q=lab'], ['lab-2026.pdf', '2026-02-03', '/documents?q=lab']]);
});

test('arrow keys wrap at both ends', () => {
	assert.equal(moveActive(-1, 3, true), 0);
	assert.equal(moveActive(2, 3, true), 0);
	assert.equal(moveActive(-1, 3, false), 2);
	assert.equal(moveActive(0, 3, false), 2);
	assert.equal(moveActive(0, 0, true), -1);
});

test('the box is a combobox, drops stale answers, and Enter with no row runs the old search', () => {
	const src = readFileSync(new URL('../src/lib/components/SearchBox.svelte', import.meta.url), 'utf8');
	assert.match(src, /role="combobox"/);
	assert.match(src, /aria-activedescendant=\{shown && active >= 0 \? `\$\{uid\}-o\$\{active\}` : undefined\}/);
	assert.match(src, /if \(mine !== seq\) return;/);
	assert.match(src, /\{ id: 'all', kind: 'all', label: tf\('sg_all', \{ q: v \}\), href: to \}/);
	assert.match(src, /const s = rows\[active\] \?\? rows\.at\(-1\);/);
	const layout = readFileSync(new URL('../src/routes/+layout.svelte', import.meta.url), 'utf8');
	assert.match(layout, /<SearchBox bind:el=\{searchEl\}/);
});

test('answers show only for the profile and term they were asked for', () => {
	const rows = [{ id: 'marker:ldl', kind: 'marker' as const, label: 'LDL cholesterol', href: '/biomarkers?code=ldl' }];
	const found = { key: suggestKey('alex', ' ldl '), rows };
	assert.deepEqual(boundRows(found, suggestKey('alex', 'ldl')), rows);
	// another profile, or a newer term, hides them at once
	assert.deepEqual(boundRows(found, suggestKey('sam', 'ldl')), []);
	assert.deepEqual(boundRows(found, suggestKey('alex', 'ferr')), []);
	assert.deepEqual(boundRows(null, suggestKey('alex', 'ldl')), []);
	// a slug and a term never run together into another key
	assert.notEqual(suggestKey('al', 'exldl'), suggestKey('alex', 'ldl'));
});

test('every row has a stable id, so the chosen row survives new answers', () => {
	const ids = [
		...viewSuggestions([{ path: '/genome', label: 'Genome' }], 'gen'),
		...markerSuggestions([{ name: 'LDL', alias_group: 'ldl', date: '2026-01-01' }]),
		...docSuggestions([{ id: 'd1', name: 'a.pdf', day: null }], 'a')
	].map((r) => r.id);
	assert.deepEqual(ids, ['view:/genome', 'marker:ldl', 'doc:d1']);
});

test('the box forgets the last profile, rereads medicines per session, keeps the choice by id and scrolls it into view', () => {
	const src = readFileSync(new URL('../src/lib/components/SearchBox.svelte', import.meta.url), 'utf8');
	assert.match(src, /\.\.\.boundRows\(found, key\)/);
	assert.match(src, /\$effect\(\(\) => \{\n\t\tvoid slug;\n\t\tuntrack\(\(\) => \{\n\t\t\tmeds = null;\n\t\t\tactiveId = null;/);
	// every focus with a term asks again, so a medicine saved since the last answer shows
	assert.match(src, /function onfocus\(\) \{\n(?:\t\t\/\/[^\n]*\n)+\t\tmeds = null;\n\t\topen = term\.trim\(\)\.length > 0;\n\t\tif \(open\) fetchRows\(\);/);
	assert.doesNotMatch(src, /found\?\.key !== key\) fetchRows/);
	assert.match(src, /const active = \$derived\(activeId === null \? -1 : rows\.findIndex\(\(r\) => r\.id === activeId\)\);/);
	assert.match(src, /scrollIntoView\(\{ block: 'nearest' \}\)/);
	// a new term or profile drops the last answers before the pause, so they are never chosen meanwhile;
	// a refresh of the same term keeps them until the new answer replaces them
	// leaving the page cancels the pause and drops an answer still on its way
	assert.match(src, /\$effect\(\(\) => \(\) => \{\n\t\tclearTimeout\(timer\);\n\t\tseq\+\+;\n\t\}\);/);
	assert.match(src, /const s = slug;\n\t\tfound = keptWhileAsking\(found, s \? suggestKey\(s, v\) : null\);/);
});

test('a refresh of the same profile and term keeps the rows shown; anything else drops them', () => {
	const last = { key: suggestKey('alex', 'vitam'), rows: [{ id: 'med:vitamin k2', kind: 'med' as const, label: 'Vitamin K2', href: '/drug-check' }] };
	// refocus with the same term: kept until the new answer (with the medicine saved meanwhile) arrives
	assert.equal(keptWhileAsking(last, suggestKey('alex', ' vitam ')), last);
	// another term, another profile, or no profile: dropped at once
	assert.equal(keptWhileAsking(last, suggestKey('alex', 'vitami')), null);
	assert.equal(keptWhileAsking(last, suggestKey('sam', 'vitam')), null);
	assert.equal(keptWhileAsking(last, null), null);
	assert.equal(keptWhileAsking(null, suggestKey('alex', 'vitam')), null);
});
