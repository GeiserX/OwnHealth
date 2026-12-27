// The parts of an import that gave no row and no review item, from the reasons it counted. A reason
// `skip:component_*` is a part of a panel: it had no value, or a value of a type OwnHealth cannot read.

export interface LeftOut {
	/** Every part left out. */
	n: number;
	/** Of those, the panel parts the source sent no value for. */
	noValue: number;
	/** Of those, the panel parts whose value is of a type OwnHealth cannot read. */
	unread: number;
	/** Of those, the resources left out for any other reason. */
	other: number;
}

const PART = 'skip:component_';
const NO_VALUE = [PART + 'absent', PART + 'no_value'];

/** The panel parts in `reasons`; with `all`, `n` counts every other skipped resource too. */
export function leftOut(reasons: unknown, all = false): LeftOut {
	const out = { n: 0, noValue: 0, unread: 0, other: 0 };
	if (!reasons || typeof reasons !== 'object') return out;
	for (const [reason, n] of Object.entries(reasons)) {
		if (typeof n !== 'number' || !Number.isFinite(n) || n <= 0 || !reason.startsWith(all ? 'skip:' : PART)) continue;
		out.n += n;
		if (NO_VALUE.includes(reason)) out.noValue += n;
		else if (reason.startsWith(PART)) out.unread += n;
		else out.other += n;
	}
	return out;
}

/** How many of an import's skipped entries were already here: a skip is a duplicate or a part left
 * out. The count of the reason `duplicate` is not used, as rows waiting in review can carry it too. */
export const alreadyHere = (s: { skipped: number; reasons?: Record<string, number> }): number =>
	Math.max(0, s.skipped - leftOut(s.reasons, true).n);
