// The pedigree drawing (v0.3 family history): our own layered layout, no graph library.
// Pure: the page passes the words in, so node --test can check the geometry and every text line.
//
// Each generation is a row. Inside a row, relatives sit by the `slot` their relationship row in
// data/family/relationships.yaml gives, pushed right when two would overlap. A couple is a line between
// the two symbols; their children hang from a sibship line under it (NSGC 2022 standard symbols:
// square male, circle female, diamond unknown, a slash for deceased, a fill when a condition is
// recorded, an arrow at the proband).
import type { Pedigree, PedigreeNode, Sex } from '#lib/api/family';
import { rangeAfterEdit } from './date_range.ts';
import { LANGS, type Lang } from '../i18n/langs.ts';

export const SLOT_PX = 10;
export const GAP = 120;
export const ROW = 150;
export const LEFT = 70;
export const TOP = 46;
export const HALF = 18;
/** Longest text line under a symbol, in characters. */
export const MAX_CHARS = 20;

export interface Words {
	/** The proband's line when names are hidden ("this profile"). */
	proband: string;
	/** A relative linked to a profile the viewer cannot read. */
	masked: string;
	/** "† {age}" style death mark. */
	died: (age: number | null) => string;
	/** "{n} more" when a relative has more conditions than fit. */
	more: (n: number) => string;
}

export interface Box {
	/** The relative's id; null for the proband. */
	id: string | null;
	x: number;
	y: number;
	sex: Sex | null;
	deceased: boolean;
	affected: boolean;
	proband: boolean;
	linked: boolean;
	masked: boolean;
	lines: string[];
	/** The full description for the tooltip and screen readers (never truncated). */
	title: string;
}

export interface Seg {
	x1: number;
	y1: number;
	x2: number;
	y2: number;
}

export interface Layout {
	width: number;
	height: number;
	gens: { y: number; label: string }[];
	nodes: Box[];
	segs: Seg[];
}

const ROMAN = ['I', 'II', 'III', 'IV', 'V', 'VI', 'VII', 'VIII', 'IX', 'X'];

function clip(s: string): string {
	return s.length > MAX_CHARS ? s.slice(0, MAX_CHARS - 1).trimEnd() + '…' : s;
}

/** The kinds that say nothing without their detail: which cancer, which gene, which condition. */
const DETAIL_REQUIRED = new Set(['other', 'cancer_other', 'hereditary_variant']);

/** Whether a condition of this kind needs its detail text before it can be saved. */
export function needsDetail(kind: string): boolean {
	return DETAIL_REQUIRED.has(kind);
}

/** The dict key of the detail box's label for this kind. */
export function detailHint(kind: string): 'fam_cond_text' | 'fam_cond_which_cancer' | 'fam_cond_which_gene' | 'fam_cond_detail' {
	return kind === 'other' ? 'fam_cond_text' : kind === 'cancer_other' ? 'fam_cond_which_cancer' : kind === 'hereditary_variant' ? 'fam_cond_which_gene' : 'fam_cond_detail';
}

/** A condition kind's catalog names in every language, short names included, from a catalog or pedigree row. */
export function kindNames(row: object | null | undefined): string[] {
	if (!row) return [];
	const r = row as Record<string, unknown>;
	return LANGS.flatMap((l) => [r[l.code], r[`short_${l.code}`]]).filter((n): n is string => typeof n === 'string');
}

/**
 * The detail a condition gives: its text, unless the text only repeats one of the kind's catalog names
 * (a portal sends "Breast cancer" with the breast cancer code). Trimmed, compared without case or
 * accents, so "cancer de mama" repeats "cáncer de mama".
 */
export function conditionDetail(text: string | null | undefined, names: readonly string[]): string | null {
	const detail = text?.trim();
	if (!detail) return null;
	const key = fold(detail);
	return names.some((n) => fold(n) === key) ? null : detail;
}

function fold(s: string): string {
	return s.trim().normalize('NFD').replace(/\p{M}/gu, '').toLowerCase();
}

