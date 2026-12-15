// Links into the review page from elsewhere (an agent's item link, a citation's crop link).

/** What the page knows about the item a link names. */
export type LinkedLookup<T> = { linked: T | null; linkGone: boolean; linkError: unknown };

/**
 * The answer for a linked item: an open item, one that is settled or not available, or a failed lookup.
 * The server answers 404 (and 403) for an item that is gone or not yours, and 400 for an id that is not
 * one; any other failure (a 500, no network) is a lookup to retry, never "no longer open".
 */
export async function lookupLinked<T extends { status: string }>(id: string | null, get: (id: string) => Promise<T>): Promise<LinkedLookup<T>> {
	if (!id) return { linked: null, linkGone: false, linkError: null };
	let item: T | null;
	try {
		item = await get(id);
	} catch (e) {
		const status = (e as { status?: unknown } | null)?.status;
		if (status === 404 || status === 403 || status === 400) item = null;
		else return { linked: null, linkGone: false, linkError: e };
	}
	const open = item?.status === 'open' ? item : null;
	return { linked: open, linkGone: !open, linkError: null };
}

/**
 * Bring the linked row into view and give it focus. An import row is a plain div, so a row without a
 * tabindex gets -1 first: a browser does not focus a div without one.
 */
export function revealRow(doc: Document, id: string): HTMLElement | null {
	const row = doc.querySelector<HTMLElement>(`[data-row="${doc.defaultView!.CSS.escape(id)}"]`);
	if (!row) return null;
	row.scrollIntoView({ block: 'center' });
	if (!row.hasAttribute('tabindex')) row.tabIndex = -1;
	row.focus({ preventScroll: true });
	return row;
}

/** The page a document opens on: the one its link names, else the cited page, else the first. */
export function openingPage(pageParam: string | null, cited: { page: number } | null): number {
	return Number(pageParam) || cited?.page || 1;
}
