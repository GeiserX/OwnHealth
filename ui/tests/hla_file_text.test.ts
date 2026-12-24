// What the genome file says about an HLA result, on the Genome page (#606). All data is made up.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { compile } from 'svelte/compiler';
import { render } from 'svelte/server';
import { dict } from '../src/lib/i18n/dict.ts';
import { groupHla, hlaConditions, hlaFileNotes } from '../src/lib/logic/genome.ts';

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
	src: `src_${id}`,
	...over
});

/** The block of one row, as the page renders it. */
async function block(findings: ReturnType<typeof hla>[]): Promise<string> {
	const file = new URL('../src/lib/components/HlaFileText.svelte', import.meta.url);
	const { js } = compile(readFileSync(file, 'utf8'), { generate: 'server', filename: 'HlaFileText.svelte' });
	const code = js.code.replace(/(['"])(svelte\/[^'"]+)\1/g, (_, q, name) => q + import.meta.resolve(name) + q);
	const { default: HlaFileText } = await import('data:text/javascript,' + encodeURIComponent(code));
	const [row] = groupHla(findings);
	const markers = row.hla_markers ?? [];
	const props = { conditions: hlaConditions(markers, t), notes: hlaFileNotes(markers, t), title: dict.en.gen_hla_says, none: NONE, unread: UNREAD };
	return render(HlaFileText, { props }).body.replace(/<!--.*?-->/g, '');
}

test('the closed row names a condition only beside the result of its markers', async () => {
	const html = await block([hla('f_1', 'HLA-DQ2.5', false), hla('f_2', 'HLA-DQ8', false)]);
	const closed = html.slice(0, html.indexOf('<details'));
	assert.ok(closed.includes('Coeliac disease: DQ2.5 absent · DQ8 absent'), closed);
	assert.equal(html.split('Coeliac disease').length, 2, 'the name stands nowhere without a result');
	assert.ok(!/<details[^>]*open/.test(html), 'the text starts closed');
});

test('each marker keeps the text of its own file, in any order', async () => {
	const a = hla('f_1', 'HLA-DQ2.5', true);
	const b = hla('f_2', 'HLA-DQ8', false);
	for (const both of [[a, b], [b, a]]) {
		const notes = hlaFileNotes(groupHla(both)[0].hla_markers ?? [], t);
		const of = (id: string) => notes.find((n) => n.id === id);
		assert.deepEqual(of('f_1'), { id: 'f_1', result: 'DQ2.5 present', read: true, text: 'Text of f_1.', limits: ['Limit of f_1.'] });
		assert.deepEqual(of('f_2'), { id: 'f_2', result: 'DQ8 absent', read: true, text: 'Text of f_2.', limits: ['Limit of f_2.'] });
	}
});

test('HTML in the text of the file shows as text', async () => {
	const bad = '<img src=x onerror=alert(1)><b>bold</b>';
	const html = await block([hla('f_1', 'HLA-DQ2.5', true, { summary: { text: bad }, limitations: [{ text: bad }], condition: { name: bad } })]);
	assert.ok(!html.includes('<img') && !html.includes('<b>bold'), html);
	assert.equal(html.split('&lt;img').length, 4, 'the condition, the summary and the limitation show it as written');
});

test('a file without a text says so, and a marker that was not read says that its summary is left out', async () => {
	const blank = await block([hla('f_1', 'HLA-DQ2.5', true, { summary: { text: '  ' } })]);
	assert.ok(blank.includes(NONE) && !blank.includes(UNREAD), blank);
	for (const call_state of ['no_call', 'not_on_array', 'not_covered']) {
		const html = await block([hla('f_1', 'HLA-DQ2.5', false, { call_state })]);
		assert.ok(html.includes('DQ2.5 not determined') && html.includes('Limit of f_1.') && html.includes(UNREAD), html);
		assert.ok(!html.includes('Text of f_1.') && !html.includes('absent') && !html.includes(NONE), html);
	}
});

test('a marker that was read keeps its text when the file does not say whether it is there', async () => {
	const over = { value: { marker: 'HLA-DQ2.5', alleles: [] } };
	const html = await block([hla('f_1', 'HLA-DQ2.5', true, over)]);
	assert.ok(html.includes('DQ2.5 not determined') && html.includes('Text of f_1.') && !html.includes(UNREAD), html);
	const blank = await block([hla('f_1', 'HLA-DQ2.5', true, { ...over, summary: null })]);
	assert.ok(blank.includes(NONE) && !blank.includes(UNREAD), blank);
});