/**
 * Whether a condition still lacks the detail its kind needs: empty, or only one of `names` (the kind's
 * catalog names), so "cancer" on a cancer at another site says no more than the kind.
 */
export function detailMissing(kind: string, text: string | null | undefined, names: readonly string[]): boolean {
	return needsDetail(kind) && conditionDetail(text, names) == null;
}

/**
 * A condition with its detail: "cancer (other site): lung". A condition of kind other is its text
 * alone, and one without a detail, or whose text is only one of `names` (the kind's catalog names), is
 * its name.
 */
export function conditionLabel(name: string, kind: string, text: string | null | undefined, names: readonly string[] = []): string {
	const detail = conditionDetail(text, [name, ...names]);
	if (!detail) return name;
	return kind === 'other' ? detail : `${name}: ${detail}`;
}

/** The first or last day a stored date of YYYY, YYYY-MM or YYYY-MM-DD can mean, as YYYY-MM-DD. */
function dayOf(date: string, last: boolean): string | null {
	const m = /^(\d{4})(?:-(\d{2})(?:-(\d{2}))?)?$/.exec(date.trim());
	if (!m) return null;
	const [, y, mo, d] = m;
	if (d) return `${y}-${mo}-${d}`;
	if (!last) return `${y}-${mo ?? '01'}-01`;
	if (!mo) return `${y}-12-31`;
	// day 0 of the next month is the last day of this one
	return `${y}-${mo}-${String(new Date(Date.UTC(Number(y), Number(mo), 0)).getUTCDate()).padStart(2, '0')}`;
}

/** Whole years from one YYYY-MM-DD day to another, as a birthday counts them; null when negative. */
function yearsSince(from: string, to: string): number | null {
	const years = Number(to.slice(0, 4)) - Number(from.slice(0, 4)) - (to.slice(5) < from.slice(5) ? 1 : 0);
	return years < 0 ? null : years;
}

/** Today as the server counts it: the UTC calendar day, whatever the browser's time zone. */
export function serverToday(now = new Date()): string {
	return now.toISOString().slice(0, 10);
}

/** The highest age at onset the server takes for anyone (ownhealth-core family.rs). */
export const ONSET_MAX = 130;

type VitalDates = { born_date?: string | null; death_date?: string | null };

/**
 * The oldest a relative is or was, so no condition starts later in life: the age at death, else the
 * whole years from the earliest birth day (the stored birth date while the birth year still matches
 * it, else 1 January of the birth year) to the latest death day or to today (`serverToday`), never
 * above `ONSET_MAX`; null when no birth is known. The server holds the same limit (ownhealth-core
 * family.rs, `age_limit`).
 */
export function onsetLimit(
	m: VitalDates & { born_year?: number | null; deceased?: boolean; death_age?: number | null },
	today: string,
	saved: VitalDates | null = m
): number | null {
	if (m.deceased && m.death_age != null) return Math.min(m.death_age, ONSET_MAX);
	if (m.born_year == null) return null;
	const year = String(m.born_year).padStart(4, '0');
	const dates = rangeAfterEdit(
		{ start: saved?.born_date, end: saved?.death_date },
		{ start: saved?.born_date?.startsWith(year) ? undefined : year, end: m.deceased ? undefined : null }
	);
	const born = (dates.start && dayOf(dates.start, false)) || `${year}-01-01`;
	const died = dates.end ? dayOf(dates.end, true) : null;
	const years = yearsSince(born, died && died < today ? died : today);
	return years == null ? null : Math.min(years, ONSET_MAX);
}

/** The first condition whose onset age is above the limit, with both ages; null when every onset fits. */
export function onsetTooOld(conditions: readonly { onset_age?: number | null }[], limit: number | null): { index: number; onset: number; age: number } | null {
	if (limit == null) return null;
	const index = conditions.findIndex((c) => c.onset_age != null && c.onset_age > limit);
	return index < 0 ? null : { index, onset: conditions[index].onset_age!, age: limit };
}

