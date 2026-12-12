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
	logout: 'pending' | 'failed' | null;
}>({ me: null, profile: browser ? saved.getItem('oh.profile') : null, loading: true, error: null, logout: null, unauthenticated: false });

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
