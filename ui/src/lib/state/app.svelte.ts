import type { Me, ProfileSummary } from '#lib/api/types';
import { featureOn, type Feature } from '#lib/logic/features';
import { saved } from '#lib/storage';
import { initialProfile, profileKey, selectionKey, sessionKey } from '#lib/logic/lifetime';
import { latestRunner, type LoadState } from '#lib/logic/loader';
import { sourcePanel } from '#lib/components/pages1/source.svelte';

/** App-wide state: who is logged in, which profile is on screen. */
export const app = $state<{
	me: Me | null;
	profileId: string | null;
	loading: boolean;
	error: string | null;
	unauthenticated: boolean;
}>({ me: null, profileId: null, loading: true, error: null, unauthenticated: false });

export function setProfile(slug: string): boolean {
	const me = app.me;
	const next = me?.profiles.find(p => p.slug === slug);
	if (!me || !next) return false;
	if (next.id !== app.profileId) sourcePanel.src = null;
	app.profileId = next.id;
	saved.setItem(selectionKey(me), next.id);
	return true;
}

export function currentProfile(): ProfileSummary | null {
	return app.me?.profiles.find(p => p.id === app.profileId) ?? null;
}

export const patientKey = (item?: string) => profileKey(app.me, currentProfile(), item);

const snapshot: LoadState<Me> = { data: null, error: null, loading: false };
const run = latestRunner(snapshot);
let generation = 0;
let epoch = 0;
export const sessionEpoch = () => epoch;
export function clearSession() {
	epoch++;
	generation++;
	run.reset();
	if (app.me) saved.removeItem(selectionKey(app.me));
	saved.removeItem('oh.profile');
	sourcePanel.src = null;
	app.profileId = null;
	app.me = null;
	app.error = null;
}

/** Only the newest /me can commit. Retain a live selection by ID, even if its slug changes. */
export async function refreshSession(fetchMe: () => Promise<Me>, permissionsChanged = false) {
	const turn = ++generation;
	const previous = sessionKey(app.me);
	await run(fetchMe, previous);
	if (turn !== generation) return null;
	if (!snapshot.data) {
		if (permissionsChanged) {
			// Never leave stale permissions or a document preview usable after a committed change.
			app.me = null;
			app.error = snapshot.error?.message || 'GET /me';
			sourcePanel.src = null;
		}
		throw snapshot.error;
	}
	const me = snapshot.data;
	if (previous && previous !== sessionKey(me)) epoch++;
	const before = patientKey();
	const next = previous === sessionKey(me)
		? me.profiles.find(p => p.id === app.profileId)
		: initialProfile(me, saved.getItem(selectionKey(me)));
	app.me = me;
	app.profileId = next?.id ?? null;
	if (patientKey() !== before || permissionsChanged) sourcePanel.src = null;
	if (next) saved.setItem(selectionKey(me), next.id);
	else saved.removeItem(selectionKey(me));
	app.unauthenticated = false;
	app.error = null;
	return me;
}

// The total is session data even when the page that triggered a reload is gone.
export async function refreshReviewTotal(fetchMe: () => Promise<Me>) {
	const started = epoch;
	try {
		const me = await fetchMe();
		if (started === epoch && app.me && sessionKey(app.me) === sessionKey(me)) app.me.review_open = me.review_open;
	} catch {
		// Keep the last count when the service is temporarily unavailable.
	}
}

// Avatar colours from the mockup, in household order.
export const AVATAR_COLORS = ['#6ea8fe', '#3fb68b', '#e0a84a', '#c39bd3', '#ef6b73', '#8fd3b8'];

/** Whether this install has an optional feature on (`GET /api/me` features): read before a form shows. */
export function isOn(f: Feature): boolean {
	return featureOn(app.me?.features, f);
}
