/** One open editor. Equivalent refreshes share a token. A switch, even away and
 * back to the same item, leaves outstanding callbacks holding a retired token. */
export function draftScope() {
	let token: symbol | undefined;
	let key: string | undefined;
	return {
		open(profile: string | null | undefined, item: string | null, revision?: unknown) {
			const next = JSON.stringify([profile, item, revision]);
			if (next !== key || !token) {
				key = next;
				token = Symbol();
			}
			return token;
		},
		close() { token = undefined; },
		current(submitted: symbol) { return token === submitted; }
	};
}
