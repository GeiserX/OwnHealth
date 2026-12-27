/**
 * For answers that can arrive in another order than they were asked: call it for each request, and what it gives
 * when the answer is there. That is false for an answer older than one already taken.
 */
export function newestAnswer(): () => () => boolean {
	let asked = 0;
	let taken = 0;
	return () => {
		const n = ++asked;
		return () => {
			if (n < taken) return false;
			taken = n;
			return true;
		};
	};
}

/** The household total of the top bar. One order for the whole session: an answer can outlive the page that asked. */
export const reviewTotal = newestAnswer();

/**
 * After a decision on /import-review: the queue is read again, and the open document's detail is read
 * again when its count cannot come from that queue. A card document, or a detail still loading (it may
 * predate the decision), is read again at once. A document missing from the listed summaries is judged
 * only after the refresh settles, so a failed list (read as empty) or a document that left the newest
 * summaries still recounts its not-loaded rows from a fresh detail, and only while it is still open.
 */
export async function settleDecision(id: string | null, o: {
	readNow: boolean;
	refresh: () => Promise<void>;
	listed: (id: string) => boolean;
	open: () => string | null;
	reloadDoc: () => void;
}): Promise<void> {
	if (id && o.readNow) o.reloadDoc();
	await o.refresh();
	if (id && !o.readNow && o.open() === id && !o.listed(id)) o.reloadDoc();
}
