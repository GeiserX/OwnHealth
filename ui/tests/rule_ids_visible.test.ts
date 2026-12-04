// The rule behind a Due row, a drug-check card or a family chip is for whoever checks. A title tooltip
// is one hover away on any element, a link or button included: browsers do not show it on keyboard
// focus or on touch. So every rule a screen puts in a tooltip is also shown there as text: in the
// row on the detail screens, and in the folded Technical details on the plain dashboard.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';

function svelteFiles(dir: string): string[] {
	return readdirSync(dir).flatMap((n) => {
		const p = join(dir, n);
		return statSync(p).isDirectory() ? svelteFiles(p) : n.endsWith('.svelte') ? [p] : [];
	});
}

// Every title="…" or title={…} attribute: where it starts, where it ends, the tag that carries it.
function titles(src: string): { start: number; end: number; tag: string; value: string }[] {
	const out: { start: number; end: number; tag: string; value: string }[] = [];
	const re = /\stitle=([{"])/g;
	for (let m = re.exec(src); m; m = re.exec(src)) {
		const open = m.index + m[0].length - 1;
		let end = open + 1;
		if (m[1] === '"') end = src.indexOf('"', open + 1) + 1;
		else for (let depth = 1; depth > 0 && end < src.length; end++) depth += src[end] === '{' ? 1 : src[end] === '}' ? -1 : 0;
		const tag = /<([a-zA-Z][\w-]*)[^<]*$/.exec(src.slice(0, m.index))?.[1] ?? '';
		out.push({ start: m.index, end, tag, value: src.slice(open, end) });
	}
	return out;
}

const RULE = "tf('h1_src_rule'";
// The rule argument of a tooltip, e.g. `{ rule: x.rule` in `tf('h1_src_rule', { rule: x.rule })`.
const ARG = /tf\('h1_src_rule',\s*(\{\s*rule:\s*[\w.]+)/;

test('every rule id in a tooltip is also shown as text on the same screen', () => {
	const root = join(import.meta.dirname, '..', 'src');
	let checked = 0;
	for (const file of svelteFiles(root)) {
		const src = readFileSync(file, 'utf8');
		const all = titles(src);
		const ruled = all.filter((x) => x.value.includes(RULE));
		if (!ruled.length) continue;
		checked++;
		// the file with every title attribute cut out must still render each tooltip's own rule
		let rest = src;
		for (const x of [...all].reverse()) rest = rest.slice(0, x.start) + rest.slice(x.end);
		for (const x of ruled) {
			const arg = ARG.exec(x.value)?.[1];
			assert.ok(arg, `${relative(root, file)}: cannot read the rule in ${x.value}`);
			assert.ok(rest.includes(`${RULE}, ${arg}`), `${relative(root, file)}: rule ${arg} only in a title on <${x.tag}>`);
		}
	}
	// the screens this guards still use the tooltip: if none do, this test checks nothing
	assert.ok(checked >= 5, `only ${checked} screens checked`);
});

test('the drug check names its phenoconversion rule as text, not as a heading tooltip', () => {
	const src = readFileSync(join(import.meta.dirname, '..', 'src', 'lib', 'components', 'DrugCheckCard.svelte'), 'utf8');
	assert.ok(!titles(src).some((x) => x.value.includes(RULE)), 'phenoconversion rule still in a title');
	assert.match(src, />\{tf\('h1_src_rule', \{ rule: c\.phenoconversion\[0\]\.rule \}\)\}</);
});

test('the dashboard keeps rule ids out of its words and lists each card rule as text under Technical details', () => {
	const src = readFileSync(join(import.meta.dirname, '..', 'src', 'routes', '+page.svelte'), 'utf8');
	// the Systems Source link reads "Source"; its rule stays in the folded Technical details
	assert.match(src, /aria-label="\{t\('h1_src'\)\}: \{s\.name\}">\{t\('h1_src'\)\}<\/a>/);
	const tech = src.slice(src.indexOf('<details class="foot-hash tech">'), src.indexOf('</details>', src.indexOf('<details class="foot-hash tech">')));
	assert.ok(tech.includes("tf('h1_src_rule', { rule: s.rule })"), 'card rules missing from Technical details');
	assert.ok(tech.includes("tf('h1_src_rule', { rule: x.rule"), 'Due row rules missing from Technical details');
});

test('next draw only renders its rule row when there is a reason', () => {
	const src = readFileSync(join(import.meta.dirname, '..', 'src', 'routes', 'due', 'next-draw', '+page.svelte'), 'utf8');
	assert.match(src, /\{#if d\.sections\.some\(\(sec\) => sec\.items\.some\(\(it\) => it\.reasons\.length > 0\)\)\}\s*<div class="tech-row">\s*\{#each d\.sections/);
});
