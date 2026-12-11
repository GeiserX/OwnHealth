<script lang="ts">
	// The pedigree card of the Family screen (v0.3 family history): our own SVG drawing of this profile's
	// relatives (logic in #lib/logic/pedigree), a name toggle that is on by default so a screenshot or a
	// printout shows no names, and the add/edit drawer. Data: GET /profiles/{p}/pedigree and /family.
	import {
		addFamilyMember,
		getPedigree,
		listFamily,
		removeFamilyMember,
		updateFamilyMember,
		type FamilyCatalog,
		type FamilyCondition,
		type FamilyMember,
		type FieldValue,
		type MemberIn,
		type Pedigree,
		type Sex
	} from '#lib/api/family';
	import type { ProfileSummary } from '#lib/api/types';
	import ConfirmRow from '#lib/components/ConfirmRow.svelte';
	import SharedAncestor from '#lib/components/SharedAncestor.svelte';
	import { compareEdits, composeDate, dateIsReal, dateParts, editFieldKey, editValueText, factsOf, monthNames, precisionOf, rebaseEdit, splitDate, type EditClash, type EditFacts, type EditField } from '#lib/logic/sharedAncestor';
	import { intlLocale } from '#lib/i18n/langs';
	import FamilyPatterns from '#lib/components/FamilyPatterns.svelte';
	import FamilyHints from '#lib/components/FamilyHints.svelte';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { Loader, cap, errRaw, errText, tf } from '#lib/components/pages1/util.svelte';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { ApiError, del, p as profilePath, post, put } from '#lib/api/core';
	import { addEach, asksSex, canEditParentLinks, conditionLabel, detailHint, detailMissing, fromHousehold, kindNames, layout, needsDetail, parentLinksFor, patternWho, pickParentLink, reconcileParentLinks, saveMemberAndParentLink, sexOnRelChange, type Box, type ParentLinkSession, type PedigreeEdge } from '#lib/logic/pedigree';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { tick, untrack } from 'svelte';

	let { profile, profiles }: { profile: ProfileSummary; profiles: ProfileSummary[] } = $props();

	type PedigreeWithEdges = Pedigree & { edges?: PedigreeEdge[] };
	type FamilyMemberWithGen = FamilyMember & { generation?: number; degree?: number; side?: string };
	const ped = new Loader<PedigreeWithEdges>();
	const fam = new Loader<{ items: FamilyMemberWithGen[]; edges?: PedigreeEdge[]; catalog: FamilyCatalog }>();
	function load() {
		const slug = profile.slug;
		ped.run(() => getPedigree(slug), slug);
		fam.run(() => listFamily(slug), slug);
	}
	$effect(load);

	let hideNames = $state(true);
	// the pattern whose relatives the drawing shades; it clears when the pattern is gone (a new profile, an edit)
	let pattern = $state<string | null>(null);
	const patterns = $derived(ped.data && ped.data.profile.slug === profile.slug ? ped.data.patterns : null);
	const shade = $derived(new Set(patterns?.items.find((p) => p.rule === pattern)?.members ?? []));
	$effect(() => {
		if (pattern && patterns && !patterns.items.some((p) => p.rule === pattern)) pattern = null;
	});
	const lang = $derived(i18n.lang);
	const words = $derived({
		proband: t('fam_proband'),
		masked: t('fam_masked'),
		died: (a: number | null) => (a == null ? '†' : `† ${a}`),
		more: (n: number) => tf('fam_more', { n })
	});
	const drawing = $derived(ped.data && ped.data.profile.slug === profile.slug ? layout(ped.data, lang, hideNames, words) : null);
	const canWrite = $derived(['owner', 'guardian', 'caregiver'].includes(profile.role));
	const canEditEdges = $derived(canEditParentLinks(profile));
	// The server links only a profile the caller can read (read:records there).
	const readable = $derived(profiles.filter((p) => p.scopes.includes('read:records')));
	const linkable = $derived(readable.filter((p) => p.slug !== profile.slug));
	const gen = (code: string) => fam.data?.catalog.relationships.find((r) => r.code === code)?.generation ?? 0;
	// oldest generation first, as the drawing reads
	const edges = $derived(fam.data?.edges ?? []);
	const items = $derived([...(fam.data?.items ?? [])].sort((a, b) => (a.generation ?? gen(a.relationship)) - (b.generation ?? gen(b.relationship))));
	const catalog = $derived(fam.data?.catalog ?? null);
	const relLabel = (code: string) => {
		const r = catalog?.relationships.find((x) => x.code === code);
		return r ? r[lang] : code;
	};
	const kindLabel = (kind: string) => {
		const k = catalog?.conditions.find((x) => x.kind === kind);
		return k ? k[`short_${lang}`] : kind;
	};
	// The founder's household relationships are relative to the founder, so only the founder fills from them.
	const fill = $derived(
		canWrite && profile.relationship === 'self'
			? fromHousehold(readable, profile.slug, new Set(items.flatMap((i) => (i.linked_profile ? [i.linked_profile.slug] : []))))
			: []
	);

	// ---- the drawer ----
	interface Draft {
		relationship: string;
		display_name: string;
		sex_at_birth: Sex | '';
		born_year: number | null;
		deceased: boolean;
		death_age: number | null;
		linked_profile: string;
		parent_of: string;
		selectedEdgeId: string;
		memberEdges: PedigreeEdge[];
		initialMemberId: string | null;
		addingLink: boolean;
		linkSession: ParentLinkSession;
		conditions: FamilyCondition[];
		sensitivity: string[];
		// a date is kept as exact as the person knows it: a year, a month or a day
		born_month: string;
		born_day: number | null;
		born_place: string;
		death_year: number | null;
		death_month: string;
		death_day: number | null;
		death_place: string;
		notes: string;
		/** Create (or turn this relative into) a shared ancestor of the household. */
		shared: boolean;
	}
	const blankDetails = { born_month: '', born_day: null, born_place: '', death_year: null, death_month: '', death_day: null, death_place: '', notes: '', shared: false };
	let editing = $state<FamilyMember | null>(null);
	let draft = $state<Draft | null>(null);
	let busy = $state(false);
	let error = $state<{ text: string; raw: string } | null>(null);
	let confirming = $state(false);
	let staleSharedDraft = $state(false);
	const rels = $derived(catalog?.relationships ?? []);
	// a new relative starts as a father, so the sex the relationship says is filled before anyone answers
	const blank = (): Draft => ({ relationship: 'FTH', display_name: '', sex_at_birth: sexOnRelChange(rels, null, 'FTH', ''), born_year: null, deceased: false, death_age: null, linked_profile: '', parent_of: '', selectedEdgeId: '', memberEdges: [], initialMemberId: null, addingLink: false, linkSession: { edgeId: null, edgeNeedsSuccessor: false, confirmedParentOf: '', committedMemberKey: null }, conditions: [], sensitivity: [], ...blankDetails });
	// The relationship says the sex of a father, a sister or a son: the form asks it only for one that
	// does not (a sibling, a cousin), or when a stored value differs from what the relationship says.
	// what the row being edited holds, when it keeps its relationship: a stored value the relationship
	// contradicts keeps the question on screen while the person edits it
	const storedSex = (code: string): Sex | '' => (editing && editing.relationship === code ? (editing.sex_at_birth ?? '') : '');
	function setRel(d: Draft, code: string) {
		d.sex_at_birth = sexOnRelChange(rels, d.relationship, code, d.sex_at_birth);
		d.relationship = code;
	}
	const edgeTargetLabel = (e: PedigreeEdge) => {
		if (!e.to_id) return hideNames ? t('fam_proband') : profile.display_name;
		const other = items.find((x) => x.id === e.to_id);
		return other ? `${cap(relLabel(other.relationship))}${!hideNames && other.name ? ` · ${other.name}` : ''}` : e.to_id;
	};
	function openNew() {
		if (busy) return;
		editing = null;
		draft = blank();
		staleSharedDraft = false;
		error = null;
		confirming = false;
	}
	// The drawing's nodes are SVG, which focusOnOpen cannot give focus back to: we do it on close.
	let opener = $state<string | null>(null);
	function openEdit(id: string | null, fromNode = false) {
		if (busy) return;
		const m = items.find((i) => i.id === id);
		if (!m || !canWrite) return;
		opener = fromNode ? m.id : null;
		editing = m;
		staleSharedDraft = false;
		error = null;
		confirming = false;
		// linked to a profile the caller cannot read: it can only be removed
		if (m.masked) {
			draft = null;
			return;
		}
		draft = {
			relationship: m.relationship,
			display_name: m.display_name ?? '',
			sex_at_birth: m.sex_at_birth ?? '',
			born_year: m.born_year,
			deceased: m.deceased,
			death_age: m.death_age,
			linked_profile: m.linked_profile?.slug ?? '',
			...(() => {
				const mEdges = parentLinksFor(edges, m.id);
				const first = mEdges[0] ?? null;
				const parent_of = first ? (first.to_id ?? '__self__') : '';
				return {
					parent_of,
					selectedEdgeId: first?.id ?? '',
					memberEdges: mEdges,
					initialMemberId: m.id,
					addingLink: false,
					linkSession: { edgeId: first?.id ?? null, edgeNeedsSuccessor: false, confirmedParentOf: parent_of, committedMemberKey: null }
				};
			})(),
			conditions: m.conditions.map((c) => ({ ...c })),
			sensitivity: [...m.sensitivity],
			...detailsOf(m)
		};
		error = null;
		confirming = false;
	}
	function detailsOf(m: FamilyMember) {
		const b = splitDate(m.born_date, m.born_year);
		const dd = splitDate(m.death_date);
		return { born_month: b.month, born_day: b.day, born_place: m.born_place ?? '', death_year: dd.year, death_month: dd.month, death_day: dd.day, death_place: m.death_place ?? '', notes: m.notes ?? '', shared: !!m.shared };
	}
	/** What a save of a relative sends: the draft without its parent-link state. */
	type DraftData = Pick<
		Draft,
		'relationship' | 'display_name' | 'sex_at_birth' | 'born_year' | 'born_month' | 'born_day' | 'born_place' | 'deceased' | 'death_age' | 'death_year' | 'death_month' | 'death_day' | 'death_place' | 'notes' | 'conditions' | 'sensitivity'
	>;
	/** A relative as the form holds it, for comparing versions after a clash. */
	function dataOf(m: FamilyMember): DraftData {
		const x = detailsOf(m);
		return {
			relationship: m.relationship,
			display_name: m.display_name ?? '',
			sex_at_birth: m.sex_at_birth ?? '',
			born_year: m.born_year,
			born_month: x.born_month,
			born_day: x.born_day,
			born_place: x.born_place,
			deceased: m.deceased,
			death_age: m.death_age,
			death_year: x.death_year,
			death_month: x.death_month,
			death_day: x.death_day,
			death_place: x.death_place,
			notes: x.notes,
			conditions: m.conditions.map((c) => ({ ...c })),
			sensitivity: [...m.sensitivity]
		};
	}
	const draftData = (d: Draft): DraftData =>
		$state.snapshot({
			relationship: d.relationship,
			display_name: d.display_name,
			sex_at_birth: d.sex_at_birth,
			born_year: d.born_year,
			born_month: d.born_month,
			born_day: d.born_day,
			born_place: d.born_place,
			deceased: d.deceased,
			death_age: d.death_age,
			death_year: d.death_year,
			death_month: d.death_month,
			death_day: d.death_day,
			death_place: d.death_place,
			notes: d.notes,
			conditions: d.conditions,
			sensitivity: d.sensitivity
		}) as DraftData;
	/** Keep a date's parts consistent as they are typed: a cleared year clears its month and day, a cleared month its day. */
	function tidyDates(d: Draft) {
		const b = dateParts(d.born_year, d.born_month, d.born_day);
		const dd = dateParts(d.death_year, d.death_month, d.death_day);
		d.born_month = b.month;
		d.born_day = b.day;
		d.death_month = dd.month;
		d.death_day = dd.day;
	}
	/** A part of a date the person just emptied empties the parts below it: no month without a year, no day without a month. */
	function clearBelow(d: Draft, which: 'born' | 'death', part: 'year' | 'month', value: string) {
		if (value !== '') return;
		if (part === 'year') d[`${which}_month`] = '';
		d[`${which}_day`] = null;
	}
	const months = $derived(monthNames(intlLocale(lang)));
	const bornDate = (d: DraftData) => composeDate(d.born_year, d.born_month, d.born_day);
	const deathDate = (d: DraftData) => (d.deceased ? composeDate(d.death_year, d.death_month, d.death_day) : null);
	/** The draft as the facts a clash compares. */
	const draftFacts = (d: DraftData): EditFacts =>
		factsOf({
			display_name: d.display_name,
			sex_at_birth: d.sex_at_birth || null,
			born_year: d.born_year,
			born_date: bornDate(d),
			born_place: d.born_place,
			death_date: deathDate(d),
			death_age: d.deceased ? d.death_age : null,
			death_place: d.deceased ? d.death_place : '',
			notes: d.notes,
			conditions: d.conditions
		});
	// a shared relative may only be edited by its editors: everyone else reads it
	const readOnly = $derived(!!editing?.shared && !editing.can_edit_shared);
	// A save refused because someone else saved first: the fields both changed, to choose between.
	// `before` is the relative as the form opened it: the save after the clash keeps only what changed since.
	let clash = $state<{ fresh: FamilyMember; before: DraftData; clashes: EditClash[]; theirsOnly: EditField[]; keepMine: Partial<Record<EditField, boolean>> } | null>(null);
	// a new shared relative opens again once saved, so its files, links and claims can follow
	let openAfterLoad = $state<string | null>(null);
	$effect(() => {
		const id = openAfterLoad;
		if (id && fam.data?.items.some((i) => i.id === id)) {
			openAfterLoad = null;
			untrack(() => openEdit(id));
		}
	});
	function close() {
		clash = null;
		draft = null;
		staleSharedDraft = false;
		editing = null;
		error = null;
		confirming = false;
		const id = opener;
		opener = null;
		if (id) tick().then(() => svgwrap?.querySelector<SVGGElement>(`g[data-id="${id}"]`)?.focus());
	}
	async function act(fn: () => Promise<unknown>, activeDraft: Draft | null = null) {
		busy = true;
		error = null;
		try {
			await fn();
			if (!activeDraft || draft === activeDraft) close();
			load();
		} catch (e) {
			if (!activeDraft || draft === activeDraft) error = { text: errText(e), raw: errRaw(e) };
		} finally {
			busy = false;
		}
	}
	function save(e: SubmitEvent) {
		e.preventDefault();
		submit(e.currentTarget as HTMLFormElement);
	}
	function submit(form: HTMLFormElement | null) {
		const d = draft;
		if (!d || staleSharedDraft || readOnly) return;
		// "required" only rejects an empty box: a detail that only repeats the kind's name says nothing either
		const bad = d.conditions.findIndex((c) => detailMissing(c.kind, c.text, condNames(c.kind)));
		if (bad >= 0) {
			error = { text: t('fam_cond_name_only'), raw: '' };
			form?.querySelectorAll<HTMLInputElement>('.cond input.detail')[bad]?.focus();
			return;
		}
		// a day without its month, or a month without its year, is not known: it is left out
		tidyDates(d);
		if (!dateIsReal(bornDate(d)) || !dateIsReal(deathDate(d))) {
			error = { text: t('sa_day_not_real'), raw: '' };
			return;
		}
		const born = bornDate(d);
		const death = deathDate(d);
		const m = editing;
		const shared = !!m?.shared;
		const body: MemberIn = {
			relationship: d.relationship,
			display_name: d.display_name.trim() || null,
			sex_at_birth: d.sex_at_birth || null,
			born_year: d.born_year ?? null,
			born_date: born,
			born_precision: precisionOf(born),
			born_place: d.born_place.trim() || null,
			deceased: d.deceased,
			death_age: d.deceased ? (d.death_age ?? null) : null,
			death_date: death,
			death_precision: precisionOf(death),
			death_place: d.deceased ? d.death_place.trim() || null : null,
			notes: d.notes.trim() || null,
			conditions: d.conditions.map((c) => ({ ...c, text: c.text?.trim() || null, onset_age: c.onset_age ?? null })),
			sensitivity: d.sensitivity,
			// a shared relative has its own record: it never links to a profile
			...(shared ? {} : { linked_profile: d.linked_profile || null }),
			// a new shared ancestor, or this profile's own relative made shared
			...(!shared && d.shared && d.deceased ? { shared: true, linked_profile: null } : {})
		};
		const opensAfter = !m && !!body.shared;
		const slug = profile.slug;
		const wantParentOf = canEditEdges ? d.parent_of : d.linkSession.confirmedParentOf;
		const memberKey = JSON.stringify(body);
		act(
			async () => {
				const saved = await saveMemberAndParentLink(d.linkSession, m, memberKey, wantParentOf, {
					createMember: () => addFamilyMember(slug, body),
					updateMember: async (id) => {
						try {
							return await updateFamilyMember(slug, id, { ...body, shared_revision: m?.shared_revision ?? undefined });
						} catch (e) {
							if (draft === d && m?.shared_revision && e instanceof ApiError && e.code === 'stale_version') {
								// someone saved first: compare their version with this draft, field by field
								const fresh = (await listFamily(slug)).items.find((i) => i.id === id && i.shared);
								load();
								if (!fresh || draft !== d) {
									staleSharedDraft = true;
									throw new Error(t('fam_shared_stale'));
								}
								const before = dataOf(m);
								const cmp = compareEdits(draftFacts(before), draftFacts(draftData(d)), draftFacts(dataOf(fresh)));
								clash = { fresh, before, clashes: cmp.clashes, theirsOnly: cmp.theirsOnly, keepMine: Object.fromEntries(cmp.clashes.map((c) => [c.field, true])) };
								throw new Error(t('sa_clash_title'));
							}
							throw e;
						}
					},
					listEdges: async () => ((await listFamily(slug)) as { edges?: PedigreeEdge[] }).edges ?? [],
					createEdge: (from_id, to_id) => post<PedigreeEdge>(`${profilePath(slug)}/family/edges`, { from_id, to_id, relationship: 'parent_of' }),
					updateEdge: (edgeId, from_id, to_id) => put<PedigreeEdge>(`${profilePath(slug)}/family/edges/${edgeId}`, { from_id, to_id, relationship: 'parent_of' }),
					deleteEdge: (edgeId) => del(`${profilePath(slug)}/family/edges/${edgeId}?reason=edited`),
					onMemberSaved: (saved) => {
						if (draft === d) editing = saved;
					},
					// the member's edges get new ids with each member save: keep the link choices current,
					// so a later pick resolves even when this save's link write fails
					onEdgesListed: (fresh, memberId) => {
						if (draft === d) reconcileParentLinks(d, fresh, memberId);
					},
					onConflict: () => load()
				});
				if (opensAfter) openAfterLoad = saved.id;
			},
			d
		);
	}
	/**
	 * Save again on the version that won: the fresh record, with only what this person changed since
	 * the form opened laid on top, and their choice on each field both changed. A value the form does
	 * not show (a sensitivity label) keeps what the other person saved.
	 */
	function resolveClash() {
		const c = clash;
		const d = draft;
		if (!c || !d) return;
		Object.assign(d, rebaseEdit(c.before, draftData(d), dataOf(c.fresh), draftFacts, c.keepMine));
		editing = c.fresh;
		clash = null;
		error = null;
		submit(null);
	}
	function dropMine() {
		const id = clash?.fresh.id ?? null;
		clash = null;
		openEdit(id);
	}
	/** A file's value from the shared view, put in the form; saving keeps it. */
	function useValue(field: string, value: FieldValue) {
		const d = draft;
		if (!d || value === null) return;
		const v = value as Record<string, unknown>;
		if (field === 'born') {
			const b = splitDate(typeof v.date === 'string' ? v.date : null, typeof v.year === 'number' ? v.year : null);
			d.born_year = b.year;
			d.born_month = b.month;
			d.born_day = b.day;
		} else if (field === 'death') {
			const dd = splitDate(typeof v.date === 'string' ? v.date : null);
			d.death_year = dd.year;
			d.death_month = dd.month;
			d.death_day = dd.day;
			d.death_age = typeof v.age === 'number' ? v.age : null;
		} else if (field === 'display_name' && typeof value === 'string') d.display_name = value;
		else if (field === 'sex_at_birth' && typeof value === 'string') d.sex_at_birth = value as Draft['sex_at_birth'];
		else if (field === 'born_place' && typeof value === 'string') d.born_place = value;
		else if (field === 'death_place' && typeof value === 'string') d.death_place = value;
		else if (field === 'notes' && typeof value === 'string') d.notes = value;
		else if (field.startsWith('condition:') && typeof v.kind === 'string') d.conditions.push({ ...(v as unknown as FamilyCondition) });
		error = null;
	}
	function remove() {
		const m = editing;
		if (m) act(() => removeFamilyMember(profile.slug, m.id));
	}
	function fillAll() {
		const slug = profile.slug;
		const rows = fill;
		act(async () => {
			const failed = await addEach(rows, (r) => addFamilyMember(slug, r));
			if (failed !== undefined) {
				// the other rows are saved: reload so a retry sends only the one that failed
				load();
				throw failed;
			}
		});
	}
	function setKind(c: FamilyCondition, kind: string) {
		c.kind = kind;
		// a new kind is a new code: the server writes the catalog code for it
		c.code = null;
		c.code_system = null;
	}
	const word = (k: string, v?: Record<string, string | number>) => (v ? tf(k, v) : t(k));
	const condName = (kind: string) => {
		const k = catalog?.conditions.find((x) => x.kind === kind);
		return k ? k[lang] : kind;
	};
	const condNames = (kind: string) => kindNames(catalog?.conditions.find((x) => x.kind === kind));
	// a condition with its detail, unless the detail only repeats the kind's name (an imported "Breast cancer")
	const condLabel = (c: { kind: string; text?: string | null }) => conditionLabel(condName(c.kind), c.kind, c.text, condNames(c.kind));
	// a pattern's relatives and kinds, each kind with the details its relatives gave: "padre · variante gen. (BRCA2)"
	const patternLine = (p: Parameters<typeof patternWho>[0]) => patternWho(p, ped.data?.nodes ?? [], relLabel, kindLabel);

	// ---- drawing helpers ----
	function keyOpen(e: KeyboardEvent, b: Box) {
		if (e.key === 'Enter' || e.key === ' ') {
			e.preventDefault();
			openEdit(b.id, true);
		}
	}
	const editable = (b: Box) => canWrite && !b.proband;
	// On a narrow screen the drawing scrolls sideways: start with the proband in the middle, and say so.
	let svgwrap = $state<HTMLDivElement | null>(null);
	let wide = $state(false);
	function centre() {
		const w = svgwrap;
		const me = drawing?.nodes.find((n) => n.proband);
		if (!w || !drawing || !me) return;
		wide = w.scrollWidth > w.clientWidth + 1;
		if (wide) w.scrollLeft = (me.x * w.scrollWidth) / drawing.width - w.clientWidth / 2;
	}
	$effect(() => {
		if (drawing && svgwrap) tick().then(centre);
	});
	// a pattern just picked: bring its first relative into view, in the page and in a tree that scrolls sideways
	$effect(() => {
		const picked = pattern;
		if (!picked) return;
		untrack(() => {
			const first = patterns?.items.find((p) => p.rule === picked)?.members[0];
			if (first) tick().then(() => svgwrap?.querySelector(`g[data-id="${first}"]`)?.scrollIntoView({ block: 'nearest', inline: 'center' }));
		});
	});
	const listLine = (m: FamilyMember) => {
		const head = cap(relLabel(m.relationship)) + (!hideNames && m.name ? ` · ${m.name}` : '');
		if (m.masked) return `${head} · ${t('fam_masked')}`;
		const bits: string[] = [];
		if (m.shared) bits.push(t('sa_badge'));
		if (m.deceased) bits.push(m.death_age == null ? '†' : `† ${m.death_age}`);
		else if (m.born_year != null) bits.push(String(m.born_year));
		for (const c of m.conditions) bits.push(condLabel(c) + (c.onset_age == null ? '' : ` (${c.onset_approx ? '~' : ''}${c.onset_age})`));
		return bits.length ? `${head} · ${bits.join(', ')}` : head;
	};
