// One request for two parts of a screen that ask for the same thing at the same time. The home page draws
// the profile's dashboard and counts the same dashboard in its household row. Nothing is kept: an answer
// is shared only while its request runs, so a later question always gets a new answer.

/**
 * A caller that joins a running request with the same `key`. `now` says who asks and what they see (the
 * person, the profile on screen, the page's reloads): when any part of it changes, no earlier request is
 * joined again. Make one per page, so a request never crosses to another page either.
 */
export function sharedCalls<T>(): (now: readonly unknown[], key: string, fn: () => Promise<T>) => Promise<T> {
	const running = new Map<string, Promise<T>>();
	let owner: readonly unknown[] = [];
	return (now, key, fn) => {
		if (now.length !== owner.length || now.some((v, i) => v !== owner[i])) running.clear();
		owner = now;
		const joined = running.get(key);
		if (joined) return joined;
		const call = fn();
		running.set(key, call);
		const done = () => {
			if (running.get(key) === call) running.delete(key);
		};
		call.then(done, done);
		return call;
	};
}

/** The parts of a person's access that decide what a profile's screens may show. */
export interface Access {
	slug: string;
	role: string;
	break_glass?: boolean;
	genome_sensitive_ui?: boolean;
	scopes?: readonly string[];
}

/**
 * The Loader key of a profile's data: it changes with the person, the profile and what the person may
 * read there, so data loaded under one access is cleared at once under another.
 */
export const accessKey = (userId: string, p: Access): string =>
	[userId, p.slug, p.role, !!p.break_glass, !!p.genome_sensitive_ui, [...(p.scopes ?? [])].sort().join(',')].join('|');