function conditionLine(c: PedigreeNode['conditions'][number], lang: Lang): string {
	const name = conditionLabel(c[`short_${lang}`] ?? c.kind, c.kind, c.text, kindNames(c));
	return c.onset_age == null ? name : `${name} ${c.onset_approx ? '~' : ''}${c.onset_age}`;
}

/** The short condition names the drawing shows, each with its full name, once each, in drawing order:
 *  the legend spells them out ("IAM" alone means nothing to most readers). */
export function abbreviations(nodes: Pick<PedigreeNode, 'conditions' | 'masked'>[], lang: Lang): [string, string][] {
	const seen = new Map<string, string>();
	for (const n of nodes) {
		if (n.masked) continue;
		for (const c of n.conditions) {
			const short = c[`short_${lang}`];
			const full = c[lang];
			if (typeof short === 'string' && typeof full === 'string' && short.trim() && short.toLocaleLowerCase() !== full.toLocaleLowerCase() && !seen.has(short)) seen.set(short, full);
		}
	}
	return [...seen];
}

function conditionFull(c: PedigreeNode['conditions'][number], lang: Lang): string {
	const name = conditionLabel(c[lang] ?? c.kind, c.kind, c.text, kindNames(c));
	return c.onset_age == null ? name : `${name} (${c.onset_approx ? '~' : ''}${c.onset_age})`;
}

/** The sex at birth a relationship says (a father is male), or null when it says none (a sibling). */
export function impliedSex(rels: { code: string; sex: Sex | null }[], code: string): Sex | null {
	return rels.find((r) => r.code === code)?.sex ?? null;
}

/**
 * The form's sex after the relationship changes from `from` (null: a new relative) to `to`: the one the
 * new relationship says; blank when only the old one said it, so a brother turned sibling is not
 * male by leftover; else what the person picked.
 */
export function sexOnRelChange(rels: { code: string; sex: Sex | null }[], from: string | null, to: string, current: Sex | ''): Sex | '' {
	const said = impliedSex(rels, to);
	if (said) return said;
	return from && impliedSex(rels, from) ? '' : current;
}

/**
 * Whether the form asks the sex: the relationship says none, or the stored value differs from the one
 * it says (an imported father of unknown sex), so an edit never changes it without the person seeing it.
 */
export function asksSex(rels: { code: string; sex: Sex | null }[], code: string, stored: Sex | ''): boolean {
	const said = impliedSex(rels, code);
	return !said || (stored !== '' && stored !== said);
}

/**
 * A pattern's line: its relatives, then the kinds it matched, each with the details its relatives gave
 * for that kind: "mother · maternal aunt · gene variant (BRCA2)". A detail on another kind stays out,
 * so does one on a condition of that kind that does not fire the pattern (with `hits`: a father's
 * stroke at 80 beside his or the mother's stroke at 50), and one that only repeats the kind's name (an
 * imported "Breast cancer").
 */
export function patternWho(
	p: { members: string[]; rel: string[]; kinds: string[]; hits?: { member: string; kind: string; onset_age: number | null }[] },
	nodes: { id: string; conditions: { kind: string; text?: string | null; onset_age?: number | null }[] }[],
	relLabel: (code: string) => string,
	kindLabel: (kind: string) => string
): string {
	const of = nodes.filter((n) => p.members.includes(n.id));
	// whether a condition fires the pattern (the rules read its kind and onset age); without hits, every one
	const fires = (id: string, c: { kind: string; onset_age?: number | null }) =>
		!p.hits || p.hits.some((h) => h.member === id && h.kind === c.kind && h.onset_age === (c.onset_age ?? null));
	const kinds = p.kinds.map((k) => {
		const details = [
			...new Set(
				of.flatMap((n) =>
					n.conditions
						.filter((c) => c.kind === k && fires(n.id, c))
						.flatMap((c) => {
							const d = conditionDetail(c.text, [kindLabel(k), ...kindNames(c)]);
							return d ? [d] : [];
						})
				)
			)
		];
		return details.length ? `${kindLabel(k)} (${details.join(', ')})` : kindLabel(k);
	});
	return [...[...new Set(p.rel)].map((r) => relLabel(r)), ...kinds].join(' · ');
}

