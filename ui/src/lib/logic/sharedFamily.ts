// Shared relatives from files (#305): what the review page shows for a family_link, family_change,
// family_conflict or family_adopt item, and the edits an approval sends back. The server decides;
// this only words the fields and builds the request body.
import type { FamilyPreview } from '../api/types';

export const FAMILY_KINDS = ['family_link', 'family_change', 'family_conflict', 'family_adopt'] as const;
export type FamilyKind = (typeof FAMILY_KINDS)[number];
export const isFamilyKind = (kind: string): kind is FamilyKind => (FAMILY_KINDS as readonly string[]).includes(kind);

/** A link or change item: take the file's value or keep the current one. A conflict: one of the values. */
export type FieldChoice = 'take' | 'keep' | { value: unknown };

type Word = (key: string, vars?: Record<string, string | number>) => string;

/** The field's label key: `condition:mi#2` reads as a condition. */
export function fieldKey(field: string): string {
	return 'i2_fs_f_' + (field.startsWith('condition:') ? 'condition' : field);
}

/** One value as a person reads it: a date or an age for born and death, a condition's name. */
export function fieldValue(field: string, value: unknown, word: Word): string {
	if (value === null || value === undefined || (Array.isArray(value) && value.length === 0)) return word('i2_mc_empty');
	if (typeof value === 'string' || typeof value === 'number') return String(value);
	if (Array.isArray(value)) return value.map((v) => fieldValue(field, v, word)).join(', ');
	const v = value as Record<string, unknown>;
	if (field === 'born' || field === 'death') {
		const parts: string[] = [];
		if (v.date) parts.push(String(v.date));
		if (v.age !== undefined && v.age !== null) parts.push(word('i2_fs_age', { n: Number(v.age) }));
		return parts.join(' · ') || word('i2_mc_empty');
	}
	if (field.startsWith('condition:')) {
		const name = String(v.text ?? v.kind ?? '');
		return v.onset_age !== undefined && v.onset_age !== null ? `${name} · ${word('i2_fs_age', { n: Number(v.onset_age) })}` : name;
	}
	return JSON.stringify(value) ?? '';
}

/** Every field starts on the file's value, the server's default for an approval. */
export const defaultChoices = (p: FamilyPreview | null): Record<string, FieldChoice> =>
	Object.fromEntries((p?.fields ?? []).map((f) => [f.field, 'take' as FieldChoice]));

/** A conflict starts on the value the relative shows now. */
export const defaultConflictChoices = (p: FamilyPreview | null): Record<string, FieldChoice> =>
	Object.fromEntries((p?.conflicts ?? []).map((c) => [c.field, 'keep' as FieldChoice]));

/** The approval of a link or change item: the choices, the digest the reviewer saw and the target. */
export function acceptEdits(p: FamilyPreview, choices: Record<string, FieldChoice>): Record<string, unknown> {
	const edits: Record<string, unknown> = { choices };
	if (p.digest) edits.digest_seen = p.digest;
	if (p.ancestor_id) edits.ancestor_id = p.ancestor_id;
	return edits;
}

/** Keep the file's relative on this profile only: the stream stays local from now on. The digest
 * names the binding the reviewer saw, so a binding changed meanwhile sends the item back. */
export function keepLocalEdits(p: FamilyPreview | null): Record<string, unknown> | null {
	return p?.keep_digest ? { keep_local: true, digest_seen: p.keep_digest } : null;
}

/** The approval of a conflict: the choices and the digest of the values the reviewer saw. */
export function conflictEdits(p: FamilyPreview, choices: Record<string, FieldChoice>): Record<string, unknown> | null {
	return p.digest ? { choices, digest_seen: p.digest } : null;
}

/** The preview an approval may act on: none while a newer preview loads, and none when the preview
 * is for another target than the one selected (`selected` undefined means the item's suggestion). */
export function approvable(p: FamilyPreview | null, selected: string | undefined, pending: boolean): FamilyPreview | null {
	if (pending || !p || p.unavailable) return null;
	if (selected !== undefined && p.ancestor_id !== selected) return null;
	return p;
}

/** Previews arrive out of order: only the newest request may set what the page shows. */
export function latestOnly() {
	let seq = 0;
	return {
		/** A new request; the returned check says whether it is still the newest. */
		start(): () => boolean {
			const mine = ++seq;
			return () => mine === seq;
		}
	};
}

/** The line a family item shows in the list: the relative's name from the file, or the item kind. */
export function familyTitle(kind: FamilyKind, payload: Record<string, unknown>, preview: FamilyPreview | null, word: Word): string {
	const member = payload.member as { display_name?: string | null } | undefined;
	const name = member?.display_name || preview?.display_name;
	return name ? `${word('i2_kind_' + kind)} · ${name}` : word('i2_kind_' + kind);
}
