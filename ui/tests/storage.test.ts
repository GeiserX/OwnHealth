// A browser that refuses storage (a private window, a blocked site, a full quota) throws on every
// localStorage call. app.html already caught that for the first paint, but the app itself read the saved
// language, the profile on screen and the notices seen without a guard, so the first screen never came.
// Every read and write now goes through src/lib/storage.ts, which treats a refusal as "nothing saved".
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';

const root = join(import.meta.dirname, '..', 'src');
function files(dir: string): string[] {
	return readdirSync(dir).flatMap((n) => {
		const p = join(dir, n);
		return statSync(p).isDirectory() ? files(p) : /\.(ts|js|svelte)$/.test(n) ? [p] : [];
	});
}

function refusing(): Storage {
	const no = () => {
		throw new Error('SecurityError: the operation is insecure');
	};
	return { getItem: no, setItem: no, removeItem: no, clear: no, key: no, length: 0 } as unknown as Storage;
}

function withStorage<T>(value: Storage | 'throws-on-access', run: () => T): T {
	const before = Object.getOwnPropertyDescriptor(globalThis, 'localStorage');
	if (value === 'throws-on-access')
		Object.defineProperty(globalThis, 'localStorage', { configurable: true, get: () => { throw new Error('SecurityError'); } });
	else Object.defineProperty(globalThis, 'localStorage', { configurable: true, value });
	try {
		return run();
	} finally {
		if (before) Object.defineProperty(globalThis, 'localStorage', before);
		else delete (globalThis as { localStorage?: Storage }).localStorage;
	}
}

test('no code in src/ reaches localStorage except through src/lib/storage.ts', () => {
	const bad = files(root)
		.filter((p) => !p.endsWith(join('lib', 'storage.ts')))
		.flatMap((p) =>
			readFileSync(p, 'utf8')
				.split('\n')
				.map((l, i) => ({ l, i }))
				.filter(({ l }) => /\b(localStorage|sessionStorage)\b/.test(l) && !/^\s*(\/\/|\*)/.test(l))
				.map(({ i }) => `${relative(root, p)}:${i + 1}`)
		);
	assert.deepEqual(bad, [], 'unguarded storage calls');
});

test('a browser that refuses storage reads as nothing saved, and writes do not throw', async () => {
	const { saved } = await import('../src/lib/storage.ts');
	for (const s of [refusing(), 'throws-on-access' as const]) {
		withStorage(s, () => {
			assert.equal(saved.getItem('oh.lang'), null);
			assert.doesNotThrow(() => saved.setItem('oh.lang', 'es'));
			assert.doesNotThrow(() => saved.removeItem('oh.notices.shown'));
		});
	}
});

test('storage that works keeps the choice', async () => {
	const { saved } = await import('../src/lib/storage.ts');
	const m = new Map<string, string>();
	const ok = { getItem: (k: string) => m.get(k) ?? null, setItem: (k: string, v: string) => void m.set(k, v), removeItem: (k: string) => void m.delete(k) } as unknown as Storage;
	withStorage(ok, () => {
		saved.setItem('oh.lang', 'pt');
		assert.equal(saved.getItem('oh.lang'), 'pt');
		saved.removeItem('oh.lang');
		assert.equal(saved.getItem('oh.lang'), null);
	});
});

test('control: an unguarded read in a refusing browser throws', () => {
	withStorage(refusing(), () => assert.throws(() => globalThis.localStorage.getItem('oh.lang')));
});
