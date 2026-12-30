// Decisions on review rows whose request broke off: nobody knows yet whether the server saved them. They stay in
// the memory of this page, never in storage, the address or a log. The page looks at the server and says what it
// found; it sends nothing by itself. The person decides again on the row. Free of runes and of fetch, so
// tests/draft.test.ts runs it under node; state/draft.svelte.ts connects it to the app.
import type { Me, ReviewItem } from '../api/types.ts';
import type { Shown } from './accept_body.ts';
import { shownDay } from './date_order.ts';

export type Edits = Record<string, unknown>;
/** The person signed in and the profile on screen, by id. A `profile` of null belongs to every profile. */
export interface Who {
	user: string;
	profile: string | null;
}
/** What the person saw of the item when they decided. */
export interface Seen {
	kind: string;
	/** The server's token of the card, or null when it gave none. */
	token: string | null;
	document_id: string | null;
	reasons: string[];
	page_no: unknown;
	checks: unknown;
	observation: Record<string, unknown>;
	/** The stored result that the accept replaces, as an `amended_report` names it. */
	old: { id: unknown; value: unknown; unit: unknown; day: unknown; stored: unknown; corrected: unknown; fields: unknown } | null;
}
export interface Draft {
	/** Tells this decision from a later one, so an answer that comes late changes only its own. */
	n: number;
	who: Who;
	id: string;
	name: string;
	edits: Edits | undefined;
	seen: Seen;
	/** The item as it is now, when it differs from `seen`. */
	now: Seen | null;
	/** Why the server refused to save it. */
	refused: unknown;
	/**
	 * `sending`: the request runs. `check`: look at the server before anything is shown. `looking`: that look runs.
	 * `unknown`: the look failed. `open`: not saved. `changed`: not saved, and the item is another one than the
	 * person saw. `accepted`: the row was accepted from the same account, and nothing says that it was this decision.
	 */
	state: 'sending' | 'check' | 'looking' | 'unknown' | 'open' | 'changed' | 'accepted';
	/** The page that sent it is gone, so the panel says what the server answered. */
	left?: boolean;
}
/**
 * What is left to say when the draft is gone. `gone` holds no name: the person may no longer see the item.
 * `saved`: the server answered that it took this decision, after the page that sent it was gone.
 */
export interface Ended {
	n: number;
	who: Who;
	state: 'decided' | 'gone' | 'saved';
	name: string;
}
export type Held = Draft | Ended;

export const isDraft = (h: Held): h is Draft => 'seen' in h;
/** A request or a look runs, or the look is about to: no row takes a decision before its answer. */
export const runs = (h: Held): boolean => ['sending', 'check', 'looking'].includes(h.state);

const statusOf = (e: unknown) => (e as { status?: unknown } | null)?.status;
/** The server's refusal of an accept that says another kind or day than the row has now. */
const itemChanged = (e: unknown) => (e as { code?: unknown } | null)?.code === 'review_item_changed';

/**
 * Whether a failed request leaves open what the server did: no answer, a broken one, a 5xx, a session that
 * ended, or a 4xx from something in between that gives no code (api/core.ts then names it `http_…`). A 4xx
 * with a code is the server's own refusal.
 */
export function interrupted(e: unknown): boolean {
	const status = statusOf(e);
	if (typeof status !== 'number') return true;
	return status === 401 || status >= 500 || String((e as { code?: unknown }).code ?? 'http_').startsWith('http_');
}

/**
 * The clearing rule: a draft or its message stays only with its own user and its own profile. When this person no longer
 * decides on its rows, only the message without a name stays, as after a look or a sign-in that finds it. A request that
 * runs waits for its answer: nothing shows it. `me`: that person as the server told last, with the role on each profile.
 */
export const keptFor = (held: Held[], who: Who | null, me: Pick<Me, 'profiles'> | null): Held[] =>
	held
		.map((h) => (h.who.profile === null || h.state === 'sending' || (me && mayReview(me, h.who.profile)) ? h : ended(h, 'gone')))
		.filter((h) => h.who.user === who?.user && (h.who.profile === null || h.who.profile === who.profile));

/** Whether this person can still decide on the rows of a profile. The server checks it again on each accept. */
export function mayReview(me: Pick<Me, 'profiles'>, profile: string | null): boolean {
	return me.profiles.some((p) => p.id === profile && ['owner', 'guardian', 'caregiver'].includes(p.role));
}

/** A copy of what matters for the decision, also of a reactive object. */
export function seenOf(item: Pick<ReviewItem, 'kind' | 'seen' | 'document_id' | 'reasons' | 'payload'>): Seen {
	const p = item.payload;
	return JSON.parse(
		JSON.stringify({
			kind: item.kind,
			token: item.seen ?? null,
			document_id: item.document_id ?? null,
			reasons: item.reasons ?? [],
			page_no: p.page_no ?? null,
			checks: p.checks ?? [],
			observation: p.observation ?? {},
			old:
				item.kind === 'amended_report'
					? { id: p.old_observation_id ?? null, value: p.old_printed_value ?? null, unit: p.old_printed_unit ?? null, day: p.old_effective_date ?? null, stored: p.old_value ?? null, corrected: p.old_corrected ?? null, fields: p.old_fields ?? null }
					: null
		})
	) as Seen;
}