interface Item {
	node: PedigreeNode | null;
	gen: number;
	slot: number;
	union: string | null;
	child_of: string | null;
	seq: number;
}

export interface PedigreeEdge {
	id: string;
	from_id: string;
	to_id: string | null;
	relationship: string;
	supersedes?: string | null;
}

export function layout(ped: Pedigree & { edges?: PedigreeEdge[] }, lang: Lang, hideNames: boolean, words: Words): Layout {
	const items: Item[] = [
		{ node: null, gen: 0, slot: ped.profile.slot, union: ped.profile.union, child_of: ped.profile.child_of, seq: -1 },
		...ped.nodes.map((n, i) => ({ node: n, gen: n.generation, slot: n.slot, union: n.union, child_of: n.child_of, seq: i }))
	];
	const gens = [...new Set(items.map((i) => i.gen))].sort((a, b) => a - b);
	const yOf = (g: number) => TOP + gens.indexOf(g) * ROW;
	// Each row keeps the relative nearest the proband's slot where its slot puts it and pushes the others
	// outwards, so the proband's own branch stays straight above and below them.
	const xs = new Map<Item, number>();
	for (const g of gens) {
		const row = items.filter((i) => i.gen === g).sort((a, b) => a.slot - b.slot || a.seq - b.seq);
		const dist = (i: Item) => (i.node ? Math.abs(i.slot - ped.profile.slot) : -1);
		const anchor = row.reduce((best, i, k) => (dist(i) < dist(row[best]) ? k : best), 0);
		for (let k = anchor; k < row.length; k++) {
			const prev = k === anchor ? -Infinity : (xs.get(row[k - 1]) ?? 0) + GAP;
			xs.set(row[k], Math.max(row[k].slot * SLOT_PX, prev));
		}
		for (let k = anchor - 1; k >= 0; k--) xs.set(row[k], Math.min(row[k].slot * SLOT_PX, (xs.get(row[k + 1]) ?? 0) - GAP));
	}
	const shift = LEFT - Math.min(...xs.values());
	for (const [k, v] of xs) xs.set(k, v + shift);

	const nodes: Box[] = items.map((it) => {
		const x = xs.get(it) ?? LEFT;
		const y = yOf(it.gen);
		if (!it.node) {
			const p = ped.profile;
			const head = hideNames ? words.proband : p.name;
			const lines = [clip(head)];
			if (p.age != null) lines.push(String(p.age));
			return { id: null, x, y, sex: p.sex_at_birth, deceased: p.deceased, affected: false, proband: true, linked: true, masked: false, lines, title: lines.join(', ') };
		}
		const n = it.node;
		const rel = n.label[lang];
		const named = !hideNames && n.name ? n.name : null;
		const lines: string[] = [clip(named ?? rel)];
		const full: string[] = named ? [rel, named] : [rel];
		if (n.masked) {
			lines.push(clip(words.masked));
			full.push(words.masked);
		} else {
			const life = n.deceased ? words.died(n.death_age) : n.age != null ? String(n.age) : '';
			if (life) {
				lines.push(life);
				full.push(life);
			}
			const conds = n.conditions.map((c) => conditionLine(c, lang));
			const shown = conds.length > 2 ? [...conds.slice(0, 1), words.more(conds.length - 1)] : conds;
			lines.push(...shown.map(clip));
			full.push(...n.conditions.map((c) => conditionFull(c, lang)));
		}
		return {
			id: n.id,
			x,
			y,
			sex: n.sex_at_birth,
			deceased: n.deceased,
			affected: !n.masked && n.conditions.length > 0,
			proband: false,
			linked: n.linked,
			masked: n.masked,
			lines,
			title: full.join(', ')
		};
	});

	const segs: Seg[] = [];
	// Resolve explicit parent_of links before drawing catalog unions so a conflicting explicit link
	// suppresses the inferred catalog parent connector for that child.
	const itemById = new Map<string, Item>();
	let probandItem: Item | null = null;
	for (const it of items) {
		if (it.node) itemById.set(it.node.id, it);
		else probandItem = it;
	}
	const explicitByChild = new Map<Item, Item[]>();
	for (const e of ped.edges ?? []) {
		if (e.relationship !== 'parent_of') continue;
		const parent = itemById.get(e.from_id);
		const child = e.to_id ? itemById.get(e.to_id) : probandItem;
		if (!parent || !child) continue;
		const list = explicitByChild.get(child) ?? [];
		if (!list.includes(parent)) list.push(parent);
		explicitByChild.set(child, list);
	}
	const hasConflictingExplicit = (child: Item) =>
		!!child.child_of && (explicitByChild.get(child)?.some((p) => p.union !== child.child_of) ?? false);

	const catalogBars: { y: number; lo: number; hi: number }[] = [];
	const unions = [...new Set(items.flatMap((i) => [i.union, i.child_of]).filter((u): u is string => !!u))];
	for (const u of unions) {
		const members = items.filter((i) => i.union === u);
		const children = items.filter((i) => i.child_of === u && !hasConflictingExplicit(i));
		const mx = members.map((m) => xs.get(m) ?? 0);
		let drop: { x: number; y: number } | null = null;
		if (members.length >= 2) {
			const y = yOf(members[0].gen);
			const a = Math.min(...mx);
			const b = Math.max(...mx);
			segs.push({ x1: a + HALF, y1: y, x2: b - HALF, y2: y });
			drop = { x: (a + b) / 2, y };
		} else if (members.length === 1) {
			// one parent drawn: the line starts under their text, so it never crosses it
			const box = nodes[items.indexOf(members[0])];
			drop = { x: mx[0], y: box.y + 36 + (box.lines.length - 1) * 14 + 6 };
		}
		if (!children.length || (!drop && children.length < 2)) continue;
		const cy = yOf(children[0].gen);
		const barY = cy - HALF - 22;
		const cx = children.map((c) => xs.get(c) ?? 0);
		const lo = Math.min(...cx, drop?.x ?? Infinity);
		const hi = Math.max(...cx, drop?.x ?? -Infinity);
		if (drop) segs.push({ x1: drop.x, y1: drop.y, x2: drop.x, y2: barY });
		if (hi > lo) segs.push({ x1: lo, y1: barY, x2: hi, y2: barY });
		catalogBars.push({ y: barY, lo, hi });
		for (const x of cx) segs.push({ x1: x, y1: barY, x2: x, y2: cy - HALF });
	}

	// Explicit parent_of links draw couple connectors only for exactly two same-row parents;
	// additional parents attach via individual drops so a shared bar never crosses a middle parent.
	// Track occupied horizontal spans (catalog bars + already-routed explicit bars) so overlapping
	// explicit connectors never share the same horizontal lane, while disjoint ones can reuse a lane.
	const occupiedBars: { y: number; lo: number; hi: number }[] = [...catalogBars];
	const explicitLaneY = (cy: number, lane: number): number => {
		if (lane === 0) return cy - HALF - 22;
		if (lane === 1) return cy - HALF - 12;
		if (lane === 2) return cy - HALF - 30;
		if (lane === 3) return cy - HALF - 6;
		return cy - HALF - 30 - (lane - 2) * 8;
	};
	for (const [child, parents] of explicitByChild) {
		if (!parents.length) continue;
		if (child.child_of && !hasConflictingExplicit(child)) continue;
		const cx = xs.get(child) ?? 0;
		const cy = yOf(child.gen);
		const sameGen = parents.every((p) => p.gen === parents[0].gen);
		const attachXs =
			parents.length === 2 && sameGen
				? [(Math.min(...parents.map((p) => xs.get(p) ?? 0)) + Math.max(...parents.map((p) => xs.get(p) ?? 0))) / 2]
				: parents.map((p) => xs.get(p) ?? 0);
		const expLo = Math.min(cx, ...attachXs);
		const expHi = Math.max(cx, ...attachXs);
		let lane = 0;
		let barY = explicitLaneY(cy, lane);
		while (occupiedBars.some((b) => b.y === barY && expLo <= b.hi && expHi >= b.lo)) {
			lane++;
			barY = explicitLaneY(cy, lane);
		}
		occupiedBars.push({ y: barY, lo: expLo, hi: expHi });
		if (parents.length === 2 && sameGen) {
			const py = yOf(parents[0].gen);
			const px = parents.map((p) => xs.get(p) ?? 0);
			const a = Math.min(...px);
			const b = Math.max(...px);
			segs.push({ x1: a + HALF, y1: py, x2: b - HALF, y2: py });
			const mid = (a + b) / 2;
			segs.push({ x1: mid, y1: py, x2: mid, y2: barY });
			if (mid !== cx) segs.push({ x1: Math.min(mid, cx), y1: barY, x2: Math.max(mid, cx), y2: barY });
			segs.push({ x1: cx, y1: barY, x2: cx, y2: cy - HALF });
		} else {
			for (const p of parents) {
				const px = xs.get(p) ?? 0;
				const pbox = nodes[items.indexOf(p)];
				const dropY = pbox.y + 36 + (pbox.lines.length - 1) * 14 + 6;
				segs.push({ x1: px, y1: dropY, x2: px, y2: barY });
				if (px !== cx) segs.push({ x1: Math.min(px, cx), y1: barY, x2: Math.max(px, cx), y2: barY });
			}
			segs.push({ x1: cx, y1: barY, x2: cx, y2: cy - HALF });
		}
	}

	const maxX = Math.max(...nodes.map((n) => n.x));
	const maxLines = Math.max(...nodes.filter((n) => n.y === yOf(gens[gens.length - 1])).map((n) => n.lines.length));
	return {
		width: maxX + 90,
		height: yOf(gens[gens.length - 1]) + HALF + 14 + maxLines * 14,
		// Generation numbers only once there are two: a lone "I" beside one person reads as a stray mark.
		gens: gens.length > 1 ? gens.map((g, i) => ({ y: yOf(g), label: ROMAN[i] ?? String(i + 1) })) : [],
		// reading order, so the Tab key walks the tree generation by generation, left to right
		nodes: [...nodes].sort((a, b) => a.y - b.y || a.x - b.x),
		segs
	};
}

