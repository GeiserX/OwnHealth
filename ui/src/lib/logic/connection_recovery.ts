// What a connection has read, for its card on the Connections screen: `recovery` in GET
// /api/inboxes/health (routes/recovery.rs). No Svelte, no fetch: tests/connection_recovery.test.ts runs it.

/** One account behind a connection: an Open Wearables vendor, or the connection's only account. */
export interface RecoveryFeed {
	provider: string | null;
	/** Null when the last report did not say. */
	connected: boolean | null;
	/** Days are left for the next sync. */
	catching_up: boolean;
	covered_from: string | null;
	/** Null when no period is known to be read; never a complete one. */
	covered_to: string | null;
	earlier: 'unknown' | 'not_requested' | 'whole_record';
	/** The sign-in left out some kinds of record. */
	scope_limited: boolean;
	/** What the next sync asks for, only where the provider takes an interval. */
	preview: { from: string; to: string; days_per_sync: number } | null;
}

export interface Recovery {
	/** A sync is queued or runs now. */
	running: boolean;
	feeds: RecoveryFeed[];
}

/** `recovery` at `now`: an account whose sign-in ended after the server answered is not connected any more.
 * What it read stays. Only a connection that is one account has a sign-in that ends (`grantEnds`). */
export function recoveryAt(recovery: Recovery, grantEnds: string | null | undefined, now: Date): Recovery {
	if (!grantEnds || new Date(grantEnds) > now) return recovery;
	return { ...recovery, feeds: recovery.feeds.map((f) => (f.provider == null ? { ...f, connected: false } : f)) };
}

/** One line of the card: the i18n keys of its label and its text, and the text's values. */
export interface RecoveryLine {
	label: string;
	text: string;
	vars: Record<string, string | number>;
}

/** The lines of one account, each saying one thing. `at` writes a moment for the reader. */
export function recoveryLines(f: RecoveryFeed, running: boolean, at: (iso: string) => string): RecoveryLine[] {
	const lines: RecoveryLine[] = [];
	const say = (label: string, text: string, vars: RecoveryLine['vars'] = {}) => lines.push({ label: 'con_rec_' + label, text: 'con_rec_' + text, vars });

	say('account', f.connected == null ? 'unknown' : f.connected ? 'connected' : 'disconnected');
	if (f.catching_up) say('catchup', 'pending');
	else if (running && f.connected !== false) say('catchup', 'running');

	if (!f.covered_to) say('covered', 'unknown');
	else if (f.covered_from) say('covered', 'range', { from: at(f.covered_from), to: at(f.covered_to) });
	else say('covered', f.scope_limited ? 'record_limited' : 'record', { to: at(f.covered_to) });

	say('earlier', f.earlier);
	if (f.preview) {
		const { from, to, days_per_sync: n } = f.preview;
		say('next', f.connected === false ? 'preview_back' : 'preview', { from: at(from), to: at(to), n });
	}
	return lines;
}