/** The same text for the same content, whatever the order of the keys. */
function stable(v: unknown): string {
	return JSON.stringify(v, (_, x) =>
		x && typeof x === 'object' && !Array.isArray(x) ? Object.fromEntries(Object.entries(x).sort(([a], [b]) => (a < b ? -1 : 1))) : x
	);
}

export interface Change {
	/** The dict key of the field's name. */
	key: string;
	before: string;
	after: string;
}
const PRINTED: [string, string][] = [
	['printed_name', 'i2_h_name'],
	['printed_value', 'i2_value'],
	['printed_unit', 'i2_unit'],
	['printed_ref_range', 'i2_range'],
	['effective_at', 'i2_date'],
	['loinc', 'i2_loinc_code'],
	['alias_group', 'i2_group_key']
];
const STORED: [string, string][] = [
	['value_num', 'i2_value'],
	['unit_ucum', 'i2_unit']
];
/** The fields of an edit, by the label of their input. */
export const EDITED: [string, string][] = [...STORED, ['loinc', 'i2_loinc_code'], ['alias_group', 'i2_group_key']];

/** What changed between two states of an item: its fields in words, and whether anything else did. */
export function changes(before: Seen, after: Seen): { lines: Change[]; other: boolean } {
	const text = (s: Seen, field: string) => {
		const v = String(s.observation[field] ?? '').trim();
		return field === 'effective_at' ? v.slice(0, 10) : v;
	};
	const differ = (fields: [string, string][]) =>
		fields.map(([field, key]) => ({ field, key, before: text(before, field), after: text(after, field) })).filter((l) => l.before !== l.after);
	let lines = differ(PRINTED);
	const reading = lines.some((l) => l.field === 'printed_value' || l.field === 'printed_unit');
	// the stored value follows the printed one, so it has a line of its own only when it changed alone
	if (!reading) lines = [...lines, ...differ(STORED)];
	const said = new Set(lines.map((l) => l.field));
	const rest = (s: Seen) =>
		stable({ ...s, token: null, observation: Object.fromEntries(Object.entries(s.observation).filter(([k]) => !said.has(k) && !(reading && /^(value|unit)_/.test(k)))) });
	// the token follows every change, so it tells something only when no field does
	const other = rest(before) !== rest(after) || (!lines.length && before.token !== after.token);
	return { lines: lines.map(({ key, before, after }) => ({ key, before, after })), other };
}

const ended = (d: Held, state: Ended['state']): Ended =>
	state === 'gone' ? { n: d.n, who: { user: d.who.user, profile: null }, state, name: '' } : { n: d.n, who: d.who, state, name: d.name };

/** What the server's own state says about a draft. `item` is null when the person can no longer open it. */
export function judge(d: Draft, item: ReviewItem | null): Held {
	if (!item || item.profile_id !== d.who.profile) return ended(d, 'gone');
	if (item.status === 'accepted' && item.decided_by === d.who.user) return { ...d, now: null, refused: null, state: 'accepted' };
	if (item.status !== 'open') return ended(d, 'decided');
	const now = seenOf(item);
	return sameSeen(now, d.seen) ? { ...d, now: null, state: 'open' } : { ...d, now, state: 'changed' };
}

/** Whether two states of an item are the same for a decision. */
export const sameSeen = (a: Seen, b: Seen): boolean => stable(a) === stable(b);

/** Where the decisions are kept. */
export interface Slot {
	held: Held[];
}
export interface Deps {
	who: () => Who | null;
	/** That person as the server told last, with the role on each profile. */
	rights: () => Pick<Me, 'profiles'> | null;
	/** The item with the token, and `saw` and `day`, its kind and its day: all as the person decided on it. The server refuses the accept when one of them is another one now. */
	accept: (item: Shown, edits: Edits | undefined, saw: string, day: string | null) => Promise<unknown>;
	me: () => Promise<Me>;
	item: (id: string) => Promise<ReviewItem>;
	/** Somebody else is signed in now: nothing on this page is theirs. */
	otherUser: () => void;
}

