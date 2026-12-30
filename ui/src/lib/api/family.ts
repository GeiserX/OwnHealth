// Family history and the pedigree (v0.3 Insight): server/crates/ownhealth-api/src/routes/family_history.rs.
import { ApiError, apiFetch, del, get, p, post, put } from './core';
import { bodyJson } from '#lib/logic/leaving';
import { sessionGuard } from '#lib/state/app.svelte';
import type { Uuid } from './types';
import type { Localized, Suffixed } from '../i18n/langs';

export type Sex = 'female' | 'male' | 'unknown';

export interface FamilyCondition {
	kind: string;
	text?: string | null;
	code_system?: string | null;
	code?: string | null;
	onset_age?: number | null;
	onset_approx?: boolean;
}

export interface FamilyMember {
	id: Uuid;
	shared_revision: Uuid | null;
	relationship: string;
	display_name: string | null;
	/** The name to show: the one recorded, else the linked profile's when the caller can read it. */
	name: string | null;
	sex_at_birth: Sex | null;
	born_year: number | null;
	/** YYYY, YYYY-MM or YYYY-MM-DD, as stored (an imported file may give a full date). */
	born_date?: string | null;
	deceased: boolean;
	death_age: number | null;
	death_date?: string | null;
	conditions: FamilyCondition[];
	sensitivity: string[];
	linked: boolean;
	linked_profile: { slug: string; display_name: string } | null;
	/** Linked to a profile the caller cannot read: no name, years or conditions. */
	masked: boolean;
	/** A shared correction source can be unavailable on this profile. */
	src: string | null;
}

export interface FamilyCatalog {
	version: string;
	relationships: ({ code: string; generation: number; side: string; sex: Sex | null } & Localized)[];
	conditions: ({ kind: string; group: string } & Localized & Suffixed<'short'>)[];
}

export type PedigreeCondition = {
	kind: string;
	text: string | null;
	group: string | null;
	onset_age: number | null;
	onset_approx: boolean;
} & Localized<string | null> &
	Suffixed<'short', string | null>;

export interface PedigreeNode {
	id: Uuid;
	relationship: string;
	label: Localized;
	generation: number;
	side: string;
	degree: number;
	slot: number;
	union: string | null;
	child_of: string | null;
	sex_at_birth: Sex | null;
	name: string | null;
	age: number | null;
	deceased: boolean;
	death_age: number | null;
	conditions: PedigreeCondition[];
	linked: boolean;
	masked: boolean;
	/** A shared correction source can be unavailable on this profile. */
	src: string | null;
}

export interface Pedigree {
	profile: {
		slug: string;
		name: string;
		sex_at_birth: Sex | null;
		age: number | null;
		deceased: boolean;
		slot: number;
		union: string;
		child_of: string;
	};
	as_of: string;
	rules: string;
	nodes: PedigreeNode[];
	/** ownhealth.family/v1: the guideline patterns these same relatives show, worded in es and en. */
	patterns: FamilyPatterns;
}

export interface FamilyPattern {
	rule: string;
	status: 'present' | 'not_assessed';
	reason_code?: string;
	basis: 'guideline' | 'pack_default';
	source: string;
	cite: string;
	/** The relatives (node ids) the pattern rests on, in drawing order. */
	members: Uuid[];
	rel: string[];
	kinds: string[];
	/** The conditions that fire the pattern (present patterns), by relative, kind and onset age: `kinds` joins them all. */
	hits?: { member: Uuid; kind: string; onset_age: number | null }[];
	src: string[];
	title: Localized;
	why: Localized;
	reason?: Localized;
}

export interface FamilyPatterns {
	schema: 'ownhealth.family/v1';
	profile: string;
	as_of: string;
	rules: string;
	items: FamilyPattern[];
	/** Cross-profile hints (data/family/hints.yaml), present only when one fires. */
	hints?: FamilyHint[];
	family_hash: string;
}

/** A relative who shares their results with this profile meets a cited test. No name, value or src. */
export interface FamilyHint {
	rule: string;
	category: ShareCategory;
	/** The RoleCode of this profile's relative row linked to the person who shared. */
	rel: string;
	analyte?: string;
	gene?: string;
	/** The gene is withheld from this caller: the hint reads as a shared genetic finding. */
	withheld?: boolean;
	basis: 'guideline' | 'pack_default';
	source: string;
	cite: string;
	title: Localized;
	why: Localized;
}

export type ShareCategory = 'labs' | 'cascade';