/** Household profiles as relatives of the founder: the rows "fill from household" adds. */
export function fromHousehold(
	profiles: { slug: string; relationship: string | null; sex_at_birth: Sex | null }[],
	onScreen: string,
	linked: Set<string>
): { relationship: string; sex_at_birth: Sex | null; linked_profile: string }[] {
	const code = (rel: string, sex: Sex | null): string | null => {
		if (rel === 'partner') return 'SPS';
		if (rel === 'child') return sex === 'female' ? 'DAU' : sex === 'male' ? 'SON' : 'CHILD';
		if (rel === 'parent') return sex === 'female' ? 'MTH' : sex === 'male' ? 'FTH' : 'PRN';
		if (rel === 'sibling') return sex === 'female' ? 'SIS' : sex === 'male' ? 'BRO' : 'SIB';
		return null;
	};
	return profiles
		.filter((p) => p.slug !== onScreen && !linked.has(p.slug))
		.map((p) => ({ relationship: code(p.relationship ?? '', p.sex_at_birth), sex_at_birth: p.sex_at_birth, linked_profile: p.slug }))
		.filter((r): r is { relationship: string; sex_at_birth: Sex | null; linked_profile: string } => r.relationship !== null);
}

/**
 * Adds every row, one after another, and carries on past a row the server refuses: a household profile
 * can already be linked from a relative this reader may not see, and that one refusal must not keep the
 * others out. Returns the first error, or undefined when every row went in.
 */
