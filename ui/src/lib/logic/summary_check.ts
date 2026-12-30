// Whether the doctor summary on screen may hold an old value. The page holds one PDF; this asks the
// server about that one, when the page gets the focus back, and never on a loop.

type Timers = { set: (f: () => void, ms: number) => unknown; clear: (h: unknown) => void };

/** The least time between two questions about one summary. */
export const CHECK_GAP_MS = 30_000;
/** One return to a tab fires `visibilitychange` and `focus` together: a wake this soon is the same one. */
export const SAME_RETURN_MS = 1_000;

/**
 * `hold()` a new summary, `drop()` it when it leaves the page, `wake()` when a value may have changed.
 * `ask` reads the answer for the summary held and `show` gets it. An answer that comes after another
 * `hold()` or a `drop()` is about a summary that is gone, so it is never shown. A `wake()` too soon
 * after the last question waits for its turn, and several of them ask once. The second event of one
 * return is no `wake()` of its own. A failed question says nothing: the page stays as it was.
 */
export function summaryCheck<T>(opts: {
	ask: (held: T) => Promise<boolean>;
	show: (outdated: boolean) => void;
	gap?: number;
	same?: number;
	now?: () => number;
	timers?: Timers;
}): { hold: (held: T) => void; drop: () => void; wake: () => void } {
	const gap = opts.gap ?? CHECK_GAP_MS;
	const same = opts.same ?? SAME_RETURN_MS;
	const now = opts.now ?? Date.now;
	const timers = opts.timers ?? {
		set: (f: () => void, ms: number) => setTimeout(f, ms),
		clear: (h: unknown) => clearTimeout(h as ReturnType<typeof setTimeout>)
	};
	type Turn = { held: T; woke: number; asked: number; asking: boolean; again: boolean; timer: unknown };
	let current: Turn | null = null;

	function drop() {
		if (current?.timer !== undefined) timers.clear(current?.timer);
		current = null;
	}

	function hold(held: T) {
		drop();
		current = { held, woke: -Infinity, asked: -Infinity, asking: false, again: false, timer: undefined };
	}

	function wake() {
		const turn = current;
		if (!turn) return;
		const since = now() - turn.woke;
		// the second event of one return; a clock that was set back does not count as one
		if (since >= 0 && since < same) return;
		turn.woke = now();
		ask(turn);
	}

	function ask(turn: Turn) {
		if (turn.timer !== undefined) return;
		// the answer under way may be older than the change this wake is about
		if (turn.asking) {
			turn.again = true;
			return;
		}
		const wait = turn.asked + gap - now();
		if (wait <= 0) void run(turn);
		else
			turn.timer = timers.set(() => {
				turn.timer = undefined;
				void run(turn);
			}, wait);
	}

	async function run(turn: Turn) {
		turn.asking = true;
		turn.asked = now();
		try {
			const outdated = await opts.ask(turn.held);
			if (current === turn) opts.show(outdated);
		} catch {
			/* no answer: nothing to say */
		}
		turn.asking = false;
		if (current === turn && turn.again) {
			turn.again = false;
			ask(turn);
		}
	}

	return { hold, drop, wake };
}
