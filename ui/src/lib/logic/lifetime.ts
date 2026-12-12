import type { Me, ProfileSummary } from '../api/types';

/** Storage and request boundaries use IDs. A slug is only a URL segment. */
export const sessionKey = (me: Me | null) => me ? JSON.stringify([me.household.id, me.user.id]) : '';
export const selectionKey = (me: Me) => 'oh.profile.' + sessionKey(me);

export function profileKey(me: Me | null, p: ProfileSummary | null, item?: string) {
	return JSON.stringify([sessionKey(me), p?.id, p?.role, p?.can_manage, p?.break_glass,
		p?.is_minor, p?.genome_sensitive_ui, p && [...p.scopes].sort(), item]);
}

export function initialProfile(me: Me, savedId: string | null) {
	return me.profiles.find(p => p.id === savedId) ?? me.profiles.find(p => p.is_self) ?? me.profiles[0] ?? null;
}

export function watchActive(refresh: () => void) {
	const timer = setInterval(refresh, 60_000);
	window.addEventListener('focus', refresh);
	return () => {
		clearInterval(timer);
		window.removeEventListener('focus', refresh);
	};
}
