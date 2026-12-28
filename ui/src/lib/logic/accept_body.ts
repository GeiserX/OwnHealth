// The body of an accept on a review item. Pure, so tests/accept_body.test.ts runs it under node.
import type { ReviewItem } from '../api/types.ts';

/** The item of an accept, as the page showed it. */
export type Shown = Pick<ReviewItem, 'id' | 'kind' | 'seen'>;

/** The kinds whose accept stores results from the card. The same list as `token` in routes/review_seen.rs. */
const RESULT_KINDS: string[] = ['candidate_row', 'amended_report', 'agent_proposal'];

/**
 * An item of these kinds always sends `seen`, the token of the card on screen, and null when the page has none: the
 * server then refuses the accept, while a field left out would have it compare nothing. An item of another kind sends no `seen`.
 * `alone`: take the row only while no other open row of its report is for the same test and time.
 */
export function acceptBody(item: Pick<Shown, 'kind' | 'seen'>, edits?: Record<string, unknown>, saw?: string, day?: string | null, alone?: true): Record<string, unknown> {
	const body: Record<string, unknown> = { edits: edits ?? null, kind: saw, day, alone };
	if (RESULT_KINDS.includes(item.kind)) body.seen = item.seen ?? null;
	return body;
}
