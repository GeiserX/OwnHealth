// A browser that refuses storage (a private window, a blocked site, a full quota) throws on every
// localStorage call. app.html already caught that for the first paint, but the app itself read the saved
// language, the profile on screen and the notices seen without a guard, so the first screen never came.
// Every read and write now goes through src/lib/storage.ts, which treats a refusal as "nothing saved".
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';
import type { Notice, Notices } from '../src/lib/api/types.ts';
import type { NoticeView } from '../src/lib/logic/breakglass.ts';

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
	const restore = () => {
		if (before) Object.defineProperty(globalThis, 'localStorage', before);
		else delete (globalThis as { localStorage?: Storage }).localStorage;
	};
	let out: T;
	try {
		out = run();
	} catch (e) {
		restore();
		throw e;
	}
	// an async run keeps the storage until it settles
	if (out instanceof Promise) return out.finally(restore) as T;
	restore();
	return out;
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
			assert.doesNotThrow(() => saved.removeItem('oh.lang'));
			assert.doesNotThrow(() => saved.removeItem('oh.notices.shown'));
		});
	}
});

test('a write the browser refuses holds in this page until it is removed (a logout)', async () => {
	const { saved } = await import('../src/lib/storage.ts');
	withStorage(refusing(), () => {
		saved.setItem('oh.notices.shown', 'u1');
		assert.equal(saved.getItem('oh.notices.shown'), 'u1', 'the notices opened once: not again in this page');
		saved.removeItem('oh.notices.shown');
		assert.equal(saved.getItem('oh.notices.shown'), null, 'the next login opens them again');
	});
});

test('storage that reads but refuses writes: the page still remembers its write', async () => {
	// The notices opened for this login; the write of that failed (a full quota), the read works and
	// says nothing. Without a memory of the write, the next refresh opens the panel again.
	const { saved } = await import('../src/lib/storage.ts');
	const { NOTICES_SHOWN, noticeLoader } = await import('../src/lib/logic/breakglass.ts');
	saved.removeItem(NOTICES_SHOWN);
	const m = new Map<string, string>();
	const readOnly = {
		getItem: (k: string) => m.get(k) ?? null,
		setItem: () => {
			throw new Error('QuotaExceededError');
		},
		removeItem: (k: string) => void m.delete(k)
	} as unknown as Storage;
	await withStorage(readOnly, async () => {
		const unread: Notices = {
			items: [
				{
					id: 'n1',
					kind: 'break_glass.request',
					profile: { id: 'p1', slug: 'robin', display_name: 'Robin Example' },
					request_id: 'r1',
					actor: null,
					contact: { user_id: 'u-sam', display_name: 'Sam Example' },
					created_at: '2026-11-24T10:00:00Z',
					read_at: null
				} as Notice
			],
			uses: [],
			unread: 1
		};
		const v: NoticeView = { data: null, error: null, open: false };
		const load = noticeLoader(v, () => 'u1', async () => unread, saved);
		await load();
		assert.equal(v.open, true, 'unread notices open the panel once');
		v.open = false; // the person closes the panel
		await load(); // the tab comes back a minute later
		assert.equal(v.open, false, 'closed notices stay closed for this login');
		assert.equal(saved.getItem(NOTICES_SHOWN), 'u1');
		saved.removeItem(NOTICES_SHOWN); // logout
		assert.equal(saved.getItem(NOTICES_SHOWN), null);
	});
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
