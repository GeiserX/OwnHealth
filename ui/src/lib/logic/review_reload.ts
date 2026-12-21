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
