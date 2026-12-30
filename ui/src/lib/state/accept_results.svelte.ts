// The results of the accepts of several review rows (logic/accept_results.ts), held in memory only.
import { resultKeeper, type AcceptRun } from '#lib/logic/accept_results';
import { app, currentProfile } from './app.svelte';

class Slot {
	runs = $state.raw<AcceptRun[]>([]);
	late = $state.raw<string[][]>([]);
}

export const acceptResults = resultKeeper(
	new Slot(),
	() => (app.me ? { user: app.me.user.id, profile: currentProfile()?.id ?? null } : null),
	() => app.me
);