export async function addEach<T>(rows: T[], add: (row: T) => Promise<unknown>): Promise<unknown> {
	let failed: unknown;
	for (const r of rows) {
		try {
			await add(r);
		} catch (e) {
			failed ??= e;
		}
	}
	return failed;
}


/** Whether a profile grant allows editing explicit parent_of edges (matches server check_edge_graph_visibility). */
export function canEditParentLinks(profile: { role: string; scopes: readonly string[]; break_glass?: boolean }): boolean {
	return (
		['owner', 'guardian', 'caregiver'].includes(profile.role) &&
		!profile.break_glass &&
		profile.scopes.includes('read:records') &&
		profile.scopes.includes('read:sensitive')
	);
}

export interface ParentLinkSession {
	edgeId: string | null;
	edgeNeedsSuccessor: boolean;
	confirmedParentOf: string;
	committedMemberKey: string | null;
}

/** Outgoing parent_of edges for one relative, in server order. */
export function parentLinksFor(edges: readonly PedigreeEdge[], memberId: string): PedigreeEdge[] {
	return edges.filter((x) => x.from_id === memberId && x.relationship === 'parent_of');
}

/**
 * Switch a parent-link editing session to a specific existing edge (by id) or to new-link mode ('').
 * Returns the target selector value ('', '__self__', or a relative id).
 */
