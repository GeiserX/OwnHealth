// The browser fetches one language at a time (src/lib/i18n/langs.ts): the strings arrive before the page
// changes, a failure keeps the language, and no screen brings the other languages into the first download.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';
import { LANGS as REGISTRY, loadTable, type Lang, type Table } from '../src/lib/i18n/langs.ts';
import { LANGS, tableOf } from '../src/lib/i18n/tables.ts';
import { switcher } from '../src/lib/i18n/switch.ts';

test('each language loads its own strings, the ones the other tests read', async () => {
	assert.deepEqual(LANGS.map((l) => l.code), REGISTRY.map((l) => l.code));
	for (const l of REGISTRY) assert.equal(await loadTable(l.code), tableOf(l.code), l.code);
});

/** A switch whose downloads the test ends by hand. */
function byHand() {
	const shown: Lang[] = [];
	const waits = new Map<Lang, { ok: () => void; fail: () => void }>();
	const change = switcher(
		(lang) => new Promise<Table>((resolve, reject) => waits.set(lang, { ok: () => resolve(tableOf(lang)), fail: () => reject(new TypeError('Failed to fetch')) })),
		(lang, table) => {
			assert.equal(table, tableOf(lang));
			shown.push(lang);
		}
	);
	return { shown, waits, change };
}

test('the page changes only once the strings are there', async () => {
	const { shown, waits, change } = byHand();
	const done = change('de');
	await Promise.resolve();
	assert.deepEqual(shown, []);
	waits.get('de')!.ok();
	assert.equal(await done, 'shown');
	assert.deepEqual(shown, ['de']);
});

test('a language that cannot be read changes nothing, and the next pick works', async () => {
	const { shown, waits, change } = byHand();
	const first = change('fr');
	waits.get('fr')!.fail();
	assert.equal(await first, 'failed');
	assert.deepEqual(shown, []);
	const second = change('it');
	waits.get('it')!.ok();
	assert.equal(await second, 'shown');
	assert.deepEqual(shown, ['it']);
});

test('the last pick counts, also when an earlier one arrives or fails after it', async () => {
	for (const late of ['ok', 'fail'] as const) {
		const { shown, waits, change } = byHand();
		const first = change('de');
		const second = change('pt');
		waits.get('pt')!.ok();
		assert.equal(await second, 'shown');
		waits.get('de')![late]();
		assert.equal(await first, 'replaced', late);
		assert.deepEqual(shown, ['pt'], late);
	}
});

// A plain import of a language file (or of tables.ts) puts it into the first download of every reader.
const WHOLE = /(?:from|^\s*import)\s*['"][^'"]*\/(?:ca|de|fr|it|pt|tables)(?:\.ts)?['"]/m;

function sources(dir: string): string[] {
	return readdirSync(dir).flatMap((n) => {
		const p = join(dir, n);
		return statSync(p).isDirectory() ? sources(p) : /\.(ts|svelte)$/.test(n) ? [p] : [];
	});
}

test('no screen imports a language file whole', () => {
	const root = join(import.meta.dirname, '../src');
	const files = sources(root).filter((f) => WHOLE.test(readFileSync(f, 'utf8')));
	assert.deepEqual(files.map((f) => relative(root, f)), ['lib/i18n/tables.ts']);
});

/** Whether a file holds one of `texts`. */
const holds = (source: string, texts: Set<string>): boolean => [...source.matchAll(/"((?:[^"\\\n]|\\.)*)"/g)].some((m) => texts.has(m[1]));

/** The longer texts of the fetched languages, as their files write them. Short ones can be the same word in two languages. */
function fetchedTexts(): Set<string> {
	const here = new Set<string>([...Object.values(tableOf('en')), ...Object.values(tableOf('es'))]);
	const later = LANGS.filter((l) => l.code !== 'en' && l.code !== 'es').flatMap((l) => Object.values(l.table));
	return new Set(later.filter((text) => text.length > 24 && !here.has(text)).map((text) => JSON.stringify(text).slice(1, -1)));
}

test('no other file holds the texts of a language that is fetched later', () => {
	const own = new Set(LANGS.map((l) => `lib/i18n/${l.code}.ts`));
	const root = join(import.meta.dirname, '../src');
	const texts = fetchedTexts();
	const files = sources(root).filter((f) => holds(readFileSync(f, 'utf8'), texts));
	assert.deepEqual(files.map((f) => relative(root, f)).filter((f) => !own.has(f)), []);
	// control: the scan finds the texts in their own files
	assert.deepEqual(files.map((f) => relative(root, f)).filter((f) => own.has(f)).sort(), [...own].filter((f) => !/\/(en|es)\.ts$/.test(f)).sort());
});

test('control: the scan sees a whole import and lets the loader pass', () => {
	for (const line of ["import { de } from './de.ts';", "	import { LANGS } from '#lib/i18n/tables';", 'export { pt } from "../i18n/pt.ts";', "import '#lib/i18n/fr';"]) assert.ok(WHOLE.test(line), line);
	for (const line of ["load: async () => (await import('./de.ts')).de", "import { LANGS } from '#lib/i18n/langs';", "import { dict } from './dict.ts';"]) assert.ok(!WHOLE.test(line), line);
});
