// Another account is signed in, and an answer of the old page is still on its way: its body reaches nobody. Synthetic answers only.
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import { test } from 'node:test';

type Leaving = typeof import('../src/lib/logic/leaving.ts');
const src = new URL('../src/', import.meta.url);
const read = (name: string) => readFileSync(new URL(name, src), 'utf8');

/** An answer whose headers are there and whose body is not. `end` sends the rest of it, or breaks it off. */
function answer(status: number) {
	let body!: ReadableStreamDefaultController<Uint8Array>;
	const res = new Response(new ReadableStream<Uint8Array>({ start: (c) => void (body = c) }), { status });
	return {
		res,
		end(whole: boolean) {
			if (!whole) return body.error(new TypeError('the connection broke'));
			body.enqueue(new TextEncoder().encode('{"detail":{"code":"synthetic"}}'));
			body.close();
		}
	};
}

let pages = 0;
/** What the caller of a reader has after the body ended: a value, an error or nothing. Each call is a page of its own. */
async function has(reader: (page: Leaving, res: Response) => Promise<unknown>, status: number, whole: boolean, leaves: boolean) {
	const page: Leaving = await import(`../src/lib/logic/leaving.ts?page=${++pages}`);
	const { res, end } = answer(status);
	let got = 'nothing';
	reader(page, res).then(() => (got = 'a value'), () => (got = 'an error'));
	if (leaves) page.leave();
	end(whole);
	await new Promise((resolve) => setTimeout(resolve, 50));
	return got;
}

// core.ts, family.ts and shc.ts need the bundler, so their source is read for the call that the test makes.
// `broken`: what a caller has of a body that breaks off, when the page stays
const READERS = [
	{ name: 'an answer', file: 'core.ts', call: 'undefined : await bodyJson(res)) as T', status: 200, broken: 'an error', reader: (page: Leaving, res: Response) => page.bodyJson(res) },
	{ name: 'a refusal', file: 'core.ts', call: 'const body = await bodyJson(res);', status: 409, broken: 'an error', reader: (page: Leaving, res: Response) => page.bodyJson(res) },
	{ name: 'a download', file: 'core.ts', call: 'blob: await bodyBlob(res)', status: 200, broken: 'an error', reader: (page: Leaving, res: Response) => page.bodyBlob(res) },
	{ name: 'a family tree file', file: 'family.ts', call: 'await bodyJson(res).catch(() => null)', status: 422, broken: 'a value', reader: (page: Leaving, res: Response) => page.bodyJson(res).catch(() => null) },
	{ name: 'a health card', file: 'shc.ts', call: 'await bodyJson(res).catch(() => null)', status: 422, broken: 'a value', reader: (page: Leaving, res: Response) => page.bodyJson(res).catch(() => null) }
];
for (const { name, file, call, status, broken, reader } of READERS)
	test(`the body of ${name} reaches nobody once the page leaves`, async () => {
		assert.equal(read(`lib/api/${file}`).split(call).length, 2, `${file}: ${call}`);
		// the page stays: as before
		assert.equal(await has(reader, status, true, false), 'a value');
		assert.equal(await has(reader, status, false, false), broken);
		assert.equal(await has(reader, status, true, true), 'nothing', 'the body came whole');
		assert.equal(await has(reader, status, false, true), 'nothing', 'the body broke off');
	});

test('every body of an answer is read in one place', () => {
	const direct = readdirSync(src, { recursive: true, encoding: 'utf8' })
		.filter((name) => /\.(ts|svelte)$/.test(name))
		.flatMap((name) => [...read(name).matchAll(/\.\s*(json|blob|text)\s*\(\s*\)/g)].map((m) => `${name}: ${m[1]}`));
	assert.deepEqual(direct, ['lib/logic/leaving.ts: json', 'lib/logic/leaving.ts: blob']);
});
