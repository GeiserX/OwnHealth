// The interrupted decisions on review rows (logic/draft.ts), held in memory only.
import { acceptReview, getMe, getReviewItem } from '#lib/api/core';
import { draftKeeper, isDraft, keptFor, runs, type Held, type Who } from '#lib/logic/draft';
import { app, currentProfile } from './app.svelte';

const who = (): Who | null => (app.me ? { user: app.me.user.id, profile: currentProfile()?.id ?? null } : null);

class Slot {
	held = $state.raw<Held[]>([]);
}
const slot = new Slot();

export const drafts = {
	...draftKeeper(slot, { who, rights: () => app.me, accept: acceptReview, me: getMe, item: getReviewItem, otherUser: () => location.reload() }),
	/** What the page may show: never a draft of another user or profile, or of rows they no longer decide on, also before `keep` dropped it. */
	get shown(): Held[] {
		return keptFor(slot.held, who(), app.me);
	},
	/** A decision is not settled: a sign-in goes on in this page. */
	get waiting(): boolean {
		return this.shown.some(isDraft);
	},
	/** A request or a look runs: no row is decided before its answer. */
	get busy(): boolean {
		return this.shown.some(runs);
	}
};
