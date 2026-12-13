// Notes screen logic: which notes open first, how versions compare, and what a directive's history
// looks like. Pure functions, tested in tests/notes.test.ts.
import type { Directive, NoteSummary } from '../api/notes.ts';

export interface DiffLine {
	op: 'same' | 'added' | 'removed';
	text: string;
}

/** Above this many lines on both sides a full comparison is too slow. */
const MAX_CELLS = 4_000_000;

/** A line-by-line comparison of two versions, earlier first: the longest common run of lines stays,
 * the rest shows as removed from the earlier version or added in the later one. `null` when the
 * versions differ and are too long to compare: no line is then reported as changed. */
export function lineDiff(before: string, after: string): DiffLine[] | null {
	const a = before.split('\n');
	const b = after.split('\n');
	if (before === after) return a.map((text) => ({ op: 'same' as const, text }));
	if (a.length * b.length > MAX_CELLS) return null;
	// lcs[i][j]: the longest common subsequence of a[i..] and b[j..].
	const lcs: Uint32Array[] = Array.from({ length: a.length + 1 }, () => new Uint32Array(b.length + 1));
	for (let i = a.length - 1; i >= 0; i--) {
		for (let j = b.length - 1; j >= 0; j--) {
			lcs[i][j] = a[i] === b[j] ? lcs[i + 1][j + 1] + 1 : Math.max(lcs[i + 1][j], lcs[i][j + 1]);
		}
	}
	const out: DiffLine[] = [];
	let i = 0;
	let j = 0;
	while (i < a.length && j < b.length) {
		if (a[i] === b[j]) {
			out.push({ op: 'same', text: a[i] });
			i++;
			j++;
		} else if (lcs[i + 1][j] >= lcs[i][j + 1]) {
			out.push({ op: 'removed', text: a[i++] });
		} else {
			out.push({ op: 'added', text: b[j++] });
		}
	}
	while (i < a.length) out.push({ op: 'removed', text: a[i++] });
	while (j < b.length) out.push({ op: 'added', text: b[j++] });
	return out;
}

/** How many lines a comparison adds and removes. */
export function diffCounts(lines: DiffLine[]): { added: number; removed: number } {
	return {
		added: lines.filter((line) => line.op === 'added').length,
		removed: lines.filter((line) => line.op === 'removed').length
	};
}

/** The Notes screen: the current state and the profile narrative open first; every other current note
 * follows, newest first. Retracted notes come last, newest first, so their text can be read and
 * written again. Earlier versions appear only in a note's history. */
export function groupNotes(rows: NoteSummary[]) {
	const current = rows.filter((row) => row.status === 'current');
	const newest = (a: NoteSummary, b: NoteSummary) => b.written_at.localeCompare(a.written_at) || a.id.localeCompare(b.id);
	return {
		currentState: current.find((row) => row.kind === 'current_state') ?? null,
		narrative: current.find((row) => row.kind === 'profile_narrative') ?? null,
		others: current.filter((row) => row.kind !== 'current_state' && row.kind !== 'profile_narrative').sort(newest),
		retracted: rows.filter((row) => row.status === 'retracted').sort(newest)
	};
}

/** Directives by state, and each superseded or retracted version under history. */
export function splitDirectives(rows: Directive[]) {
	const current = rows.filter((row) => row.lifecycle === 'current');
	return {
		active: current.filter((row) => row.directive_status === 'active'),
		retired: current.filter((row) => row.directive_status === 'retired'),
		history: rows.filter((row) => row.lifecycle === 'superseded' || row.lifecycle === 'retracted')
	};
}

/** The citations a correction sends: none when the list is as it was, so the server keeps the
 * whole earlier list, even one longer than a person may send at once. */
export function changedSources(before: string[], after: string[]): string[] | undefined {
	return before.length === after.length && before.every((id, index) => id === after[index]) ? undefined : after;
}

/** The sources of a new version: the ones kept, then the ones added, without repeats or blanks. */
export function mergeSources(kept: string[], added: string[]): string[] {
	const out: string[] = [];
	for (const id of [...kept, ...added].map((id) => id.trim())) {
		if (id && !out.includes(id)) out.push(id);
	}
	return out;
}
