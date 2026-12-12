import type { ProfileSummary } from '../api/types.ts';

export function canImport(profile?: Pick<ProfileSummary, 'can_import'> | null) {
	return profile?.can_import === true;
}