export function selectParentLink(
	session: ParentLinkSession,
	memberEdges: readonly PedigreeEdge[],
	selectedEdgeId: string,
	memberSuperseded = false
): string {
	const edge = selectedEdgeId ? (memberEdges.find((x) => x.id === selectedEdgeId) ?? null) : null;
	const target = edge ? (edge.to_id ?? '__self__') : '';
	session.edgeId = edge?.id ?? null;
	session.edgeNeedsSuccessor = edge !== null && memberSuperseded;
	session.confirmedParentOf = target;
	return target;
}

export interface SaveMemberAndLinkOps<M extends { id: string }> {
	createMember: () => Promise<M>;
	updateMember: (id: string) => Promise<M>;
	listEdges: () => Promise<PedigreeEdge[]>;
	createEdge: (fromId: string, toId: string | null) => Promise<PedigreeEdge>;
	updateEdge: (edgeId: string, fromId: string, toId: string | null) => Promise<PedigreeEdge>;
	deleteEdge: (edgeId: string) => Promise<unknown>;
	onMemberSaved?: (member: M) => void;
	/**
	 * The current edges, each time they were listed after a member save, for the member `memberId`.
	 * `null` when that list could not be read: the edges the caller holds may then be two saves old.
	 */
	onEdgesListed?: (fresh: PedigreeEdge[] | null, memberId: string) => void;
	onConflict?: () => void;
}

/** The parent-link state the family drawer keeps for the relative it edits. */
export interface ParentLinkDraft {
	memberEdges: PedigreeEdge[];
	selectedEdgeId: string;
	initialMemberId: string | null;
	addingLink: boolean;
	linkSession: ParentLinkSession;
}

/**
 * Point the drawer's link choices at the member as it now stands: its current parent_of edges, the
 * tracked edge selected (none in new-link mode), and the member id those edges belong to. Every member
 * save gives the member's edges new ids, so choices read when the drawer opened no longer resolve once
 * a save went through and its link write failed. The pending target (`parent_of`) is left alone.
 * `fresh` is null when the edges could not be read: the drawer then offers no existing link until it
 * reloads, because a pick of an id from before the last member save might not resolve any more.
 */
export function reconcileParentLinks(d: ParentLinkDraft, fresh: readonly PedigreeEdge[] | null, memberId: string): void {
	d.memberEdges = fresh ? parentLinksFor(fresh, memberId) : [];
	d.selectedEdgeId = d.linkSession.edgeId ?? '';
	d.initialMemberId = memberId;
	d.addingLink = d.selectedEdgeId === '' && d.memberEdges.length > 0;
}

/**
 * The drawer's parent-link selector: track `edgeId` (or new-link mode for '') and return the target the
 * drawer's "parent of" box then shows. `editingId` is the member as the drawer last saved it: when it is
 * not the member the link choices were read for, the picked edge is followed to its successor on save.
 */
