// The family grant matrix cell for one member and one profile.
type Grant = { user_id: string; profile: string; role: string };
type Member = { user_id: string; own_profile?: string | null };

/**
 * A grant the caller can see gives its role. A member always owns the profile they claimed, even when
 * the caller may not list that grant. Otherwise: '' when the caller manages the profile (so no grant
 * exists), '?' when the caller cannot see that profile's grants.
 */
export function roleCell(grants: Grant[], m: Member, slug: string, callerManages: boolean): string {
	const g = grants.find((x) => x.user_id === m.user_id && x.profile === slug);
	if (g) return g.role;
	if (m.own_profile === slug) return 'owner';
	return callerManages ? '' : '?';
}

/**
 * Whether a grant may upload files to the profile: the roles the server's `access::can(role, "import")`
 * allows (core/src/access.rs). Importing is decided by role, not by read scopes, and it is wider than
 * managing the profile: a caregiver imports, while connections and inboxes stay with `can_manage`.
 */
export const canImport = (p: { role: string }): boolean => ['owner', 'guardian', 'caregiver'].includes(p.role);
