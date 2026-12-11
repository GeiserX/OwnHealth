// The app's saved choices (language, profile on screen, notices seen) in the browser's localStorage.
// A browser can refuse storage: a private window, a blocked site, a full quota. Then reading throws
// SecurityError and writing throws QuotaExceededError, and an unguarded call stops the app before its
// first screen. Every read and write goes through here: a refusal reads as "nothing saved", as src/app.html
// does for the language before the first paint, and a write that fails is kept in this page's memory, so
// the choice holds until the page reloads (the notices seen: a refused write must not open them again).
// tests/storage.test.ts fails when code in src/ reaches localStorage another way.

function store(): Storage | null {
	try {
		return globalThis.localStorage ?? null;
	} catch {
		return null;
	}
}

// What this page wrote or removed while the browser refused it (null: removed). It wins over storage.
const memory = new Map<string, string | null>();

export const saved = {
	getItem(key: string): string | null {
		if (memory.has(key)) return memory.get(key) ?? null;
		try {
			return store()?.getItem(key) ?? null;
		} catch {
			return null;
		}
	},
	setItem(key: string, value: string): void {
		try {
			const s = store();
			if (!s) throw new Error('no storage');
			s.setItem(key, value);
			memory.delete(key);
		} catch {
			// not saved: the choice holds in this page until it reloads
			memory.set(key, value);
		}
	},
	removeItem(key: string): void {
		try {
			const s = store();
			if (!s) throw new Error('no storage');
			s.removeItem(key);
			memory.delete(key);
		} catch {
			// a saved value that could not be removed reads as gone in this page
			memory.set(key, null);
		}
	}
};
