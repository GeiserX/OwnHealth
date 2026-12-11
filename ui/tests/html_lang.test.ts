// The page names its language before the first paint (walkthrough W37). app.html shipped
// <html lang="en"> and the app set the real language only after it started, so the browser offered to
// translate a Spanish page and a screen reader read its first paint in the wrong voice. A small script in
// app.html now sets lang and dir by the app's own rule (pickLang); this runs it as a browser would.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { LANGS, RTL, dirOf, pickLang } from '../src/lib/i18n/langs.ts';

const html = readFileSync(new URL('../src/app.html', import.meta.url), 'utf8');
const head = html.slice(0, html.indexOf('%sveltekit.head%'));
const inline = /<script>([\s\S]*?)<\/script>/.exec(head)?.[1] ?? '';

/** The page's <html lang dir> once the head script ran, for a URL query, a saved choice and a browser. */
function firstPaint(search: string, saved: string | null, browser: string | undefined, storageFails = false) {
	const root = { lang: 'en', dir: 'ltr' };
	runInNewContext(inline, {
		document: { documentElement: root },
		location: { search },
		navigator: { language: browser },
		URLSearchParams,
		localStorage: {
			getItem: (k: string) => {
				if (storageFails) throw new Error('SecurityError');
				return k === 'oh.lang' ? saved : null;
			}
		}
	});
	return root;
}

test('app.html sets the language in its head, before the app or any content', () => {
	assert.ok(inline.includes('documentElement.lang'), 'no head script sets <html lang>');
	assert.ok(head.indexOf('<script>') < head.indexOf('<title>'), 'the script runs before the page has content');
});

test('the first paint has the language the app will show, by the same rule', () => {
	const queries = ['', '?lang=de', '?lang=zz', '?x=1&lang=pt'];
	const saved = [null, 'es', 'fr', 'zz'];
	const browsers = [undefined, 'es-ES', 'en-US', 'ca', 'ja-JP', 'IT-it'];
	let n = 0;
	for (const q of queries)
		for (const s of saved)
			for (const b of browsers) {
				const want = pickLang(new URLSearchParams(q).get('lang'), s, b);
				assert.deepEqual(firstPaint(q, s, b), { lang: want, dir: dirOf(want) }, `${q} ${s} ${b}`);
				n++;
			}
	assert.equal(n, 96);
	// a Spanish reader on a Spanish browser: the page is Spanish from its first paint
	assert.deepEqual(firstPaint('', null, 'es-ES'), { lang: 'es', dir: 'ltr' });
	// storage the browser refuses (a private window): the browser's language still counts
	assert.deepEqual(firstPaint('', 'fr', 'es-ES', true), { lang: 'es', dir: 'ltr' });
});

test('the head script knows every registry language and every right-to-left one', () => {
	const list = (name: string) => JSON.parse((new RegExp(`var ${name} = (\\[[^\\]]*\\]);`).exec(inline)?.[1] ?? 'null').replaceAll("'", '"'));
	assert.deepEqual(list('langs'), LANGS.map((l) => l.code));
	assert.deepEqual(list('rtl'), [...RTL]);
});

test('control: the old template, with no head script, leaves a Spanish reader on English', () => {
	const root = { lang: 'en', dir: 'ltr' };
	runInNewContext('', { document: { documentElement: root } });
	assert.notEqual(root.lang, pickLang(null, null, 'es-ES'));
});