export function pickParentLink(d: ParentLinkDraft & { parent_of: string }, editingId: string | null, edgeId: string): string {
	d.selectedEdgeId = edgeId;
	d.addingLink = edgeId === '' && d.memberEdges.length > 0;
	const superseded = editingId !== null && d.initialMemberId !== null && editingId !== d.initialMemberId;
	d.parent_of = selectParentLink(d.linkSession, d.memberEdges, edgeId, superseded);
	return d.parent_of;
}

/**
 * Save a family member and reconcile its tracked parent_of link.
 * Retains pending link intent across retries after a member commit without resubmitting the member
 * PUT, and follows the edited edge's id via `supersedes` so multi-child parents never alter a sibling link.
 */
export async function saveMemberAndParentLink<M extends { id: string }>(
	session: ParentLinkSession,
	editing: M | null,
	memberKey: string,
	wantParentOf: string,
	ops: SaveMemberAndLinkOps<M>
): Promise<M> {
	let saved: M;
	let memberUpdated = false;
	if (!editing || session.committedMemberKey !== memberKey) {
		// Resolve any pending edge successor before issuing another member PUT, so a second PUT
		// never orphans the intermediate edge ID out of the current-only edge list.
		if (editing && session.edgeId !== null && session.edgeNeedsSuccessor) {
			const fresh = await ops.listEdges();
			const cur = fresh.find((x) => x.supersedes === session.edgeId && x.from_id === editing.id && x.relationship === 'parent_of');
			if (!cur) {
				ops.onConflict?.();
				throw new Error('Parent link changed concurrently; refreshed pedigree.');
			}
			session.edgeId = cur.id;
			session.edgeNeedsSuccessor = false;
			ops.onEdgesListed?.(fresh, editing.id);
		}
		const hadMember = !!editing;
		saved = editing ? await ops.updateMember(editing.id) : await ops.createMember();
		memberUpdated = hadMember;
		session.committedMemberKey = memberKey;
		if (hadMember && session.edgeId !== null) {
			session.edgeNeedsSuccessor = true;
		}
		ops.onMemberSaved?.(saved);
	} else {
		saved = editing;
	}

	if (wantParentOf === session.confirmedParentOf) return saved;

	if (session.edgeId !== null) {
		const fresh = await ops.listEdges();
		const cur = session.edgeNeedsSuccessor
			? fresh.find((x) => x.supersedes === session.edgeId && x.from_id === saved.id && x.relationship === 'parent_of')
			: fresh.find((x) => x.id === session.edgeId && x.from_id === saved.id && x.relationship === 'parent_of');
		if (!cur) {
			ops.onConflict?.();
			throw new Error('Parent link changed concurrently; refreshed pedigree.');
		}
		session.edgeId = cur.id;
		session.edgeNeedsSuccessor = false;
		ops.onEdgesListed?.(fresh, saved.id);
		if (!wantParentOf) {
			await ops.deleteEdge(cur.id);
			session.edgeId = null;
			session.confirmedParentOf = '';
		} else {
			const toId = wantParentOf === '__self__' ? null : wantParentOf;
			const updated = await ops.updateEdge(cur.id, saved.id, toId);
			session.edgeId = updated.id;
			session.confirmedParentOf = wantParentOf;
		}
	} else if (wantParentOf) {
		// the member save just gave the existing links new ids: hand them back before the create can fail.
		// Best effort: a failed read must not stop the create the caller asked for. It is still reported
		// (as null), so the caller stops offering link ids that a second member save would leave unresolvable,
		// and it is the error the save ends with when the create fails too.
		let readFailure: { error: unknown } | undefined;
		if (memberUpdated) {
			const fresh = await ops.listEdges().catch((error: unknown) => {
				readFailure = { error };
				return null;
			});
			ops.onEdgesListed?.(fresh, saved.id);
		}
		const toId = wantParentOf === '__self__' ? null : wantParentOf;
		const created = await ops.createEdge(saved.id, toId).catch((error: unknown) => {
			throw readFailure ? readFailure.error : error;
		});
		session.edgeId = created.id;
		session.edgeNeedsSuccessor = false;
		session.confirmedParentOf = wantParentOf;
	}
	return saved;
}
