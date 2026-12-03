// The rule behind a Due row or a drug-check card is for whoever checks. A title tooltip on a plain
// div or heading is one hover away: keyboard, touch and screen reader users never reach it. So a screen
// that puts the rule in such a tooltip also shows it as text (the Technical details fold).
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
const FOCUSABLE = new Set(['a', 'button']);

test('a rule id in a hover-only tooltip is also shown as text on the same screen', () => {
	const root = join(import.meta.dirname, '..', 'src');
	let checked = 0;
	for (const file of svelteFiles(root)) {
		const src = readFileSync(file, 'utf8');
		const all = titles(src);
		const hoverOnly = all.filter((x) => x.value.includes(RULE) && !FOCUSABLE.has(x.tag));
		if (!hoverOnly.length) continue;
		checked++;
		// the file with every title attribute cut out must still render the rule
		let rest = src;
		for (const x of [...all].reverse()) rest = rest.slice(0, x.start) + rest.slice(x.end);
		assert.ok(rest.includes(RULE), `${relative(root, file)}: rule only in a title on <${hoverOnly.map((x) => x.tag).join('>, <')}>`);
	}
	// the screens this guards still use the tooltip: if none do, this test checks nothing
	assert.ok(checked >= 3, `only ${checked} screens checked`);
});

test('the drug check names its phenoconversion rule as text, not as a heading tooltip', () => {
	const src = readFileSync(join(import.meta.dirname, '..', 'src', 'lib', 'components', 'DrugCheckCard.svelte'), 'utf8');
	assert.ok(!titles(src).some((x) => x.value.includes(RULE)), 'phenoconversion rule still in a title');
	assert.match(src, />\{tf\('h1_src_rule', \{ rule: c\.phenoconversion\[0\]\.rule \}\)\}</);
});
