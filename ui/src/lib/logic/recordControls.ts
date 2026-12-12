import type { ProfileSummary, RecordOut } from '../api/types.ts';
import { manageable } from './inbox.ts';

export function canImport(profile?: Pick<ProfileSummary, 'role' | 'break_glass'> | null) {
	return !!profile && !profile.break_glass && ['owner', 'guardian', 'caregiver'].includes(profile.role);
}

export function destinations<T extends {id: string; can_manage: boolean}>(profiles: T[], current?: string) {
	const choices = manageable(profiles);
	const allows = (id: string) => choices.some(p => p.id === id);
	return { choices, allows, initial: current && allows(current) ? current : choices.length === 1 ? choices[0].id : '' };
}

export function actionName(verb: string, title: string, day?: string | null) {
	return [verb, title, day].filter(Boolean).join(' · ');
}

export function recordName(verb: string, row: Pick<RecordOut, 'title' | 'recorded_at' | 'detail'>, title = row.title) {
	const d = row.detail;
	const day = [d.started, d.onset, d.occurred, d.performed, d.period_start, row.recorded_at].find(v => typeof v === 'string' && v);
	return actionName(verb, title, typeof day === 'string' ? day.slice(0,10) : '');
}

export function searchScope(full: boolean) {
	return { label: full ? 'i2_docs_q' : 'i2_docs_q_name', description: full ? undefined : 'document-search-limits' };
}