</script>

{#snippet symbol(b: Box)}
	<title>{b.title}</title>
	{#if b.sex === 'male'}
		<rect x={b.x - 18} y={b.y - 18} width="36" height="36" class="sym" />
	{:else if b.sex === 'female'}
		<circle cx={b.x} cy={b.y} r="19" class="sym" />
	{:else}
		<path d="M{b.x} {b.y - 21} L{b.x + 21} {b.y} L{b.x} {b.y + 21} L{b.x - 21} {b.y} Z" class="sym" />
	{/if}
	{#if b.deceased}<line x1={b.x - 24} y1={b.y + 24} x2={b.x + 24} y2={b.y - 24} class="dead" />{/if}
	{#if b.proband}<path d="M{b.x - 46} {b.y + 34} L{b.x - 25} {b.y + 15} M{b.x - 25} {b.y + 15} l-9 1 M{b.x - 25} {b.y + 15} l-1 9" class="arrow" />{/if}
	{#each b.lines as line, i (i)}<text x={b.x} y={b.y + 36 + i * 14} class={i === 0 ? 'l1' : 'l2'}>{line}</text>{/each}
{/snippet}

<svelte:window onresize={centre} />

<div class="card ped">
	<h3>{t('h1_pedigree')}<span class="r">{t('fam_r')}</span></h3>
	<div class="p2row tools">
		<label class="hide"><input type="checkbox" bind:checked={hideNames} /> {t('fam_hide')}</label>
		<span class="dim hint">{t('fam_hide_d')}</span>
		{#if canWrite && catalog}
			<span class="grow"></span>
			{#if fill.length}<button class="btn" onclick={fillAll} disabled={busy} title={t('fam_fill_d')}>{t('fam_fill')}</button>{/if}
			<button class="btn" disabled={busy} onclick={() => (draft && !editing ? close() : openNew())} aria-expanded={!!draft && !editing}>{t('fam_add')}</button>
		{/if}
	</div>

	{#if ped.error && !ped.data}
		<NotReady error={ped.error} onretry={load} />
	{:else if !drawing}
		<div class="empty">{t('loading')}</div>
	{:else}
		<div class="svgwrap" bind:this={svgwrap}>
			<svg viewBox="0 0 {drawing.width} {drawing.height}" width={drawing.width} style="min-width:{Math.round(drawing.width * 0.8)}px" role="group" aria-label={t('h1_pedigree')} data-testid="pedigree">
				{#each drawing.gens as g (g.label)}<text x="16" y={g.y + 4} class="gen">{g.label}</text>{/each}
				{#each drawing.segs as s, i (i)}<line x1={s.x1} y1={s.y1} x2={s.x2} y2={s.y2} class="ln" />{/each}
				{#each drawing.nodes as b (b.id ?? 'proband')}
					{#if editable(b)}
						<g class="node edit" class:link={b.linked} class:masked={b.masked} class:aff={b.affected} class:pat={!!b.id && shade.has(b.id)} role="button" tabindex="0" aria-label={b.title} data-id={b.id} onclick={() => openEdit(b.id, true)} onkeydown={(e) => keyOpen(e, b)}>
							{@render symbol(b)}
						</g>
					{:else}
						<g class="node" class:link={b.linked} class:masked={b.masked} class:aff={b.affected} class:pat={!!b.id && shade.has(b.id)} role="img" aria-label={b.title} data-id={b.id}>
							{@render symbol(b)}
						</g>
					{/if}
				{/each}
			</svg>
		</div>
		{#if wide}<div class="dim hint swipe">{t('fam_swipe')}</div>{/if}
		{#if ped.data?.nodes.length}<div class="legend dim">
			<span><svg width="14" height="14" aria-hidden="true"><rect x="1" y="1" width="12" height="12" class="sym aff" /></svg>{t('fam_lg_affected')}</span>
			<span><svg width="14" height="14" aria-hidden="true"><rect x="2" y="2" width="10" height="10" class="sym" /><line x1="0" y1="14" x2="14" y2="0" class="dead" /></svg>{t('fam_lg_deceased')}</span>
			<span><svg width="14" height="14" aria-hidden="true"><path d="M1 13 L11 3 M11 3 l-5 0.5 M11 3 l-0.5 5" class="arrow" /></svg>{t('fam_proband')}</span>
			<span><svg width="14" height="14" aria-hidden="true"><circle cx="7" cy="7" r="5.5" class="sym link" /></svg>{t('fam_lg_linked')}</span>
			{#if shade.size}<span><svg width="14" height="14" aria-hidden="true"><circle cx="7" cy="7" r="5.5" class="sym patsym" /></svg>{t('fam_lg_pattern')}</span>{/if}
		</div>{:else}<div class="empty">{t('fam_empty')}</div>{/if}
	{/if}

	{#if items.length}
		<ul class="rel" aria-label={t('fam_list')}>
			{#each items as m (m.id)}
				<li>
					{#if canWrite}
						<button class="linkish" disabled={busy} onclick={() => openEdit(m.id)} title={m.masked ? t('fam_masked_d') : tf('fam_edit', { rel: relLabel(m.relationship) })}>{listLine(m)}</button>
					{:else}
						<span title={m.masked ? t('fam_masked_d') : undefined}>{listLine(m)}</span>
					{/if}
				</li>
			{/each}
		</ul>
	{/if}
	{#if fam.error && !fam.data && !ped.error}<NotReady error={fam.error} onretry={load} />{/if}

	{#if draft && catalog}
		<form class="p2form drawer" onsubmit={save} aria-labelledby="fam-h" use:focusOnOpen={{ oncancel: close }}>
			<h3 id="fam-h">{editing ? tf('fam_edit', { rel: relLabel(editing.relationship) }) : t('fam_new')}{#if editing?.shared}<span class="r">{t('sa_badge')}</span>{/if}</h3>
			{#if readOnly}<p class="note" role="note">{t('sa_readonly')}</p>{/if}
			<fieldset class="p2fields" disabled={busy || readOnly}>
			<div class="p2row">
				<label>{t('fam_rel')}
					<select class="p2in" value={draft.relationship} onchange={(e) => draft && setRel(draft, e.currentTarget.value)}>
						{#each catalog.relationships as r (r.code)}<option value={r.code}>{cap(r[lang])}</option>{/each}
					</select>
				</label>
				<label class="wide">{t('fam_name')}<input class="p2in" bind:value={draft.display_name} maxlength="80" autocomplete="off" /></label>
				{#if asksSex(rels, draft.relationship, storedSex(draft.relationship))}<label>{t('i2_sex')}
					<select class="p2in" bind:value={draft.sex_at_birth}>
						<option value="">—</option><option value="female">{t('i2_sex_f')}</option><option value="male">{t('i2_sex_m')}</option><option value="unknown">{t('i2_sex_u')}</option>
					</select>
				</label>{/if}
			</div>
			<div class="p2row">
				<label>{t('fam_born')}<input class="p2in num" type="number" min="1" max={new Date().getFullYear()} bind:value={draft.born_year} oninput={(e) => draft && clearBelow(draft, 'born', 'year', e.currentTarget.value)} /></label>
				<label>{t('sa_month')}
					<select class="p2in" aria-label={t('sa_born_month')} bind:value={draft.born_month} onchange={(e) => draft && clearBelow(draft, 'born', 'month', e.currentTarget.value)} disabled={draft.born_year == null}>
						<option value="">{t('sa_month_unknown')}</option>
						{#each months as name, i (i)}<option value={String(i + 1).padStart(2, '0')}>{name}</option>{/each}
					</select>
				</label>
				<label>{t('sa_day')}<input class="p2in day" type="number" min="1" max="31" aria-label={t('sa_born_day')} bind:value={draft.born_day} disabled={!draft.born_month} /></label>
				<label class="check"><input type="checkbox" bind:checked={draft.deceased} disabled={!!editing?.shared} /> {t('fam_deceased')}</label>
				{#if draft.deceased}<label>{t('fam_death_age')}<input class="p2in num" type="number" min="0" max="130" bind:value={draft.death_age} /></label>{/if}
				{#if !editing?.shared && !draft.shared}<label>{t('fam_link')}
					<select class="p2in" bind:value={draft.linked_profile}>
						<option value="">{t('fam_link_none')}</option>
						{#each linkable as p (p.slug)}<option value={p.slug}>{p.display_name}</option>{/each}
					</select>
				</label>{/if}
				{#if canEditEdges}
					{#if draft.memberEdges.length > 1 || draft.addingLink}
						<label>Parent link
							<select class="p2in" value={draft.selectedEdgeId} disabled={busy} onchange={(e) => draft && pickParentLink(draft, editing?.id ?? null, e.currentTarget.value)}>
								{#each draft.memberEdges as edge (edge.id)}<option value={edge.id}>→ {edgeTargetLabel(edge)}</option>{/each}
								<option value="">+ New link</option>
							</select>
						</label>
					{/if}
					<label>→ {t('fam_proband')}
						<select class="p2in" bind:value={draft.parent_of} disabled={busy}>
							<option value="">—</option>
							<option value="__self__">{hideNames ? t('fam_proband') : profile.display_name}</option>
							{#each items.filter((x) => x.id !== editing?.id) as other (other.id)}<option value={other.id}>{cap(relLabel(other.relationship))}{!hideNames && other.name ? ` · ${other.name}` : ''}</option>{/each}
						</select>
					</label>
					{#if draft.memberEdges.length === 1 && !draft.addingLink}
						<button class="btn" type="button" disabled={busy} aria-label="Add parent link" title="Add parent link" onclick={() => draft && pickParentLink(draft, editing?.id ?? null, '')}>+</button>
					{/if}
				{/if}
			</div>
			<div class="note">{t('sa_dates_d')}</div>
			{#if draft.deceased}
				<div class="p2row">
					<label>{t('sa_death_year')}<input class="p2in num" type="number" min="1" max={new Date().getFullYear()} bind:value={draft.death_year} oninput={(e) => draft && clearBelow(draft, 'death', 'year', e.currentTarget.value)} /></label>
					<label>{t('sa_month')}
						<select class="p2in" aria-label={t('sa_death_month')} bind:value={draft.death_month} onchange={(e) => draft && clearBelow(draft, 'death', 'month', e.currentTarget.value)} disabled={draft.death_year == null}>
							<option value="">{t('sa_month_unknown')}</option>
							{#each months as name, i (i)}<option value={String(i + 1).padStart(2, '0')}>{name}</option>{/each}
						</select>
					</label>
					<label>{t('sa_day')}<input class="p2in day" type="number" min="1" max="31" aria-label={t('sa_death_day')} bind:value={draft.death_day} disabled={!draft.death_month} /></label>
				</div>
			{/if}
			<details class="more" open={!!(draft.born_place || draft.death_place || draft.notes)}>
				<summary>{t('sa_more')}</summary>
				<div class="p2row">
					<label class="wide">{t('i2_fs_f_born_place')}<input class="p2in" bind:value={draft.born_place} maxlength="200" /></label>
					{#if draft.deceased}<label class="wide">{t('i2_fs_f_death_place')}<input class="p2in" bind:value={draft.death_place} maxlength="200" /></label>{/if}
				</div>
				<label class="block">{t('i2_fs_f_notes')}<textarea class="p2in" rows="3" bind:value={draft.notes} maxlength="4000"></textarea></label>
			</details>
			{#if draft.deceased && !editing?.shared && !editing?.linked}
				<label class="check share"><input type="checkbox" bind:checked={draft.shared} /> {t('sa_share')}</label>
				<div class="note">{t('sa_share_d')}</div>
			{/if}
			<fieldset>
				<legend>{t('fam_conds')}</legend>
				{#each draft.conditions as c, i (i)}
					<div class="p2row cond">
						<select class="p2in" aria-label={t('fam_conds')} value={c.kind} onchange={(e) => setKind(c, e.currentTarget.value)}>
							{#each catalog.conditions as k (k.kind)}<option value={k.kind}>{cap(k[lang])}</option>{/each}
						</select>
						<input class="p2in detail" aria-label={t(detailHint(c.kind))} placeholder={t(detailHint(c.kind))} bind:value={c.text} maxlength="200" required={needsDetail(c.kind)} />
						<!-- onset, approximate and remove wrap as one, so the ✕ never sits alone under the next row -->
						<span class="tail">
							<label class="inline">{t('fam_onset')}<input class="p2in num" type="number" min="0" max="130" bind:value={c.onset_age} /></label>
							<label class="check"><input type="checkbox" bind:checked={c.onset_approx} disabled={c.onset_age == null} /> {t('fam_approx')}</label>
							<button class="btn" type="button" aria-label={t('fam_cond_remove')} title={t('fam_cond_remove')} onclick={() => draft?.conditions.splice(i, 1)}>✕</button>
						</span>
					</div>
				{/each}
				<button class="btn" type="button" onclick={() => draft?.conditions.push({ kind: 'mi', text: null, onset_age: null, onset_approx: false })}>{t('fam_cond_add')}</button>
			</fieldset>
			</fieldset>
			{#if clash}
				<section class="clash" role="alert" aria-labelledby="fam-clash-h">
					<h4 id="fam-clash-h">{t('sa_clash_title')}</h4>
					<p class="note">{t('sa_clash_d')}</p>
					{#each clash.clashes as c (c.field)}
						<fieldset class="choice">
							<legend>{t(editFieldKey(c.field))}</legend>
							<label class="check"><input type="radio" name="clash-{c.field}" checked={!clash.keepMine[c.field]} onchange={() => clash && (clash.keepMine[c.field] = false)} /> {tf('sa_clash_theirs', { value: editValueText(c.field, c.theirs, word, intlLocale(lang), condName) })}</label>
							<label class="check"><input type="radio" name="clash-{c.field}" checked={!!clash.keepMine[c.field]} onchange={() => clash && (clash.keepMine[c.field] = true)} /> {tf('sa_clash_mine', { value: editValueText(c.field, c.mine, word, intlLocale(lang), condName) })}</label>
						</fieldset>
					{:else}
						<p class="note">{t('sa_clash_none')}</p>
					{/each}
					{#if clash.theirsOnly.length}<p class="note">{tf('sa_clash_also', { fields: clash.theirsOnly.map((f) => t(editFieldKey(f))).join(', ') })}</p>{/if}
					<div class="p2row">
						<button class="btn pri" type="button" disabled={busy} onclick={resolveClash}>{t('sa_clash_save')}</button>
						<button class="btn" type="button" disabled={busy} onclick={dropMine}>{t('sa_clash_drop')}</button>
					</div>
				</section>
			{:else if error}<div class="p2err" role="alert" title={error.raw}>{error.text}</div>{/if}
			{#if confirming && editing}
				<ConfirmRow text={tf('fam_remove_q', { rel: cap(relLabel(editing.relationship)) })} confirmLabel={t('fam_remove_ok')} onconfirm={remove} oncancel={() => (confirming = false)} {busy} />
			{:else}
				<div class="p2row">
					{#if !readOnly}<button class="btn pri" type="submit" disabled={busy || staleSharedDraft || !!clash}>{t('fam_save')}</button>{/if}
					<button class="btn" type="button" onclick={close}>{t('i2_cancel')}</button>
					{#if editing}<span class="grow"></span><button class="btn danger" type="button" disabled={busy} onclick={() => (confirming = true)}>{t('fam_remove')}</button>{/if}
				</div>
			{/if}
		</form>
		{#if editing?.shared}
			{#key editing.id}<SharedAncestor profile={profile.slug} member={editing.id} {catalog} revision={editing.shared_revision} onusevalue={useValue} onchanged={load} />{/key}
		{/if}
	{:else if editing?.masked}
		<div class="p2form drawer" role="group" aria-labelledby="fam-h" use:focusOnOpen={{ oncancel: close }}>
			<h3 id="fam-h">{cap(relLabel(editing.relationship))} · {t('fam_masked')}</h3>
			<p class="dim">{t('fam_masked_d')} {t('fam_masked_rm')}</p>
			{#if error}<div class="p2err" role="alert" title={error.raw}>{error.text}</div>{/if}
			{#if confirming}
				<ConfirmRow text={tf('fam_remove_q', { rel: cap(relLabel(editing.relationship)) })} confirmLabel={t('fam_remove_ok')} onconfirm={remove} oncancel={() => (confirming = false)} {busy} />
			{:else}
				<div class="p2row">
					<button class="btn danger" type="button" onclick={() => (confirming = true)}>{t('fam_remove')}</button>
					<button class="btn" type="button" onclick={close}>{t('i2_cancel')}</button>
				</div>
			{/if}
		</div>
	{:else if error}
		<div class="p2err" role="alert" title={error.raw}>{error.text}</div>
	{/if}
	<div class="note">{t('fam_pat_note')}</div>
	{#if ped.data}<details class="dim rules"><summary>{t('h1_src')}</summary><span class="mono">{ped.data.rules}</span></details>{/if}
</div>
{#if patterns && ped.data?.nodes.length}<FamilyPatterns {patterns} who={patternLine} bind:selected={pattern} />{/if}
{#if patterns?.hints?.length}<FamilyHints hints={patterns.hints} {relLabel} />{/if}

<style>
	.rules {
		font-size: 10.5px;
	}
	.rules summary {
		cursor: pointer;
		width: max-content;
	}
	.tools {
		margin-bottom: 6px;
	}
	.hide {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		font-size: 12.5px;
	}
	.hint {
		font-size: 11.5px;
	}
	.p2fields {
		border: 0;
		padding: 0;
		margin: 0;
		min-inline-size: 0;
	}
	.grow {
		flex: 1;
	}
	.svgwrap {
		overflow-x: auto;
	}
	.swipe {
		margin-top: 2px;
	}
	.svgwrap svg {
		display: block;
		/* fits the card when it nearly does; the inline min-width keeps a big family at 80% or more, and it scrolls */
		max-width: 100%;
		height: auto;
	}
	.gen {
		fill: var(--dim);
		font-size: 11px;
	}
	.ln {
		stroke: var(--muted);
		stroke-width: 1.6;
		pointer-events: none;
	}
	.sym {
		fill: var(--raised);
		stroke: var(--muted);
		stroke-width: 1.6;
	}
	.aff .sym,
	.sym.aff {
		fill: #4a2a30;
	}
	.link .sym,
	.sym.link {
		stroke: var(--accent);
		stroke-width: 2.6;
	}
	/* the relatives of the picked pattern: a warm ring, the affected fill kept */
	.pat .sym,
	.sym.patsym {
		stroke: var(--watch);
		stroke-width: 3.5;
	}
	.masked .sym {
		stroke-dasharray: 4 3;
		fill: var(--surface);
	}
	.dead {
		stroke: var(--text);
		stroke-width: 1.6;
	}
	.arrow {
		stroke: var(--accent);
		stroke-width: 2;
		fill: none;
	}
	.node text {
		text-anchor: middle;
		paint-order: stroke;
		stroke: var(--surface);
		stroke-width: 4px;
		stroke-linejoin: round;
	}
	.l1 {
		fill: var(--text);
		font-size: 12px;
		font-weight: 600;
	}
	.l2 {
		fill: var(--muted);
		font-size: 10.5px;
	}
	.node.edit {
		cursor: pointer;
	}
	.node.edit:hover .sym {
		stroke: var(--text);
	}
	.node:focus-visible {
		outline: none;
	}
	.node:focus-visible .sym {
		stroke: var(--accent);
		stroke-width: 3.5;
	}
	.legend {
		display: flex;
		flex-wrap: wrap;
		gap: 4px 14px;
		font-size: 11.5px;
		margin: 4px 0 6px;
	}
	.legend span {
		display: inline-flex;
		align-items: center;
		gap: 5px;
	}
	.rel {
		list-style: none;
		margin: 6px 0;
		padding: 0;
		display: grid;
		gap: 2px;
		font-size: 12.5px;
	}
	.linkish {
		background: none;
		border: 0;
		padding: 2px 0;
		color: var(--text);
		text-align: left;
		cursor: pointer;
		font: inherit;
	}
	.linkish:hover {
		color: var(--accent);
	}
	.drawer {
		border-top: 1px solid var(--line);
		margin-top: 8px;
		padding-top: 10px;
	}
	.drawer h3 {
		margin: 0;
	}
	.wide {
		flex: 1;
		min-width: 160px;
	}
	.num {
		width: 84px;
	}
	/* wide enough for its longest hint ("which cancer (for example, lung)"): the controls after it wrap
	   to the next line before the hint is cut */
	.cond .detail {
		flex: 1 1 240px;
		min-width: 240px;
	}
	.cond .tail {
		display: inline-flex;
		flex-wrap: nowrap;
		align-items: center;
		gap: 8px;
	}
	label.check,
	label.inline {
		display: inline-flex;
		align-items: center;
		gap: 6px;
	}
	fieldset {
		border: 1px solid var(--line);
		border-radius: 8px;
		padding: 6px 10px 10px;
		display: grid;
		gap: 6px;
		margin: 0;
	}
	legend {
		font-size: 11.5px;
		color: var(--muted);
		padding: 0 4px;
	}
	.danger {
		color: var(--out);
	}
	.day {
		width: 64px;
	}
	.more summary {
		cursor: pointer;
		font-size: 12.5px;
		color: var(--muted);
		width: max-content;
	}
	.more {
		display: grid;
		gap: 6px;
	}
	label.block {
		display: grid;
		gap: 4px;
	}
	.clash {
		border: 1px solid var(--watch);
		border-radius: 8px;
		padding: 8px 10px;
		display: grid;
		gap: 6px;
	}
	.clash h4 {
		margin: 0;
		color: var(--watch);
	}
	.choice {
		display: grid;
		gap: 4px;
	}
	@media (max-width: 760px) {
		.hint {
			flex-basis: 100%;
		}
		.drawer .p2row > label:not(.check) {
			flex: 1 1 100%;
		}
		.drawer select.p2in {
			width: 100%;
		}
		/* a phone keeps the onset on its own line, approximate and remove together under it */
		.cond .tail {
			flex: 1 1 100%;
			flex-wrap: wrap;
		}
		.cond .tail > label.inline {
			flex: 1 1 100%;
		}
	}
</style>
