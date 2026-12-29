// What each accept of several rows did, until the person closes it. It is held in the memory of the page only, and it
// belongs to one person and one profile. Free of runes, so tests/accept_results.test.ts runs it under node;
// state/accept_results.svelte.ts connects it to the app.
import type { Me } from '../api/types.ts';
import type { RowOutcome } from './decision_groups.ts';
import { mayReview, type Who } from './draft.ts';

/** `unit`: rows with a confirmed unit. `picked`: the rows that a person selected. `ready`: the rows that pass every check. `dated`: the rows that are accepted on the day a person picked for the report. */
export type AcceptKind = 'unit' | 'picked' | 'ready' | 'dated';
export interface AcceptRun {
	id: number;
	who: Who;
	kind: AcceptKind;
	/** The name of the report. */
	report: string;
	/** The ids of its rows. */
	rows: string[];
	/** One for each row, or null while the run goes on. */
	outcomes: RowOutcome[] | null;
	/** The error of the page that cut the run off. */
	broke?: unknown;
}
export interface Slot {
	/** Newest first. */
	runs: AcceptRun[];
	/** The rows of each run that ended after its page was gone, in the order of their end. */
	late: string[][];
}

type Rights = Pick<Me, 'user' | 'profiles'>;

/** `who`: the person and the profile on screen. `me`: that person as the server told last, with the role on each profile. */
export function resultKeeper(s: Slot, who: () => Who | null, me: () => Rights | null) {
	let last = 0;
	/** The runs of this person on the profiles whose rows they decide on. */
	const of = (now: Rights | null): AcceptRun[] => s.runs.filter((r) => !!now && r.who.user === now.user.id && mayReview(now, r.who.profile));
	const mine = (): AcceptRun[] => of(me());
	const here = (): AcceptRun[] => mine().filter((r) => r.who.profile === who()?.profile);
	/** Drop what belongs to an earlier person, or to a profile whose rows this person no longer decides on. Another profile on screen only hides a result. */
	function keep(): void {
		const kept = mine();
		if (kept.length !== s.runs.length) s.runs = kept;
	}
	return {
		keep,
		drop(): void {
			s.runs = [];
		},
		/** A run begins. Gives its number, or null when nobody is signed in or no profile is on screen. */
		begin(kind: AcceptKind, report: string, rows: string[]): number | null {
			const w = who();
			if (!w?.profile) return null;
			s.runs = [{ id: ++last, who: w, kind, report, rows, outcomes: null }, ...s.runs];
			return last;
		},
		/** The run ended. `left`: its page is gone. `broke`: the error that cut it off. A run that was dropped meanwhile leaves nothing. */
		end(id: number, outcomes: RowOutcome[], left: boolean, broke?: unknown): void {
			keep();
			const run = s.runs.find((r) => r.id === id);
			if (!run) return;
			s.runs = s.runs.map((r) => (r === run ? { ...r, outcomes, broke } : r));
			if (left) s.late = [...s.late, run.rows];
		},
		close(id: number): void {
			s.runs = s.runs.filter((r) => r.id !== id);
		},
		/** The results that the page may show now: never one of another person or profile. */
		get shown(): (AcceptRun & { outcomes: RowOutcome[] })[] {
			return here().flatMap((r) => (r.outcomes ? [{ ...r, outcomes: r.outcomes }] : []));
		},
		/** The rows of the runs that go on, also of one that an earlier page began: no accept takes them. */
		get sending(): string[] {
			return here().flatMap((r) => (r.outcomes ? [] : r.rows));
		},
		/** A run goes on, or a result is not closed: a sign-in goes on in this page. */
		get waiting(): boolean {
			return mine().length > 0;
		},
		get late(): string[][] {
			return s.late;
		},
		/** After a sign-in: whether something is kept for this person. What belongs to somebody else, or to a profile whose rows they no longer decide on, is dropped, as with a draft. */
		signedIn(now: Rights): boolean {
			s.runs = of(now);
			return s.runs.length > 0;
		}
	};
}
