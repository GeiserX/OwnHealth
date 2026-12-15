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
		// every attribute two files may differ in shows, so two choices never read the same
		const text = typeof v.text === 'string' && v.text ? v.text : null;
		const kind = typeof v.kind === 'string' && v.kind ? v.kind : null;
		const parts = [text && kind && text.toLowerCase() !== kind.toLowerCase() ? `${text} (${kind})` : (text ?? kind ?? '')];
		// two files can give the same text with different codes: the code tells them apart
		const code = typeof v.code === 'string' && v.code ? v.code : null;
		const system = typeof v.code_system === 'string' && v.code_system ? v.code_system : null;
		if (code || system) parts.push([system, code].filter(Boolean).join(' '));
		if (v.onset_age !== undefined && v.onset_age !== null) {
			const age = word('i2_fs_age', { n: Number(v.onset_age) });
			parts.push(v.onset_approx ? `~${age}` : age);
		}
		if (v.contributed_to_death === true) parts.push(word('i2_fs_contributed'));
		if (v.contributed_to_death === false) parts.push(word('i2_fs_not_contributed'));
		if (typeof v.source_note === 'string' && v.source_note) parts.push(`“${v.source_note}”`);
		return parts.join(' · ');
	}
	return JSON.stringify(value) ?? '';
}

/** Every field starts on the file's value, the server's default for an approval. */
export const defaultChoices = (p: FamilyPreview | null): Record<string, FieldChoice> =>
	Object.fromEntries((p?.fields ?? []).map((f) => [f.field, 'take' as FieldChoice]));

/** A conflict starts on the value the relative shows now. */
export const defaultConflictChoices = (p: FamilyPreview | null): Record<string, FieldChoice> =>
	Object.fromEntries((p?.conflicts ?? []).map((c) => [c.field, 'keep' as FieldChoice]));

/** The choices after a preview reloads: the reviewer's own when the preview is the same decision
 * (the same target and digest), else the defaults of the new one. A queue reload after another row's
 * action never resets a choice the reviewer made. */
export function choicesAfterReload(
	before: FamilyPreview | null,
	next: FamilyPreview,
	choices: Record<string, FieldChoice>,
	conflict: boolean
): Record<string, FieldChoice> {
	const same = !!before && !!next.digest && before.digest === next.digest && before.ancestor_id === next.ancestor_id;
	if (same) return choices;
	return conflict ? defaultConflictChoices(next) : defaultChoices(next);
}

/** The approval of a link or change item: the choices, the digest the reviewer saw and the target. */
export function acceptEdits(p: FamilyPreview, choices: Record<string, FieldChoice>): Record<string, unknown> {
	const edits: Record<string, unknown> = { choices };
	if (p.digest) edits.digest_seen = p.digest;
	if (p.ancestor_id) edits.ancestor_id = p.ancestor_id;
	return edits;
}

/** The approval of an adopt item: the digest of the preview the reviewer saw and its target. An
 * adoption writes no field choice; the digest names the relative, the stream's binding and the
 * profile's link, so a change meanwhile sends the item back. Nothing without a digest. */
export function adoptEdits(p: FamilyPreview | null): Record<string, unknown> | null {
	return p?.digest && p.ancestor_id ? { digest_seen: p.digest, ancestor_id: p.ancestor_id } : null;
}

/** Whether the reviewer picks the target: several candidates, or a sole one when the item has no
 * suggestion the reviewer can see, so a valid target is never stranded behind a missing picker. */
export function showsTargetPicker(p: FamilyPreview | null): boolean {
	const n = p?.candidates?.length ?? 0;
	return n > 1 || (n === 1 && !p?.ancestor_id);
}

/** What the reviewer reads before approving, in order: the warning that the approval brings back a
 * relative the profile unlinked comes first and whatever the fields are, then the warning that the
 * approval hides the relative from readers without sensitive access, then the note that the approval
 * restores a relative nobody holds (its details show after), or that no field changes. */
export function previewNotices(p: FamilyPreview | null): string[] {
	if (!p || p.unavailable || !p.ancestor_id) return [];
	const out: string[] = [];
	if (p.relinks) out.push('i2_fs_relinks');
	if (p.restricts_access) out.push('i2_fs_restricts');
	if ((p.dropped_edges ?? []).length) out.push('i2_fs_drops_links');
	if (p.restores) out.push('i2_fs_restores');
	else if (!(p.fields ?? []).length) out.push('i2_fs_no_fields');
	return out;
}

/** An approval whose state changed meanwhile comes back with 409: the item stays, so its preview is
 * requested again on the same row before the error goes up to the page. */
export function reloadOnStale(fn: () => Promise<unknown>, reload: () => unknown): () => Promise<unknown> {
	return async () => {
		try {
			return await fn();
		} catch (e) {
			if ((e as { status?: number } | null)?.status === 409) reload();
			throw e;
		}
	};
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

/** Format a visible dropped adoption edge using relative names and a translated relationship label
 * rather than raw UUIDs or database relationship codes. */
export function droppedEdgeLabel(
	edge: NonNullable<FamilyPreview['dropped_edges']>[number],
	word: Word
): string {
	const from = edge.from_name?.trim() || word('i2_fs_edge_unnamed');
	const to = edge.to_member_id === null ? word('i2_fs_edge_self') : (edge.to_name?.trim() || word('i2_fs_edge_unnamed'));
	const rel = edge.relationship === 'parent_of' ? word('i2_fs_edge_parent_of') : word('i2_fs_edge_other');
	return `${from} · ${rel} ${to}`;
}

/** Label for a conflict value's source document: its filename, or a translated unnamed-file label. */
export function conflictSourceLabel(
	sources: { filename: string | null }[] | undefined,
	word: Word
): string {
	return (sources ?? []).map((s) => s.filename?.trim() || word('i2_fs_unnamed_file')).join(', ');
}