/** The decisions under way and what became of them. Nothing here sends a decision without a call to `send`. */
export function draftKeeper(s: Slot, deps: Deps) {
	let last = 0;
	/** Drop what belongs to an earlier user or profile, or to rows that this person no longer decides on. */
	function keep(): void {
		const held = keptFor(s.held, deps.who(), deps.rights());
		if (held.length !== s.held.length || held.some((h, i) => h !== s.held[i])) s.held = held;
	}
	/** Write the next state of a decision, or end it with null. False when it is gone already: a late answer changes nothing. */
	function put(n: number, next: Held | null): boolean {
		keep();
		if (!s.held.some((h) => h.n === n)) return false;
		s.held = s.held.flatMap((h) => (h.n !== n ? [h] : next ? [next] : []));
		return true;
	}
	function drop(): void {
		s.held = [];
	}
	/** The row was decided: no earlier decision on it waits any more. */
	function settle(id: string, except?: number): void {
		s.held = s.held.filter((h) => !isDraft(h) || h.id !== id || h.n === except);
	}
	const again = (h: Held): Held => (isDraft(h) && h.state !== 'sending' ? { ...h, now: null, state: 'check' } : h);
	/** Something can have changed the rows: what an earlier look found counts no more. */
	function recheck(): void {
		s.held = s.held.map(again);
	}
	/** The person leaves the page: the same, and a message was read. A request that still runs has lost its page. */
	function leave(): void {
		s.held = s.held.filter(isDraft).map((h) => (h.state === 'sending' ? { ...h, left: true } : again(h)));
	}

	/**
	 * Send a decision. True when it was saved. False when its request broke off or the row is another one by now,
	 * which the panel then says, and when the draft is gone. Any other refusal is thrown to the caller, while its
	 * page is there. `opened` is the row as it was when its form opened: a row that is another one since then is
	 * not sent, and the panel shows the change first.
	 */
	async function send(item: ReviewItem, edits?: Edits, opened?: Seen): Promise<boolean> {
		const who = deps.who();
		if (!who) throw new Error('unauthenticated');
		// two clicks before the button is disabled are one decision
		if (s.held.some((h) => isDraft(h) && h.id === item.id && h.state === 'sending')) return false;
		const seen = opened ?? seenOf(item);
		const d: Draft = { n: ++last, who, id: item.id, name: String(seen.observation.printed_name ?? ''), edits: edits && { ...edits }, seen, now: null, refused: null, state: 'sending' };
		if (!sameSeen(seen, seenOf(item))) {
			s.held = [...s.held, { ...d, state: 'check' }];
			settle(d.id, d.n);
			return false;
		}
		s.held = [...s.held, d];
		const left = () => s.held.some((h) => h.n === d.n && isDraft(h) && h.left);
		try {
			await deps.accept({ id: d.id, kind: item.kind, seen: seen.token ?? undefined }, edits, seen.kind, shownDay({ observation: seen.observation }));
		} catch (e) {
			const lost = interrupted(e);
			// a refusal whose page is gone has only the panel to say it
			const open = lost || itemChanged(e) || left();
			if (!put(d.n, open ? { ...d, state: 'check', refused: lost ? null : e } : null)) return false;
			if (open) settle(d.id, d.n);
			else {
				// an earlier request for the row can have arrived in the meantime
				recheck();
				throw e;
			}
			return false;
		}
		if (!put(d.n, left() ? { n: d.n, who, state: 'saved', name: d.name } : null)) return false;
		settle(d.id);
		return true;
	}

	/**
	 * Whether a draft is still what the panel offered, against the row that was read since, or against a new look
	 * when the list does not hold the row. If it is not, the panel says what is new, and the form does not open.
	 */
	async function stands(d: Draft, item: ReviewItem | null): Promise<boolean> {
		keep();
		if (!s.held.includes(d)) return false;
		if (item) put(d.n, judge(d, item));
		else await look(d.n);
		const h = s.held.find((x) => x.n === d.n);
		return !!h && isDraft(h) && ['open', 'changed'].includes(h.state) && sameSeen(h.now ?? h.seen, d.now ?? d.seen);
	}

	/**
	 * Ask the server who is signed in, whether their role still decides on the rows of the profile, and what became of
	 * the item. True when it answered and the answer still counts.
	 */
	async function look(n: number): Promise<boolean> {
		keep();
		const d = s.held.find((h) => h.n === n);
		if (!d || !isDraft(d) || d.state === 'sending' || d.state === 'looking') return false;
		const mine: Draft = { ...d, state: 'looking' };
		put(n, mine);
		// a later look, a sign-in or a return to the page put another state in its place
		const counts = () => {
			keep();
			return s.held.includes(mine);
		};
		try {
			const me = await deps.me();
			if (!counts()) return false;
			if (me.user.id !== d.who.user) {
				drop();
				deps.otherUser();
				return false;
			}
			const next = mayReview(me, d.who.profile) ? judge(d, await openItem(d.id)) : ended(d, 'gone');
			return counts() && put(n, next);
		} catch (e) {
			// a session that ended: look again after the sign-in
			if (counts()) put(n, { ...d, state: statusOf(e) === 401 ? 'check' : 'unknown' });
			return false;
		}
	}
	async function openItem(id: string): Promise<ReviewItem | null> {
		try {
			return await deps.item(id);
		} catch (e) {
			if ([403, 404].includes(statusOf(e) as number)) return null;
			throw e;
		}
	}

	/** After a sign-in: whether this page goes on. If not, the drafts are gone and the page must load again. */
	function signedIn(me: Me): boolean {
		leave();
		if (!s.held.length || s.held[0].who.user !== me.user.id) {
			drop();
			return false;
		}
		// a new number: a late answer changes nothing after a sign-in
		s.held = s.held.map((h) => (isDraft(h) && !mayReview(me, h.who.profile) ? { ...ended(h, 'gone'), n: ++last } : h));
		return true;
	}

	return { keep, drop, close: (n: number) => void put(n, null), settle: (id: string) => settle(id), send, stands, look, recheck, leave, signedIn };
}
