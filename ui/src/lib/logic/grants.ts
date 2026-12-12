// The family grant matrix cell for one member and one profile.
type Grant = { user_id: string; profile: string; role: string; active?:boolean; expires_at?:string|null };
type Member = { user_id: string; own_profile?: string | null };

/**
 * A grant the caller can see gives its role. A member always owns the profile they claimed, even when
 * the caller may not list that grant. Otherwise: '' when the caller manages the profile (so no grant
 * exists), '?' when the caller cannot see that profile's grants.
 */
export function roleCell(grants: Grant[], m: Member, slug: string, callerManages: boolean, now = Date.now()): string {
	const g = grants.find((x) => x.user_id === m.user_id && x.profile === slug);
	if (g) return activeGrant(g, now) ? g.role : 'expired';
	if (m.own_profile === slug) return 'owner';
	return callerManages ? '' : '?';
}

import { appointmentTime, localTime } from './calendar.ts';
import { canImport } from './importAccess.ts';

export const localExpiry = localTime;
export const grantExpiry = (original: string | null, input: string) => appointmentTime(input, original);
export const roleCategories = <T>(current: T[], defaults: T[]) => current.filter(scope => defaults.includes(scope));
export const lockChoices = <T>(allowed: T[], stored: T[]) => [...new Set([...allowed, ...stored])];
export const defaultPerson = (chosen: string[], preferred: string) => chosen.length === 1 ? chosen[0] : chosen.includes(preferred) ? preferred : '';
export const importable = <T extends {can_import?: boolean}>(profiles: T[]) => profiles.filter(canImport);

// Profile scopes include temporary emergency access. A personal token can only use the ordinary grant.
export function tokenScopes<T>(requested: T[], ordinary: T[] | undefined): T[] {
	return requested.filter(scope => ordinary?.includes(scope));
}

export function activeGrant(grant: {active?:boolean;expires_at?:string|null}, now = Date.now()) {
	return grant.active !== false && (!grant.expires_at || Date.parse(grant.expires_at) > now);
}
