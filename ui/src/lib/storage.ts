// The app's saved choices (language, profile on screen, notices seen) in the browser's localStorage.
// A browser can refuse storage: a private window, a blocked site, a full quota. Then reading throws
// SecurityError and writing throws QuotaExceededError, and an unguarded call stops the app before its
// first screen. Every read and write goes through here: a refusal reads as "nothing saved" and a write
// that fails is dropped, as src/app.html does for the language before the first paint.
// tests/storage.test.ts fails when code in src/ reaches localStorage another way.

function store(): Storage | null {
	try {
		return globalThis.localStorage ?? null;
	} catch {
		return null;
	}
}

export const saved = {
	getItem(key: string): string | null {
		try {
			return store()?.getItem(key) ?? null;
		} catch {
			return null;
		}
	},
	setItem(key: string, value: string): void {
		try {
			store()?.setItem(key, value);
		} catch {
			// not saved: the choice holds until the page reloads
		}
	},
	removeItem(key: string): void {
		try {
			store()?.removeItem(key);
		} catch {
			// nothing saved to remove
		}
	}
};
