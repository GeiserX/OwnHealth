const browser = typeof window !== 'undefined';
import type { Me, ProfileSummary } from '#lib/api/types';
import { featureOn, type Feature } from '#lib/logic/features';
import { saved } from '#lib/storage';

/** App-wide state: who is logged in, which profile is on screen. */
export const app = $state<{
	me: Me | null;
	profile: string | null; // slug of the profile on screen
	loading: boolean;
	error: string | null;
	unauthenticated: boolean;
}>({ me: null, profile: browser ? saved.getItem('oh.profile') : null, loading: true, error: null, unauthenticated: false });

let signIns = 0;
/** A sign-in was completed, or a sign-out begins: a 401 to a request from before it says nothing about the session now. */
export function newSession(): void {
	signIns++;
}
/** Call it before a request, and what it gives when the answer is a 401: the sign-in screen shows. */
export function sessionGuard(): () => void {
	const at = signIns;
	return () => {
		if (at === signIns) app.unauthenticated = true;
	};
}

/** Call it when something begins, and what it gives says whether the sign-in of that moment still goes on. */
export function sameSession(): () => boolean {
	const at = signIns;
	return () => at === signIns && !app.unauthenticated;
}

export function setProfile(slug: string): void {
	app.profile = slug;
	if (browser) saved.setItem('oh.profile', slug);
}

export function currentProfile(): ProfileSummary | null {
	const list = app.me?.profiles ?? [];
	return list.find((p) => p.slug === app.profile) ?? list.find((p) => p.is_self) ?? list[0] ?? null;
}

// Avatar colours from the mockup, in household order.
export const AVATAR_COLORS = ['#6ea8fe', '#3fb68b', '#e0a84a', '#c39bd3', '#ef6b73', '#8fd3b8'];

/** Whether this install has an optional feature on (`GET /api/me` features): read before a form shows. */
export function isOn(f: Feature): boolean {
	return featureOn(app.me?.features, f);
}
