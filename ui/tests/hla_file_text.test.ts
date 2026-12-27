// What the genome file says about an HLA result, on the Genome page (#606). All data is made up.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { compile } from 'svelte/compiler';
import { render } from 'svelte/server';
import { dict } from '../src/lib/i18n/dict.ts';
import { findingTexts, groupHla, hlaConditions, hlaFileNotes } from '../src/lib/logic/genome.ts';

const t = (k: string) => (dict.en as Record<string, string>)[k] ?? k;
const NONE = dict.en.gen_hla_none;
const UNREAD = dict.en.gen_hla_unread;

const hla = (id: string, marker: string, present: boolean, over: Record<string, unknown> = {}) => ({
	id,
	category: 'hla',
	gene: 'HLA-DQB1',
	call_state: present ? 'alt' : 'ref',
	value: { marker, present, alleles: [] },
	condition: { name: 'Coeliac disease' },
	summary: { text: `Text of ${id}.` },
	limitations: [{ text: `Limit of ${id}.` }],
	confidence_basis: `Basis of ${id}.`,
	src: `src_${id}`,
	...over
});

/** What the row adds, as the page renders it. */
async function block(findings: ReturnType<typeof hla>[]): Promise<string> {
	const file = new URL('../src/lib/components/HlaFileText.svelte', import.meta.url);
	const { js } = compile(readFileSync(file, 'utf8'), { generate: 'server', filename: 'HlaFileText.svelte' });
	const code = js.code.replace(/(['"])(svelte\/[^'"]+)\1/g, (_, q, name) => q + import.meta.resolve(name) + q);
	const { default: HlaFileText } = await import('data:text/javascript,' + encodeURIComponent(code));
	const [row] = groupHla(findings);
	const markers = row.hla_markers ?? [];
	const props = { conditions: hlaConditions(markers, t), says: dict.en.gen_src_summary, notes: hlaFileNotes(markers, t), title: dict.en.gen_hla_file_more, none: NONE, unread: UNREAD };
	return render(HlaFileText, { props }).body.replace(/<!--.*?-->/g, '');
}

/** The file's own words in the row. */
const says = (findings: ReturnType<typeof hla>[]) => findingTexts(groupHla(findings)[0]);

test('the closed row names a condition only beside the result of its markers', async () => {
	const html = await block([hla('f_1', 'HLA-DQ2.5', false), hla('f_2', 'HLA-DQ8', false)]);
	const closed = html.slice(0, html.indexOf('<details'));
	assert.ok(closed.includes('The file says: Coeliac disease: DQ2.5 absent · DQ8 absent'), closed);
	assert.equal(html.split('Coeliac disease').length, 2, 'the name stands nowhere without a result');
	assert.ok(!/<details[^>]*open/.test(html), 'the limits start closed');
});

test('each marker keeps the limits of its own file, in any order, and its summary stands in the row once', async () => {
	const a = hla('f_1', 'HLA-DQ2.5', true);
	const b = hla('f_2', 'HLA-DQ8', false);
	for (const both of [[a, b], [b, a]]) {
		const notes = hlaFileNotes(groupHla(both)[0].hla_markers ?? [], t);
		const of = (id: string) => notes.find((n) => n.id === id);
		assert.deepEqual(of('f_1'), { id: 'f_1', result: 'DQ2.5 present', missing: null, limits: ['Limit of f_1.'] });
		assert.deepEqual(of('f_2'), { id: 'f_2', result: 'DQ8 absent', missing: null, limits: ['Limit of f_2.'] });
		assert.deepEqual(says(both).map((w) => `${w.label}: ${w.summary}`).sort(), ['DQ2.5: Text of f_1.', 'DQ8: Text of f_2.']);
		assert.ok(!(await block(both)).includes('Text of'), 'the summary stands twice');
	}
});

test('HTML in the text of the file shows as text', async () => {
	const bad = '<img src=x onerror=alert(1)><b>bold</b>';
	const html = await block([hla('f_1', 'HLA-DQ2.5', true, { limitations: [{ text: bad }], condition: { name: bad } })]);
	assert.ok(!html.includes('<img') && !html.includes('<b>bold'), html);
	assert.equal(html.split('&lt;img').length, 3, 'the condition and the limitation show it as written');
});

test('a file without a summary says so', async () => {
	for (const summary of [null, { text: '  ' }]) {
		const html = await block([hla('f_1', 'HLA-DQ2.5', true, { summary, limitations: [] })]);
		assert.ok(html.includes(NONE) && !html.includes(UNREAD), html);
	}
});

test('a marker with a summary and no limits has nothing more to open', async () => {
	const html = await block([hla('f_1', 'HLA-DQ2.5', true, { limitations: null })]);
	assert.ok(html.includes('The file says: Coeliac disease: DQ2.5 present') && !html.includes('<details'), html);
});

test('a marker that was not read shows no summary anywhere, and the row says why', async () => {
	for (const call_state of ['no_call', 'not_on_array', 'not_covered']) {
		const unread = hla('f_1', 'HLA-DQ2.5', false, { call_state });
		const read = hla('f_2', 'HLA-DQ8', false);
		for (const row of [[unread], [unread, read], [read, unread]]) {
			const html = await block(row);
			assert.ok(html.includes('DQ2.5 not determined') && html.includes('Limit of f_1.') && html.includes(UNREAD), html);
			assert.ok(!html.includes('DQ2.5 absent') && !html.includes(NONE), html);
			assert.ok(!says(row).some((w) => w.summary.includes('f_1')), `${call_state}: the summary passes for a result`);
			assert.ok(says(row).some((w) => w.basis === 'Basis of f_1.'), 'the reason for the confidence stays');
		}
	}
});

test('a marker that was read keeps its summary when the file does not say whether it is there', async () => {
	const over = { value: { marker: 'HLA-DQ2.5', alleles: [] } };
	const row = [hla('f_1', 'HLA-DQ2.5', true, over)];
	const html = await block(row);
	assert.ok(html.includes('DQ2.5 not determined') && !html.includes(UNREAD) && !html.includes(NONE), html);
	assert.equal(says(row)[0].summary, 'Text of f_1.');
});