/** GET /profiles/{p}/family-shares: what this profile lets feed hints in each other profile. */
export interface FamilyShares {
	profile: string;
	/** A minor's results never feed hints. */
	minor: boolean;
	categories: ShareCategory[];
	items: {
		/** The slug, or the id of a masked profile. */
		profile: string;
		/** Null when masked: the caller cannot read that profile. */
		display_name: string | null;
		masked: boolean;
		minor: boolean | null;
		/** The caller reads that profile's family history; without it the degree is unknown, not absent. */
		history: boolean;
		/** The blood degree of that profile's relative row linked to this one, or null. */
		degree: number | null;
		categories: ShareCategory[];
		granted_at: string | null;
	}[];
}

/** A new version: the whole relative. `linked_profile` absent keeps the link, null removes it. */
export interface MemberIn {
	relationship: string;
	/** The revision shown by the form, required when editing a shared relative. */
	shared_revision?: Uuid;
	display_name?: string | null;
	sex_at_birth?: Sex | null;
	born_year?: number | null;
	deceased?: boolean;
	death_age?: number | null;
	conditions?: FamilyCondition[];
	/** Sent back unchanged on an edit, so a new version keeps the row's sensitivity. */
	sensitivity?: string[];
	linked_profile?: string | null;
}

export const listFamily = (profile: string) => get<{ items: FamilyMember[]; catalog: FamilyCatalog }>(`${p(profile)}/family`);
export const getPedigree = (profile: string) => get<Pedigree>(`${p(profile)}/pedigree`);
export const addFamilyMember = (profile: string, body: MemberIn) => post<FamilyMember>(`${p(profile)}/family`, body);
export const updateFamilyMember = (profile: string, id: Uuid, body: MemberIn) => put<FamilyMember>(`${p(profile)}/family/${id}`, body);
export const removeFamilyMember = (profile: string, id: Uuid) => del<{ id: Uuid; status: 'retracted' }>(`${p(profile)}/family/${id}`);
export const listFamilyShares = (profile: string) => get<FamilyShares>(`${p(profile)}/family-shares`);
/** The whole set shared with `target`; an empty set revokes. Adding a category needs step-up. */
export const putFamilyShare = (profile: string, target: string, categories: ShareCategory[]) =>
	put<{ profile: string; target: string; categories: ShareCategory[] }>(`${p(profile)}/family-shares`, { target, categories });

// GEDCOM import (slice 24): the tree file is read by the server in memory and never stored.
export interface GedcomPerson {
	/** The position in the file, which the import's `self` names. */
	i: number;
	sex: Sex;
	born_year: number | null;
	deceased: boolean;
	death_age: number | null;
	parents: number[];
	partners: number[];
	children: number[];
}
export interface GedcomPreview {
	version: string | null;
	people: GedcomPerson[];
}
export interface GedcomImported {
	proposed: Uuid[];
	already: number;
	left_out: number;
	outside: number;
}
/** A file the server refused: `reason` is a code the card words in each language, `line` a line number. */
export interface GedcomRefusal {
	refused: true;
	reason: string;
	line: number | null;
}

async function gedcomSend<T>(path: string, file: File, me?: number): Promise<T | GedcomRefusal> {
	const form = new FormData();
	if (me !== undefined) form.set('self', String(me));
	// the file goes without its name: the server never reads it, and nothing names it on the way
	form.set('file', file, 'tree.ged');
	const sessionEnded = sessionGuard();
	const res = await apiFetch(`/api${path}`, { method: 'POST', credentials: 'same-origin', headers: { Accept: 'application/json' }, body: form });
	const body = await bodyJson(res).catch(() => null);
	const d = body?.detail;
	if (res.status === 422 && d?.code === 'bad_gedcom') return { refused: true, reason: String(d.reason), line: typeof d.line === 'number' ? d.line : null };
	if (res.status === 413) return { refused: true, reason: 'too_large', line: null };
	if (!res.ok) {
		if (res.status === 401) sessionEnded();
		throw new ApiError(res.status, d?.code ?? 'http_' + res.status, d?.message ?? res.statusText, d?.allowed ?? []);
	}
	return body as T;
}

export const previewGedcom = (profile: string, file: File) => gedcomSend<GedcomPreview>(`${p(profile)}/family/gedcom/preview`, file);
export const importGedcom = (profile: string, file: File, me: number) => gedcomSend<GedcomImported>(`${p(profile)}/family/gedcom`, file, me);
