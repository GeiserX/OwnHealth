import type { ProfileSummary } from '../api/types.ts';

export function canImport(profile?: Pick<ProfileSummary, 'role' | 'break_glass'> | null) {
	return !!profile && !profile.break_glass && ['owner', 'guardian', 'caregiver'].includes(profile.role);
}
