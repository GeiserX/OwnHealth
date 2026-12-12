import { reviewed } from './reviewed.ts';
import type { Household, Role, Scope } from '../api/types';

/** Capture the target and all JSON values before dispatch ends. The returned function can
 * safely run again after a password or passkey challenge. */
export function action<T extends object, R>(
	profile: string, target: string, fields: T,
	write: (fields: T, profile: string, target: string) => Promise<R>
) {
	const snapshot = reviewed({ profile, target, fields });
	return () => write(snapshot.fields, snapshot.profile, snapshot.target);
}

type Grant = Household['grants'][number];

/** A role edit cannot renew access or add categories. Narrow on a downgrade. */
export function changeRole(g: Grant, role: Role) {
	const limits: Partial<Record<Role, Scope[]>> = {
		viewer: ['read:summary'],
		caregiver: ['read:summary', 'read:labs', 'read:vitals', 'read:records', 'write:propose']
	};
	const allowed = limits[role];
	const categories = g.categories.filter(c => !allowed || allowed.includes(c));
	return { user_id: g.user_id, profile: g.profile, role, categories, expires_at: g.expires_at, expected_granted_at: g.granted_at };
}

export function identity(p: Household['profiles'][number] & { deceased?: boolean }) {
	return {
		display_name: p.display_name, birth_date: p.birth_date ?? null, sex_at_birth: p.sex_at_birth ?? null,
		country: p.country ?? null, deceased: !!p.deceased
	};
}

/** Rebase only the fields the person edited. Require a fresh Save, including on conflicts. */
export function reapply<T extends object>(original: T, submitted: T, current: T): T {
	const next = { ...current };
	for (const k of Object.keys(original) as (keyof T)[]) {
		if (original[k] !== submitted[k]) next[k] = submitted[k];
	}
	return next;
}
