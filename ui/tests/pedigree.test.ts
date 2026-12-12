// The pedigree drawing (v0.3 family history): three generations placed in rows, couples and sibships
// joined, and the name toggle that leaves no name anywhere in the drawing's text.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { abbreviations, onsetLimit, onsetTooOld, serverToday, addEach, asksSex, conditionLabel, detailHint, detailMissing, fromHousehold, impliedSex, layout, needsDetail, patternWho, canEditParentLinks, parentLinksFor,
	pickParentLink, reconcileParentLinks, saveMemberAndParentLink,
	selectParentLink, sexOnRelChange, type ParentLinkDraft, type PedigreeEdge, type Words } from '../src/lib/logic/pedigree.ts';
import type { Pedigree, PedigreeNode } from '../src/lib/api/family.ts';

const words: Words = {
	proband: 'this profile',
	masked: 'records not visible',
	died: (a) => (a == null ? '†' : `† ${a}`),
	more: (n) => `+${n} more`
};

function node(over: Partial<PedigreeNode> & Pick<PedigreeNode, 'id' | 'relationship' | 'generation' | 'slot'>): PedigreeNode {
	return {
		label: { en: over.relationship.toLowerCase(), es: over.relationship.toLowerCase() },
		side: 'own',
		degree: 1,
		union: null,
		child_of: null,
		sex_at_birth: null,
		name: null,
		age: null,
		deceased: false,
		death_age: null,
		conditions: [],
		linked: false,
		masked: false,
		src: 'src_demo',
		...over
	};
}

const mi = { kind: 'mi', text: null, en: 'heart attack', es: 'infarto de miocardio', short_en: 'MI', short_es: 'IAM', group: 'cardiovascular', onset_age: 52, onset_approx: false };

const rivera: Pedigree = {
	profile: { slug: 'alex', name: 'Alex Rivera', sex_at_birth: 'male', age: 47, deceased: false, slot: 25, union: 'self', child_of: 'parents' },
	as_of: '2026-11-10',
	rules: 'relationships.yaml 0.1.0, conditions.yaml 0.1.0',
	nodes: [
		node({ id: 'f', relationship: 'FTH', label: { en: 'father', es: 'padre' }, generation: -1, slot: 15, union: 'parents', sex_at_birth: 'male', deceased: true, death_age: 64, conditions: [mi] }),
		node({ id: 'm', relationship: 'MTH', label: { en: 'mother', es: 'madre' }, generation: -1, slot: 35, union: 'parents', sex_at_birth: 'female', name: 'Carmen Ortega', age: 71, linked: true }),
		node({ id: 's', relationship: 'SIS', label: { en: 'sister', es: 'hermana' }, generation: 0, slot: 14, child_of: 'parents', sex_at_birth: 'female', age: 44 }),
		node({ id: 'p', relationship: 'SPS', label: { en: 'spouse or partner', es: 'pareja' }, generation: 0, slot: 45, union: 'self', child_of: 'inlaws', sex_at_birth: 'female', name: 'Sam Rivera', linked: true }),
		node({ id: 'd', relationship: 'DAU', label: { en: 'daughter', es: 'hija' }, generation: 1, slot: 35, child_of: 'self', sex_at_birth: 'female', name: 'Lucía Rivera', age: 9, linked: true }),
		node({ id: 'fl', relationship: 'FTHINLAW', label: { en: 'father-in-law', es: 'suegro' }, generation: -1, slot: 60, union: 'inlaws', sex_at_birth: 'male' })
	]
};
const NAMES = ['Alex', 'Rivera', 'Carmen', 'Ortega', 'Sam', 'Lucía'];

const texts = (l: ReturnType<typeof layout>) => l.nodes.flatMap((n) => [...n.lines, n.title]).concat(l.gens.map((g) => g.label));

test('three generations in three rows, the proband under the parents and the child under the couple', () => {
	const l = layout(rivera, 'en', false, words);
	assert.deepEqual(l.gens.map((g) => g.label), ['I', 'II', 'III']);
	const ys = new Set(l.nodes.map((n) => n.y));
	assert.equal(ys.size, 3);
	const at = (id: string | null) => l.nodes.find((n) => n.id === id)!;
	const [f, m, me, sam, lucia] = [at('f'), at('m'), at(null), at('p'), at('d')];
	assert.ok(f.y < me.y && me.y < lucia.y);
	assert.equal(me.x, (f.x + m.x) / 2, 'the proband hangs from the middle of the parents');
	assert.equal(lucia.x, (me.x + sam.x) / 2, 'the daughter hangs from the middle of the couple');
	// the couple line between the parents, and a vertical line down to each child
	assert.ok(l.segs.some((s) => s.y1 === f.y && s.y2 === f.y && s.x1 === f.x + 18 && s.x2 === m.x - 18));
	assert.ok(l.segs.some((s) => s.x1 === lucia.x && s.x2 === lucia.x && s.y2 === lucia.y - 18));
	// symbols: deceased and affected father, proband marked
	assert.ok(f.deceased && f.affected && f.lines.includes('† 64') && f.lines.includes('MI 52'));
	assert.ok(me.proband && !m.affected);
	// nobody overlaps inside a row
	for (const a of l.nodes) for (const b of l.nodes) if (a !== b && a.y === b.y) assert.ok(Math.abs(a.x - b.x) >= 120, `${a.id} ${b.id}`);
});

test('the nodes come in reading order, generation by generation and left to right, for the Tab key', () => {
	const l = layout(rivera, 'en', false, words);
	for (let i = 1; i < l.nodes.length; i++) {
		const [a, b] = [l.nodes[i - 1], l.nodes[i]];
		assert.ok(a.y < b.y || (a.y === b.y && a.x < b.x), `${a.id} before ${b.id}`);
	}
});

test('a single parent drawn: the line to the children starts under their text', () => {
	const one: Pedigree = { ...rivera, nodes: rivera.nodes.filter((n) => n.id !== 'm') };
	const l = layout(one, 'en', false, words);
	const f = l.nodes.find((n) => n.id === 'f')!;
	const drop = l.segs.find((s) => s.x1 === f.x && s.x2 === f.x)!;
	assert.equal(drop.y1, f.y + 36 + (f.lines.length - 1) * 14 + 6);
});

test('names show when asked, and the toggle removes every name from the drawing text', () => {
	const shown = texts(layout(rivera, 'en', false, words)).join('\n');
	assert.ok(shown.includes('Carmen Ortega') && shown.includes('Alex Rivera') && shown.includes('Lucía Rivera'));
	const hidden = texts(layout(rivera, 'es', true, words));
	for (const name of NAMES) assert.ok(!hidden.some((t) => t.includes(name)), `${name} still in ${JSON.stringify(hidden)}`);
	assert.ok(hidden.includes('madre') && hidden.includes('this profile'));
});

test('a relative linked to a profile the viewer cannot read shows no conditions or years', () => {
	const masked: Pedigree = { ...rivera, nodes: [node({ id: 'm', relationship: 'MTH', generation: -1, slot: 35, union: 'parents', masked: true, linked: true })] };
	const m = layout(masked, 'en', false, words).nodes.find((n) => n.id === 'm')!;
	assert.deepEqual(m.lines, ['mth', 'records not visible']);
	assert.equal(m.affected, false);
});

test('fill from household turns the founder household into relatives once', () => {
	const rows = fromHousehold(
		[
			{ slug: 'alex', relationship: 'self', sex_at_birth: 'male' },
			{ slug: 'sam', relationship: 'partner', sex_at_birth: 'female' },
			{ slug: 'lucia', relationship: 'child', sex_at_birth: 'female' },
			{ slug: 'carmen', relationship: 'parent', sex_at_birth: 'female' },
			{ slug: 'marta', relationship: 'other', sex_at_birth: null }
		],
		'alex',
		new Set(['sam'])
	);
	assert.deepEqual(rows.map((r) => [r.relationship, r.linked_profile]), [['DAU', 'lucia'], ['MTH', 'carmen']]);
});

test('fill from household places a sister or brother as a sibling of the founder', () => {
	const rows = fromHousehold(
		[
			{ slug: 'alex', relationship: 'self', sex_at_birth: 'male' },
			{ slug: 'marta', relationship: 'sibling', sex_at_birth: 'female' },
			{ slug: 'pablo', relationship: 'sibling', sex_at_birth: 'male' },
			{ slug: 'noa', relationship: 'sibling', sex_at_birth: null }
		],
		'alex',
		new Set()
	);
	assert.deepEqual(rows.map((r) => [r.relationship, r.linked_profile]), [['SIS', 'marta'], ['BRO', 'pablo'], ['SIB', 'noa']]);
});

test('fill from household: a refused row does not keep the later rows out', async () => {
	const sent: string[] = [];
	const refused = new Error('already linked');
	const failed = await addEach(['sam', 'lucia', 'carmen'], async (slug) => {
		if (slug === 'lucia') throw refused;
		sent.push(slug);
	});
	assert.deepEqual(sent, ['sam', 'carmen']);
	assert.equal(failed, refused);
	assert.equal(await addEach(['sam'], async () => {}), undefined);
});

test('a condition reads in the drawing language: IAM in es, MI in en', () => {
	for (const [lang, want, other] of [
		['es', 'IAM 52', 'MI 52'],
		['en', 'MI 52', 'IAM 52']
	] as const) {
		const f = layout(rivera, lang, false, words).nodes.find((n) => n.id === 'f')!;
		assert.ok(f.lines.includes(want) && !f.lines.includes(other), `${lang}: ${f.lines.join(' | ')}`);
		assert.ok(f.title.includes(lang === 'es' ? 'padre' : 'father'), `${lang}: ${f.title}`);
	}
});

// ---- the form says which condition, and asks the sex only when the relationship does not say it ----

const RELS = [
	{ code: 'FTH', sex: 'male' as const },
	{ code: 'MTH', sex: 'female' as const },
	{ code: 'SIB', sex: null },
	{ code: 'BRO', sex: 'male' as const },
	{ code: 'PCOUSN', sex: null }
];

test('a relationship that says the sex fills it, and one that does not leaves it to the person', () => {
	assert.equal(impliedSex(RELS, 'FTH'), 'male');
	assert.equal(impliedSex(RELS, 'MTH'), 'female');
	assert.equal(impliedSex(RELS, 'SIB'), null);
	assert.equal(impliedSex(RELS, 'PCOUSN'), null);
	assert.equal(impliedSex(RELS, 'XYZ'), null);
	// a new father is male before anyone answers, and the form does not ask
	assert.equal(sexOnRelChange(RELS, null, 'FTH', ''), 'male');
	assert.equal(asksSex(RELS, 'FTH', 'male'), false);
	// a sibling: the form asks, and keeps what the person picked
	assert.equal(asksSex(RELS, 'SIB', ''), true);
	assert.equal(sexOnRelChange(RELS, 'PCOUSN', 'SIB', 'female'), 'female');
	// a sibling picked as female who turns out a brother is male; a brother turned sibling is unanswered
	assert.equal(sexOnRelChange(RELS, 'SIB', 'BRO', 'female'), 'male');
	assert.equal(sexOnRelChange(RELS, 'BRO', 'SIB', 'male'), '');
	// a stored father of unknown sex (an import) shows the question, so an edit never changes it unseen
	assert.equal(asksSex(RELS, 'FTH', 'unknown'), true);
});

test('the detail is required where the kind says nothing without it, and optional elsewhere', () => {
	for (const k of ['other', 'cancer_other', 'hereditary_variant']) assert.equal(needsDetail(k), true, k);
	for (const k of ['mi', 'cancer_breast', 't2d']) assert.equal(needsDetail(k), false, k);
	assert.equal(detailHint('cancer_other'), 'fam_cond_which_cancer');
	assert.equal(detailHint('hereditary_variant'), 'fam_cond_which_gene');
	assert.equal(detailHint('other'), 'fam_cond_text');
	assert.equal(detailHint('cancer_breast'), 'fam_cond_detail');
});

test('a condition reads with its detail: the kind first, then which one', () => {
	assert.equal(conditionLabel('cancer (other site)', 'cancer_other', 'lung'), 'cancer (other site): lung');
	assert.equal(conditionLabel('known hereditary gene variant', 'hereditary_variant', ' BRCA2 '), 'known hereditary gene variant: BRCA2');
	// "other" is its text alone, and a condition without a detail is its name
	assert.equal(conditionLabel('other condition', 'other', 'migraine'), 'migraine');
	assert.equal(conditionLabel('heart attack', 'mi', null), 'heart attack');
	assert.equal(conditionLabel('heart attack', 'mi', '  '), 'heart attack');

	const lung = { kind: 'cancer_other', text: 'lung', en: 'cancer (other site)', es: 'cáncer (otra localización)', short_en: 'cancer', short_es: 'cáncer', group: 'cancer', onset_age: 61, onset_approx: true };
	const brca = { kind: 'hereditary_variant', text: 'BRCA2', en: 'known hereditary gene variant', es: 'variante genética hereditaria conocida', short_en: 'gene variant', short_es: 'variante gen.', group: 'other', onset_age: null, onset_approx: false };
	const ped: Pedigree = { ...rivera, nodes: [node({ id: 'g', relationship: 'MTH', label: { en: 'mother', es: 'madre' }, generation: -1, slot: 35, sex_at_birth: 'female', conditions: [lung, brca] as PedigreeNode['conditions'] })] };
	for (const [lang, line, title] of [
		['en', 'cancer: lung ~61', 'cancer (other site): lung (~61)'],
		['es', 'cáncer: lung ~61', 'cáncer (otra localización): lung (~61)']
	] as const) {
		const g = layout(ped, lang, false, words).nodes.find((n) => n.id === 'g')!;
		assert.ok(g.lines.includes(line), `${lang}: ${g.lines.join(' | ')}`);
		assert.ok(g.title.includes(title) && g.title.includes(': BRCA2'), `${lang}: ${g.title}`);
	}
});

test('a required detail that only repeats the kind name is still missing', () => {
	const names = ['cancer (other site)', 'cáncer (otra localización)', 'cancer', 'cáncer'];
	assert.equal(detailMissing('cancer_other', ' Cancer ', names), true);
	assert.equal(detailMissing('cancer_other', 'cáncer (otra localización)', names), true);
	assert.equal(detailMissing('cancer_other', '', names), true);
	assert.equal(detailMissing('cancer_other', 'lung', names), false);
	// typed or imported without its accents, it is still only the name
	assert.equal(detailMissing('cancer_other', 'cancer (otra localizacion)', names), true);
	// a kind that needs no detail never lacks one
	assert.equal(detailMissing('cancer_breast', 'Breast cancer', ['breast cancer']), false);
});

test('a pattern names only the details of the conditions that fire it', () => {
	// the father's stroke at 80 is not a young-onset stroke: the mother's stroke at 50 puts the kind in
	// the pattern, and its hits say which relative each kind came from
	// and the father's own stroke at 52 fires it beside his stroke at 80
	const nodes = [
		{ id: 'm', conditions: [{ kind: 'stroke', text: 'ischaemic', onset_age: 50 }] },
		{ id: 'f', conditions: [{ kind: 'mi', text: null, onset_age: 50 }, { kind: 'stroke', text: 'cardioembolic', onset_age: 52 }, { kind: 'stroke', text: 'lacunar', onset_age: 80 }] }
	];
	const rel = (c: string) => ({ MTH: 'mother', FTH: 'father' })[c] ?? c;
	const hits = [
		{ member: 'f', kind: 'mi', onset_age: 50 },
		{ member: 'f', kind: 'stroke', onset_age: 52 },
		{ member: 'm', kind: 'stroke', onset_age: 50 }
	];
	const p = { members: ['f', 'm'], rel: ['FTH', 'MTH'], kinds: ['mi', 'stroke'], hits };
	assert.equal(patternWho(p, nodes, rel, (k) => k), 'father · mother · mi · stroke (ischaemic, cardioembolic)');
});

test('an imported text that only repeats the kind name shows the name once', () => {
	// a portal sends the breast cancer code with the text "Breast cancer": the importer keeps that text
	const names = ['breast cancer', 'cáncer de mama', 'Brustkrebs', 'breast ca.', 'ca. mama'];
	assert.equal(conditionLabel('breast cancer', 'cancer_breast', 'Breast cancer', names), 'breast cancer');
	assert.equal(conditionLabel('cáncer de mama', 'cancer_breast', ' BREAST CANCER ', names), 'cáncer de mama');
	assert.equal(conditionLabel('cáncer de mama', 'cancer_breast', 'triple negative', names), 'cáncer de mama: triple negative');
	// a text with no accents repeats the name too
	assert.equal(conditionLabel('cáncer de mama', 'cancer_breast', 'cancer de mama', names), 'cáncer de mama');

	const imported = { kind: 'cancer_breast', text: 'Breast cancer', en: 'breast cancer', es: 'cáncer de mama', short_en: 'breast ca.', short_es: 'ca. mama', group: 'cancer', onset_age: 44, onset_approx: false };
	const ped: Pedigree = { ...rivera, nodes: [node({ id: 'g', relationship: 'MTH', label: { en: 'mother', es: 'madre' }, generation: -1, slot: 35, sex_at_birth: 'female', conditions: [imported] as PedigreeNode['conditions'] })] };
	for (const [lang, line, title] of [
		['en', 'breast ca. 44', 'breast cancer (44)'],
		['es', 'ca. mama 44', 'cáncer de mama (44)']
	] as const) {
		const g = layout(ped, lang, false, words).nodes.find((n) => n.id === 'g')!;
		assert.ok(g.lines.includes(line), `${lang}: ${g.lines.join(' | ')}`);
		assert.ok(g.title.includes(title) && !/Breast cancer/.test(g.title), `${lang}: ${g.title}`);
	}
	const rel = (c: string) => ({ MTH: 'mother' })[c] ?? c;
	const kind = (k: string) => ({ cancer_breast: 'breast ca.' })[k] ?? k;
	assert.equal(patternWho({ members: ['g'], rel: ['MTH'], kinds: ['cancer_breast'] }, ped.nodes, rel, kind), 'mother · breast ca.');
});

test('a pattern names the detail of the conditions it rests on, and only those', () => {
	const nodes = [
		{ id: 'm', conditions: [{ kind: 'hereditary_variant', text: 'BRCA2' }, { kind: 't2d', text: 'LADA' }] },
		{ id: 'a', conditions: [{ kind: 'hereditary_variant', text: 'BRCA2' }] },
		{ id: 'f', conditions: [{ kind: 'mi', text: null }] }
	];
	const rel = (c: string) => ({ MTH: 'mother', MAUNT: 'maternal aunt', FTH: 'father' })[c] ?? c;
	const kind = (k: string) => ({ hereditary_variant: 'gene variant', mi: 'MI' })[k] ?? k;
	assert.equal(patternWho({ members: ['m', 'a'], rel: ['MTH', 'MAUNT'], kinds: ['hereditary_variant'] }, nodes, rel, kind), 'mother · maternal aunt · gene variant (BRCA2)');
	assert.equal(patternWho({ members: ['f'], rel: ['FTH'], kinds: ['mi'] }, nodes, rel, kind), 'father · MI');
});

test('explicit parent_of edges render deeper ancestor generations with couple and drop lines', () => {
	const ped = {
		...rivera,
		nodes: [
			node({ id: 'fth', relationship: 'FTH', label: { en: 'father', es: 'padre' }, generation: -1, slot: 15, union: 'parents', child_of: 'pgp', sex_at_birth: 'male' }),
			node({ id: 'pgpa', relationship: 'PGRFTH', label: { en: 'paternal grandfather', es: 'abuelo paterno' }, generation: -2, slot: 10, union: 'pgp', child_of: null, sex_at_birth: 'male' }),
			node({ id: 'ggpa', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -3, slot: 6, union: null, child_of: null, sex_at_birth: 'male' }),
			node({ id: 'ggma', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -3, slot: 14, union: null, child_of: null, sex_at_birth: 'female' }),
			node({ id: 'gggpa', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -4, slot: 2, union: null, child_of: null, sex_at_birth: 'male' })
		],
		edges: [
			{ id: 'e1', from_id: 'ggpa', to_id: 'pgpa', relationship: 'parent_of' },
			{ id: 'e2', from_id: 'ggma', to_id: 'pgpa', relationship: 'parent_of' },
			{ id: 'e3', from_id: 'gggpa', to_id: 'ggpa', relationship: 'parent_of' }
		]
	};
	const l = layout(ped, 'en', true, words);
	assert.deepEqual(
		l.gens.map((g) => g.label),
		['I', 'II', 'III', 'IV', 'V']
	);
	const gggpa = l.nodes.find((n) => n.id === 'gggpa')!;
	const ggpa = l.nodes.find((n) => n.id === 'ggpa')!;
	const ggma = l.nodes.find((n) => n.id === 'ggma')!;
	const pgpa = l.nodes.find((n) => n.id === 'pgpa')!;
	assert.ok(gggpa.y < ggpa.y && ggpa.y === ggma.y && ggpa.y < pgpa.y);
	// Couple bar between ggpa and ggma at generation -3
	assert.ok(l.segs.some((s) => s.y1 === ggpa.y && s.y2 === ggpa.y && s.x1 < s.x2));
	// Vertical drop into pgpa and ggpa
	assert.ok(l.segs.some((s) => s.x1 === pgpa.x && s.x2 === pgpa.x && s.y2 === pgpa.y - 18));
	assert.ok(l.segs.some((s) => s.x1 === ggpa.x && s.x2 === ggpa.x && s.y2 === ggpa.y - 18));
});


test('conflicting explicit parent_of suppresses the catalog child_of connector', () => {
	const ped = {
		...rivera,
		nodes: [
			node({ id: 'fth', relationship: 'FTH', label: { en: 'father', es: 'padre' }, generation: -1, slot: 15, union: 'parents', child_of: 'pgp', sex_at_birth: 'male' }),
			node({ id: 'pgpa', relationship: 'PGRFTH', label: { en: 'paternal grandfather', es: 'abuelo paterno' }, generation: -2, slot: 10, union: 'pgp', child_of: null, sex_at_birth: 'male' }),
			node({ id: 'other', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -2, slot: 24, union: null, child_of: null, sex_at_birth: 'male' })
		],
		edges: [{ id: 'e1', from_id: 'other', to_id: 'fth', relationship: 'parent_of' }]
	};
	const l = layout(ped, 'en', true, words);
	const pgpa = l.nodes.find((n) => n.id === 'pgpa')!;
	const other = l.nodes.find((n) => n.id === 'other')!;
	const fth = l.nodes.find((n) => n.id === 'fth')!;
	const barY = fth.y - 18 - 22;
	// Explicit parent has a vertical drop to fth's bar; conflicting catalog parent does not.
	assert.ok(l.segs.some((s) => s.x1 === other.x && s.x2 === other.x && s.y2 === barY));
	assert.ok(!l.segs.some((s) => s.x1 === pgpa.x && s.x2 === pgpa.x && s.y2 === barY));

	// Agreeing explicit parent does not duplicate the catalog connector.
	const agreed = layout({ ...ped, edges: [{ id: 'e2', from_id: 'pgpa', to_id: 'fth', relationship: 'parent_of' }] }, 'en', true, words);
	const pgpa2 = agreed.nodes.find((n) => n.id === 'pgpa')!;
	const fth2 = agreed.nodes.find((n) => n.id === 'fth')!;
	const barY2 = fth2.y - 18 - 22;
	assert.equal(agreed.segs.filter((s) => s.x1 === pgpa2.x && s.x2 === pgpa2.x && s.y2 === barY2).length, 1);
});

test('three explicit parents on the same row each get an individual drop instead of a couple bar', () => {
	const ped = {
		...rivera,
		nodes: [
			node({ id: 'pgpa', relationship: 'PGRFTH', label: { en: 'paternal grandfather', es: 'abuelo paterno' }, generation: -2, slot: 10, union: 'pgp', child_of: null, sex_at_birth: 'male' }),
			node({ id: 'p1', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -3, slot: 4, union: null, child_of: null, sex_at_birth: 'male' }),
			node({ id: 'p2', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -3, slot: 10, union: null, child_of: null, sex_at_birth: 'female' }),
			node({ id: 'p3', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -3, slot: 16, union: null, child_of: null, sex_at_birth: 'female' })
		],
		edges: [
			{ id: 'e1', from_id: 'p1', to_id: 'pgpa', relationship: 'parent_of' },
			{ id: 'e2', from_id: 'p2', to_id: 'pgpa', relationship: 'parent_of' },
			{ id: 'e3', from_id: 'p3', to_id: 'pgpa', relationship: 'parent_of' }
		]
	};
	const l = layout(ped, 'en', true, words);
	const p1 = l.nodes.find((n) => n.id === 'p1')!;
	const p2 = l.nodes.find((n) => n.id === 'p2')!;
	const p3 = l.nodes.find((n) => n.id === 'p3')!;
	const pgpa = l.nodes.find((n) => n.id === 'pgpa')!;
	const barY = pgpa.y - 18 - 22;
	// No horizontal couple bar across the row at p1.y.
	assert.ok(!l.segs.some((s) => s.y1 === p1.y && s.y2 === p1.y && s.x1 < s.x2));
	// Each of the three parents has its own drop line to barY.
	for (const p of [p1, p2, p3]) {
		assert.ok(l.segs.some((s) => s.x1 === p.x && s.x2 === p.x && s.y1 > p.y && s.y2 === barY));
	}
	// Single drop from barY to pgpa.
	assert.equal(l.segs.filter((s) => s.x1 === pgpa.x && s.x2 === pgpa.x && s.y1 === barY && s.y2 === pgpa.y - 18).length, 1);
});


test('saveMemberAndParentLink retries unfinished edge deletion without re-PUTting member and follows supersedes', async () => {
	const session = { edgeId: 'e-ab', edgeNeedsSuccessor: false, confirmedParentOf: 'B', committedMemberKey: null };
	let editing: { id: string } | null = { id: 'A' };
	let memberPuts = 0;
	let listCalls = 0;
	const deleted: string[] = [];

	const ops = {
		createMember: async () => ({ id: 'unused' }),
		updateMember: async () => {
			memberPuts++;
			return { id: 'A2' };
		},
		listEdges: async () => {
			listCalls++;
			if (listCalls === 1) throw new Error('temporary network error');
			// Sibling edge A2->C sorts before A2->B; lookup must follow supersedes === 'e-ab'.
			return [
				{ id: 'e-ac-2', from_id: 'A2', to_id: 'C', relationship: 'parent_of', supersedes: 'e-ac' },
				{ id: 'e-ab-2', from_id: 'A2', to_id: 'B', relationship: 'parent_of', supersedes: 'e-ab' }
			];
		},
		createEdge: async () => { throw new Error('unexpected create'); },
		updateEdge: async () => { throw new Error('unexpected update'); },
		deleteEdge: async (edgeId: string) => { deleted.push(edgeId); },
		onMemberSaved: (m: { id: string }) => { editing = m; }
	};

	// First attempt: member PUT succeeds (A -> A2), follow-up listEdges fails.
	await assert.rejects(() => saveMemberAndParentLink(session, editing, '{"n":"A"}', '', ops), /temporary network error/);
	assert.equal(memberPuts, 1);
	assert.equal(editing?.id, 'A2');
	assert.deepEqual(deleted, []);

	// Retry: must NOT resubmit member PUT, and must delete e-ab-2 (not e-ac-2).
	await saveMemberAndParentLink(session, editing, '{"n":"A"}', '', ops);
	assert.equal(memberPuts, 1);
	assert.deepEqual(deleted, ['e-ab-2']);
	assert.equal(session.edgeId, null);
	assert.equal(session.confirmedParentOf, '');
});

test('saveMemberAndParentLink reports a conflict instead of editing another child edge when successor is missing', async () => {
	const session = { edgeId: 'e-ab', edgeNeedsSuccessor: false, confirmedParentOf: 'B', committedMemberKey: null };
	let conflicted = 0;
	const deleted: string[] = [];

	await assert.rejects(
		() =>
			saveMemberAndParentLink(session, { id: 'A' }, '{"n":"A"}', '', {
				createMember: async () => ({ id: 'unused' }),
				updateMember: async () => ({ id: 'A2' }),
				listEdges: async () => [{ id: 'e-ac-2', from_id: 'A2', to_id: 'C', relationship: 'parent_of', supersedes: 'e-ac' }],
				createEdge: async () => { throw new Error('unexpected create'); },
				updateEdge: async () => { throw new Error('unexpected update'); },
				deleteEdge: async (id) => { deleted.push(id); },
				onConflict: () => { conflicted++; }
			}),
		/concurrently/
	);
	assert.equal(conflicted, 1);
	assert.deepEqual(deleted, []);
});

test('two member saves whose link writes fail leave link choices that a later pick can still resolve', async () => {
	// Rivera grandfather m1 links to two children. Each member save gives his edges new ids.
	const edgesByMember: Record<string, { id: string; from_id: string; to_id: string | null; relationship: string; supersedes?: string | null }[]> = {
		m1: [
			{ id: 'e1', from_id: 'm1', to_id: 'B', relationship: 'parent_of' },
			{ id: 'f1', from_id: 'm1', to_id: 'C', relationship: 'parent_of' }
		],
		m2: [
			{ id: 'e2', from_id: 'm2', to_id: 'B', relationship: 'parent_of', supersedes: 'e1' },
			{ id: 'f2', from_id: 'm2', to_id: 'C', relationship: 'parent_of', supersedes: 'f1' }
		],
		m3: [
			{ id: 'e3', from_id: 'm3', to_id: 'B', relationship: 'parent_of', supersedes: 'e2' },
			{ id: 'f3', from_id: 'm3', to_id: 'C', relationship: 'parent_of', supersedes: 'f2' }
		]
	};
	let current = 'm1';
	let updateFails = true;
	const updates: string[] = [];
	let conflicts = 0;
	let editing = { id: 'm1' };
	const session = { edgeId: 'e1' as string | null, edgeNeedsSuccessor: false, confirmedParentOf: 'B', committedMemberKey: null as string | null };
	// what the drawer holds: the state Pedigree.svelte keeps in its draft
	const drawer = { parent_of: 'B', memberEdges: parentLinksFor(edgesByMember.m1, 'm1'), selectedEdgeId: 'e1', initialMemberId: 'm1' as string | null, addingLink: false, linkSession: session };
	const ops = {
		createMember: async () => ({ id: 'unused' }),
		updateMember: async () => {
			current = current === 'm1' ? 'm2' : 'm3';
			return { id: current };
		},
		listEdges: async () => edgesByMember[current],
		createEdge: async () => { throw new Error('unexpected create'); },
		updateEdge: async (edgeId: string, from_id: string, to_id: string | null) => {
			if (updateFails) throw new Error('temporary network error');
			updates.push(`${edgeId}:${from_id}->${to_id}`);
			return { id: `${edgeId}-next`, from_id, to_id, relationship: 'parent_of' };
		},
		deleteEdge: async () => { throw new Error('unexpected delete'); },
		onMemberSaved: (m: { id: string }) => { editing = m; },
		onEdgesListed: (fresh: PedigreeEdge[] | null, memberId: string) => reconcileParentLinks(drawer, fresh, memberId),
		onConflict: () => { conflicts++; }
	};
	// the drawer's pick: the same helper Pedigree.svelte calls
	const pick = (edgeId: string, d: ParentLinkDraft & { parent_of: string } = drawer) => pickParentLink(d, editing.id, edgeId);

	// Save 1: member m1 -> m2 commits; moving the B link to D fails.
	await assert.rejects(() => saveMemberAndParentLink(session, editing, '{"n":"v1"}', 'D', ops), /temporary network error/);
	// Save 2 with another member change: m2 -> m3 commits; the link write fails again.
	await assert.rejects(() => saveMemberAndParentLink(session, editing, '{"n":"v2"}', 'D', ops), /temporary network error/);
	assert.equal(editing.id, 'm3');
	assert.deepEqual(drawer.memberEdges.map((e) => e.id), ['e3', 'f3']);
	assert.equal(drawer.selectedEdgeId, 'e3');
	assert.equal(drawer.initialMemberId, 'm3');
	assert.equal(drawer.addingLink, false);

	// Control: the choices read when the drawer opened no longer resolve after two member saves.
	const stale = { edgeId: null as string | null, edgeNeedsSuccessor: false, confirmedParentOf: '', committedMemberKey: '{"n":"v2"}' as string | null };
	const staleDrawer = { parent_of: 'B', memberEdges: parentLinksFor(edgesByMember.m1, 'm1'), selectedEdgeId: 'e1', initialMemberId: 'm1' as string | null, addingLink: false, linkSession: stale };
	pick('e1', staleDrawer);
	updateFails = false;
	await assert.rejects(() => saveMemberAndParentLink(stale, editing, '{"n":"v2"}', 'D', ops), /concurrently/);
	assert.equal(conflicts, 1);

	// The other link, then back to the first: each pick resolves against m3's current edges.
	assert.equal(pick('f3'), 'C');
	assert.equal(drawer.selectedEdgeId, 'f3');
	assert.equal(pick('e3'), 'B');
	await saveMemberAndParentLink(session, editing, '{"n":"v2"}', 'D', ops);
	assert.deepEqual(updates, ['e3:m3->D']);
	assert.equal(conflicts, 1);
	assert.equal(session.confirmedParentOf, 'D');
});

test('two member saves whose new-link writes fail leave link choices that a later pick can still resolve', async () => {
	// Rivera grandfather m1 links to child B. Each member save gives his edge a new id.
	const edgesByMember: Record<string, PedigreeEdge[]> = {
		m1: [{ id: 'e1', from_id: 'm1', to_id: 'B', relationship: 'parent_of' } as PedigreeEdge],
		m2: [{ id: 'e2', from_id: 'm2', to_id: 'B', relationship: 'parent_of', supersedes: 'e1' } as PedigreeEdge],
		m3: [{ id: 'e3', from_id: 'm3', to_id: 'B', relationship: 'parent_of', supersedes: 'e2' } as PedigreeEdge]
	};
	let current = 'm1';
	const updates: string[] = [];
	let creates = 0;
	let conflicts = 0;
	let editing = { id: 'm1' };
	const session = { edgeId: 'e1' as string | null, edgeNeedsSuccessor: false, confirmedParentOf: 'B', committedMemberKey: null as string | null };
	const drawer = { parent_of: 'B', memberEdges: parentLinksFor(edgesByMember.m1, 'm1'), selectedEdgeId: 'e1', initialMemberId: 'm1' as string | null, addingLink: false, linkSession: session };
	const ops = {
		createMember: async () => ({ id: 'unused' }),
		updateMember: async () => {
			current = current === 'm1' ? 'm2' : 'm3';
			return { id: current };
		},
		listEdges: async () => edgesByMember[current],
		createEdge: async () => {
			creates++;
			throw new Error('temporary network error');
		},
		updateEdge: async (edgeId: string, from_id: string, to_id: string | null) => {
			updates.push(`${edgeId}:${from_id}->${to_id}`);
			return { id: `${edgeId}-next`, from_id, to_id, relationship: 'parent_of' };
		},
		deleteEdge: async () => { throw new Error('unexpected delete'); },
		onMemberSaved: (m: { id: string }) => { editing = m; },
		onEdgesListed: (fresh: PedigreeEdge[] | null, memberId: string) => reconcileParentLinks(drawer, fresh, memberId),
		onConflict: () => { conflicts++; }
	};
	// the drawer's pick: the same helper Pedigree.svelte calls
	const pick = (edgeId: string) => pickParentLink(drawer, editing.id, edgeId);

	// "+ New link", then two saves with member changes: each member save commits, each link create fails.
	assert.equal(pick(''), '');
	assert.equal(drawer.addingLink, true);
	await assert.rejects(() => saveMemberAndParentLink(session, editing, '{"n":"v1"}', 'D', ops), /temporary network error/);
	await assert.rejects(() => saveMemberAndParentLink(session, editing, '{"n":"v2"}', 'D', ops), /temporary network error/);
	assert.equal(creates, 2);
	assert.equal(editing.id, 'm3');
	assert.deepEqual(drawer.memberEdges.map((e) => e.id), ['e3']);
	assert.equal(drawer.selectedEdgeId, '');
	assert.equal(drawer.initialMemberId, 'm3');
	assert.equal(drawer.addingLink, true);

	// Pick the existing link in the selector and move it to C: it resolves against m3's current edge.
	assert.equal(pick(drawer.memberEdges[0].id), 'B');
	await saveMemberAndParentLink(session, editing, '{"n":"v2"}', 'C', ops);
	assert.deepEqual(updates, ['e3:m3->C']);
	assert.equal(conflicts, 0);
	assert.equal(session.confirmedParentOf, 'C');
});

test('a failed edge read after a member save does not stop the new link create', async () => {
	const session = { edgeId: null as string | null, edgeNeedsSuccessor: false, confirmedParentOf: '', committedMemberKey: null as string | null };
	const created: string[] = [];
	const listed: (PedigreeEdge[] | null)[] = [];
	const saved = await saveMemberAndParentLink(session, { id: 'm1' }, '{"n":"v1"}', 'B', {
		createMember: async () => ({ id: 'unused' }),
		updateMember: async () => ({ id: 'm2' }),
		listEdges: async () => { throw new Error('temporary network error'); },
		createEdge: async (from_id: string, to_id: string | null) => {
			created.push(`${from_id}->${to_id}`);
			return { id: 'n1', from_id, to_id, relationship: 'parent_of' };
		},
		updateEdge: async () => { throw new Error('unexpected update'); },
		deleteEdge: async () => { throw new Error('unexpected delete'); },
		onEdgesListed: (fresh) => { listed.push(fresh); }
	});
	assert.equal(saved.id, 'm2');
	assert.deepEqual(created, ['m2->B']);
	assert.deepEqual(listed, [null]);
	assert.equal(session.edgeId, 'n1');
	assert.equal(session.confirmedParentOf, 'B');
});

test('when the edge read after a member save and the new link create both fail, the read failure is reported', async () => {
	const session = { edgeId: null as string | null, edgeNeedsSuccessor: false, confirmedParentOf: '', committedMemberKey: null as string | null };
	const created: string[] = [];
	const listed: (PedigreeEdge[] | null)[] = [];
	await assert.rejects(
		saveMemberAndParentLink(session, { id: 'm1' }, '{"n":"v1"}', 'B', {
			createMember: async () => ({ id: 'unused' }),
			updateMember: async () => ({ id: 'm2' }),
			listEdges: async () => { throw new Error('edge read failed'); },
			createEdge: async (from_id: string, to_id: string | null) => {
				created.push(`${from_id}->${to_id}`);
				throw new Error('link create failed');
			},
			updateEdge: async () => { throw new Error('unexpected update'); },
			deleteEdge: async () => { throw new Error('unexpected delete'); },
			onEdgesListed: (fresh) => { listed.push(fresh); }
		}),
		/edge read failed/
	);
	// the create was still tried, and the stale link choices were still dropped
	assert.deepEqual(created, ['m2->B']);
	assert.deepEqual(listed, [null]);
	assert.equal(session.edgeId, null);
	assert.equal(session.confirmedParentOf, '');
	assert.equal(session.committedMemberKey, '{"n":"v1"}');
});

test('two member saves whose edge reads and new-link writes all fail offer no link id that would not resolve', async () => {
	// Rivera grandfather m1 links to child B. Each member save gives his edge a new id.
	const edgesByMember: Record<string, PedigreeEdge[]> = {
		m1: [{ id: 'e1', from_id: 'm1', to_id: 'B', relationship: 'parent_of' } as PedigreeEdge],
		m2: [{ id: 'e2', from_id: 'm2', to_id: 'B', relationship: 'parent_of', supersedes: 'e1' } as PedigreeEdge],
		m3: [{ id: 'e3', from_id: 'm3', to_id: 'B', relationship: 'parent_of', supersedes: 'e2' } as PedigreeEdge]
	};
	let current = 'm1';
	let failing = true;
	const created: string[] = [];
	let conflicts = 0;
	let editing = { id: 'm1' };
	const session = { edgeId: 'e1' as string | null, edgeNeedsSuccessor: false, confirmedParentOf: 'B', committedMemberKey: null as string | null };
	const drawer = { parent_of: 'B', memberEdges: parentLinksFor(edgesByMember.m1, 'm1'), selectedEdgeId: 'e1', initialMemberId: 'm1' as string | null, addingLink: false, linkSession: session };
	const ops = {
		createMember: async () => ({ id: 'unused' }),
		updateMember: async () => {
			current = current === 'm1' ? 'm2' : 'm3';
			return { id: current };
		},
		listEdges: async () => {
			if (failing) throw new Error('temporary network error');
			return edgesByMember[current];
		},
		createEdge: async (from_id: string, to_id: string | null) => {
			if (failing) throw new Error('temporary network error');
			created.push(`${from_id}->${to_id}`);
			return { id: 'n1', from_id, to_id, relationship: 'parent_of' };
		},
		updateEdge: async () => { throw new Error('unexpected update'); },
		deleteEdge: async () => { throw new Error('unexpected delete'); },
		onMemberSaved: (m: { id: string }) => { editing = m; },
		onEdgesListed: (fresh: PedigreeEdge[] | null, memberId: string) => reconcileParentLinks(drawer, fresh, memberId),
		onConflict: () => { conflicts++; }
	};

	// "+ New link" to D, then two saves with member changes: every edge read and link create fails.
	pickParentLink(drawer, editing.id, '');
	drawer.parent_of = 'D';
	await assert.rejects(() => saveMemberAndParentLink(session, editing, '{"n":"v1"}', drawer.parent_of, ops), /temporary network error/);
	await assert.rejects(() => saveMemberAndParentLink(session, editing, '{"n":"v2"}', drawer.parent_of, ops), /temporary network error/);
	assert.equal(editing.id, 'm3');
	// The drawer no longer offers e1, which no read can lead to from m3; the pending target stays.
	assert.deepEqual(drawer.memberEdges, []);
	assert.equal(drawer.selectedEdgeId, '');
	assert.equal(drawer.addingLink, false);
	assert.equal(drawer.initialMemberId, 'm3');
	assert.equal(drawer.parent_of, 'D');

	// Control: picking the e1 read when the drawer opened ends in a conflict once the network is back.
	failing = false;
	const stale = { edgeId: null as string | null, edgeNeedsSuccessor: false, confirmedParentOf: '', committedMemberKey: '{"n":"v2"}' as string | null };
	const staleDrawer = { parent_of: 'D', memberEdges: parentLinksFor(edgesByMember.m1, 'm1'), selectedEdgeId: '', initialMemberId: 'm1' as string | null, addingLink: true, linkSession: stale };
	pickParentLink(staleDrawer, editing.id, 'e1');
	await assert.rejects(() => saveMemberAndParentLink(stale, editing, '{"n":"v2"}', 'C', ops), /concurrently/);
	assert.equal(conflicts, 1);

	// The retry sends only the pending link, from the member as it now stands.
	await saveMemberAndParentLink(session, editing, '{"n":"v2"}', drawer.parent_of, ops);
	assert.deepEqual(created, ['m3->D']);
	assert.equal(conflicts, 1);
	assert.equal(session.confirmedParentOf, 'D');
});

test('canEditParentLinks requires write role, read:records, read:sensitive, and no break-glass', () => {
	assert.equal(canEditParentLinks({ role: 'owner', scopes: ['read:records', 'read:sensitive'], break_glass: false }), true);
	assert.equal(canEditParentLinks({ role: 'caregiver', scopes: ['read:records', 'read:sensitive'], break_glass: false }), true);
	assert.equal(canEditParentLinks({ role: 'caregiver', scopes: ['read:records'], break_glass: false }), false);
	assert.equal(canEditParentLinks({ role: 'caregiver', scopes: ['read:records', 'read:sensitive'], break_glass: true }), false);
	assert.equal(canEditParentLinks({ role: 'viewer', scopes: ['read:records', 'read:sensitive'], break_glass: false }), false);
});

test('explicit connector separates from overlapping catalog connector on the same generation', () => {
	const ped = {
		...rivera,
		nodes: [
			...rivera.nodes,
			node({ id: 'alt', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -1, slot: -4, union: null, child_of: null, sex_at_birth: 'male' })
		],
		edges: [{ id: 'e-alt', from_id: 'alt', to_id: null, relationship: 'parent_of' }]
	};
	const l = layout(ped, 'en', true, words);
	const proband = l.nodes.find((n) => n.proband)!;
	const sis = l.nodes.find((n) => n.id === 's')!;
	const alt = l.nodes.find((n) => n.id === 'alt')!;
	const catalogBarY = proband.y - 18 - 22;
	const explicitBarY = proband.y - 18 - 12;

	// Sister stays on the catalog bar at catalogBarY; proband has no drop from catalogBarY.
	assert.ok(l.segs.some((s) => s.x1 === sis.x && s.x2 === sis.x && s.y1 === catalogBarY && s.y2 === sis.y - 18));
	assert.ok(!l.segs.some((s) => s.x1 === proband.x && s.x2 === proband.x && s.y1 === catalogBarY && s.y2 === proband.y - 18));

	// Explicit parent connector uses explicitBarY, separate from catalogBarY.
	assert.ok(l.segs.some((s) => s.x1 === alt.x && s.x2 === alt.x && s.y2 === explicitBarY));
	assert.ok(l.segs.some((s) => s.y1 === explicitBarY && s.y2 === explicitBarY && s.x1 === Math.min(alt.x, proband.x) && s.x2 === Math.max(alt.x, proband.x)));
	assert.ok(l.segs.some((s) => s.x1 === proband.x && s.x2 === proband.x && s.y1 === explicitBarY && s.y2 === proband.y - 18));
});

test('saveMemberAndParentLink preserves tracked edge across multiple member saves after listEdges fails', async () => {
	const session = { edgeId: 'e-ab-1', edgeNeedsSuccessor: false, confirmedParentOf: 'B', committedMemberKey: null };
	let editing: { id: string } | null = { id: 'A1' };
	let version = 1;
	let failFirstList = true;
	const deleted: string[] = [];

	// Server state: only current edges are returned by listEdges, with supersedes pointing to the prior version.
	let currentEdges = [
		{ id: 'e-ac-1', from_id: 'A1', to_id: 'C', relationship: 'parent_of', supersedes: null as string | null },
		{ id: 'e-ab-1', from_id: 'A1', to_id: 'B', relationship: 'parent_of', supersedes: null as string | null }
	];

	const ops = {
		createMember: async () => ({ id: 'unused' }),
		updateMember: async () => {
			version++;
			const nextMemberId = `A${version}`;
			currentEdges = currentEdges.map((e) => ({
				...e,
				supersedes: e.id,
				id: e.id.replace(/\d+$/, String(version)),
				from_id: nextMemberId
			}));
			return { id: nextMemberId };
		},
		listEdges: async () => {
			if (failFirstList) {
				failFirstList = false;
				throw new Error('temporary network error');
			}
			return currentEdges.map((e) => ({ ...e }));
		},
		createEdge: async () => { throw new Error('unexpected create'); },
		updateEdge: async () => { throw new Error('unexpected update'); },
		deleteEdge: async (edgeId: string) => { deleted.push(edgeId); },
		onMemberSaved: (m: { id: string }) => { editing = m; }
	};

	// Attempt 1: clear A->B and save; member PUT creates A2 + e-ab-2, then listEdges fails.
	await assert.rejects(() => saveMemberAndParentLink(session, editing, '{"n":"v1"}', '', ops), /temporary network error/);
	assert.equal(editing?.id, 'A2');
	assert.equal(session.edgeId, 'e-ab-1');
	assert.equal(session.edgeNeedsSuccessor, true);

	// Attempt 2: user edits a member field before retrying; must resolve e-ab-2 before PUT A2->A3, then delete e-ab-3.
	await saveMemberAndParentLink(session, editing, '{"n":"v2"}', '', ops);
	assert.equal(editing?.id, 'A3');
	assert.deepEqual(deleted, ['e-ab-3']);
	assert.equal(session.edgeId, null);
	assert.equal(session.confirmedParentOf, '');
});

test('selectParentLink picks a specific existing link or new-link mode and preserves successor tracking', async () => {
	const edges = [
		{ id: 'e-ab', from_id: 'A1', to_id: 'B', relationship: 'parent_of' },
		{ id: 'e-ac', from_id: 'A1', to_id: 'C', relationship: 'parent_of' },
		{ id: 'e-other', from_id: 'X1', to_id: 'B', relationship: 'parent_of' }
	];
	const mine = parentLinksFor(edges, 'A1');
	assert.deepEqual(mine.map((e) => e.id), ['e-ab', 'e-ac']);

	const session = { edgeId: 'e-ab' as string | null, edgeNeedsSuccessor: false, confirmedParentOf: 'B', committedMemberKey: '{"n":"A"}' as string | null };

	// Switch to second link e-ac and clear it: only e-ac is deleted.
	const targetC = selectParentLink(session, mine, 'e-ac', false);
	assert.equal(targetC, 'C');
	assert.equal(session.edgeId, 'e-ac');
	assert.equal(session.edgeNeedsSuccessor, false);
	assert.equal(session.confirmedParentOf, 'C');
	assert.equal(session.committedMemberKey, '{"n":"A"}');

	const deleted: string[] = [];
	const created: Array<[string, string | null]> = [];
	await saveMemberAndParentLink(session, { id: 'A1' }, '{"n":"A"}', '', {
		createMember: async () => ({ id: 'unused' }),
		updateMember: async () => ({ id: 'unused' }),
		listEdges: async () => mine,
		createEdge: async (fromId, toId) => {
			created.push([fromId, toId]);
			return { id: 'e-new', from_id: fromId, to_id: toId, relationship: 'parent_of' };
		},
		updateEdge: async () => { throw new Error('unexpected update'); },
		deleteEdge: async (edgeId) => { deleted.push(edgeId); }
	});
	assert.deepEqual(deleted, ['e-ac']);
	assert.equal(session.edgeId, null);

	// Switch to new-link mode ('') and add a new link to D.
	const targetNew = selectParentLink(session, mine, '', false);
	assert.equal(targetNew, '');
	assert.equal(session.edgeId, null);
	await saveMemberAndParentLink(session, { id: 'A1' }, '{"n":"A"}', 'D', {
		createMember: async () => ({ id: 'unused' }),
		updateMember: async () => ({ id: 'unused' }),
		listEdges: async () => mine,
		createEdge: async (fromId, toId) => {
			created.push([fromId, toId]);
			return { id: 'e-ad', from_id: fromId, to_id: toId, relationship: 'parent_of' };
		},
		updateEdge: async () => { throw new Error('unexpected update'); },
		deleteEdge: async () => { throw new Error('unexpected delete'); }
	});
	assert.deepEqual(created, [['A1', 'D']]);
	assert.equal(session.edgeId, 'e-ad');

	// When the member was already superseded, selecting an existing snapshotted edge sets edgeNeedsSuccessor.
	selectParentLink(session, mine, 'e-ab', true);
	assert.equal(session.edgeId, 'e-ab');
	assert.equal(session.edgeNeedsSuccessor, true);
});

test('overlapping explicit parent links route onto separate horizontal lanes while disjoint spans share a lane', () => {
	const ped = {
		profile: { slug: 'alex', name: 'Alex', sex_at_birth: 'female' as const, age: 40, deceased: false, slot: -40, union: null, child_of: null },
		nodes: [
			// Parents on generation -1: p2 on the left, p1 on the right, p3 far right.
			node({ id: 'p2', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -1, slot: 0, union: null, child_of: null, sex_at_birth: 'female' }),
			node({ id: 'p1', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -1, slot: 20, union: null, child_of: null, sex_at_birth: 'male' }),
			node({ id: 'p3', relationship: 'PRN', label: { en: 'parent', es: 'progenitor' }, generation: -1, slot: 50, union: null, child_of: null, sex_at_birth: 'male' }),
			// Children on generation 0: c1 on the left (linked to p1 on right), c2 on the right (linked to p2 on left) -> overlapping spans;
			// c3 far right (linked to p3) -> disjoint span.
			node({ id: 'c1', relationship: 'SIB', label: { en: 'sibling', es: 'hermano' }, generation: 0, slot: 0, union: null, child_of: null, sex_at_birth: 'female' }),
			node({ id: 'c2', relationship: 'SIB', label: { en: 'sibling', es: 'hermano' }, generation: 0, slot: 20, union: null, child_of: null, sex_at_birth: 'male' }),
			node({ id: 'c3', relationship: 'SIB', label: { en: 'sibling', es: 'hermano' }, generation: 0, slot: 55, union: null, child_of: null, sex_at_birth: 'female' })
		],
		edges: [
			{ id: 'e1', from_id: 'p1', to_id: 'c1', relationship: 'parent_of' },
			{ id: 'e2', from_id: 'p2', to_id: 'c2', relationship: 'parent_of' },
			{ id: 'e3', from_id: 'p3', to_id: 'c3', relationship: 'parent_of' }
		],
		patterns: { items: [], hints: [] },
		rules: 'test'
	};
	const l = layout(ped, 'en', true, words);
	const p1 = l.nodes.find((n) => n.id === 'p1')!;
	const p2 = l.nodes.find((n) => n.id === 'p2')!;
	const p3 = l.nodes.find((n) => n.id === 'p3')!;
	const c1 = l.nodes.find((n) => n.id === 'c1')!;
	const c2 = l.nodes.find((n) => n.id === 'c2')!;
	const c3 = l.nodes.find((n) => n.id === 'c3')!;

	const lane0Y = c1.y - 18 - 22;
	const lane1Y = c2.y - 18 - 12;

	// c1 takes lane 0, c2 overlaps c1's span so it routes onto lane 1, and disjoint c3 reuses lane 0.
	assert.ok(l.segs.some((seg) => seg.y1 === lane0Y && seg.y2 === lane0Y && seg.x1 === Math.min(p1.x, c1.x) && seg.x2 === Math.max(p1.x, c1.x)));
	assert.ok(l.segs.some((seg) => seg.y1 === lane1Y && seg.y2 === lane1Y && seg.x1 === Math.min(p2.x, c2.x) && seg.x2 === Math.max(p2.x, c2.x)));
	assert.ok(l.segs.some((seg) => seg.y1 === lane0Y && seg.y2 === lane0Y && seg.x1 === Math.min(p3.x, c3.x) && seg.x2 === Math.max(p3.x, c3.x)));
	assert.notEqual(lane0Y, lane1Y);
});

// An onset age cannot be above the relative's age: a living father born 68 years ago has no onset at 99,
// a mother who died at 60 none at 75. With no birth year and no death age there is nothing to compare.
test('an onset age above the relative\'s age is caught before saving', () => {
	const today = '2026-12-11';
	assert.equal(onsetLimit({ born_year: 1958 }, today), 68);
	assert.equal(onsetLimit({ born_year: 1958, deceased: true, death_age: 60 }, today), 60);
	assert.equal(onsetLimit({ born_year: null }, today), null);
	// a stored birth date counts whole years as the server does: 67 until the birthday on 20 December
	assert.equal(onsetLimit({ born_year: 1958, born_date: '1958-12-20' }, today), 67);
	assert.equal(onsetLimit({ born_year: 1958, born_date: '1958-12-20' }, '2026-12-20'), 68);
	assert.equal(onsetLimit({ born_year: 1958, born_date: '1958-12' }, today), 68);
	// a birth year typed over the stored date replaces it, as on the server
	assert.equal(onsetLimit({ born_year: 1960, born_date: '1958-12-20' }, today), 66);
	// a death date ends the count at its last possible day
	assert.equal(onsetLimit({ born_year: 1930, born_date: '1930-06-15', deceased: true, death_date: '2000-06' }, today), 70);
	assert.equal(onsetLimit({ born_year: 1930, born_date: '1930-06-15', deceased: true, death_date: '2000-06-14' }, today), 69);
	assert.deepEqual(onsetTooOld([{ onset_age: 40 }, { onset_age: 99 }], 68), { index: 1, onset: 99, age: 68 });
	assert.equal(onsetTooOld([{ onset_age: 68 }, { onset_age: null }], 68), null);
	assert.equal(onsetTooOld([{ onset_age: 99 }], null), null);
});

test('a link retry uses both hidden dates from the latest saved member', () => {
	const today = '2026-12-11';
	const draft = { born_year: 1958, deceased: true };
	assert.equal(onsetLimit(draft, today, { born_date: '1958-12-20', death_date: '2020-01-10' }), 61);
	assert.equal(onsetLimit(draft, today, { born_date: '1960', death_date: null }), 68);
	assert.equal(onsetLimit(draft, today, { born_date: '1958', death_date: '2022' }), 64);
});

// The form counts the relative's age on the server's calendar day (UTC): at 02:00 UTC on 11 December a
// browser in UTC-8 still has the 10th, yet a father born on 11 December 1958 is 68 on the server.
// A relative born long ago still has the server's absolute onset bound of 130.
test('the onset limit follows the server: its UTC day and its 130 bound', () => {
	const late = new Date('2026-12-11T02:00:00Z');
	assert.equal(serverToday(late), '2026-12-11');
	assert.equal(serverToday(new Date('2026-12-10T23:30:00-08:00')), '2026-12-11');
	assert.equal(onsetLimit({ born_year: 1958, born_date: '1958-12-11' }, serverToday(late)), 68);
	assert.equal(onsetLimit({ born_year: 1800 }, '2026-12-11'), 130);
	assert.equal(onsetLimit({ born_year: 1800, deceased: true, death_age: 140 }, '2026-12-11'), 130);
	assert.deepEqual(onsetTooOld([{ onset_age: 131 }], onsetLimit({ born_year: 1800 }, '2026-12-11')), { index: 0, onset: 131, age: 130 });
});

// Walkthrough W54: a pedigree with only the profile showed a lone generation mark "I" beside it.
test('generation numbers show only once there are two generations', () => {
	const alone: Pedigree = { ...rivera, nodes: [] };
	assert.deepEqual(layout(alone, 'en', false, words).gens, []);
	const siblings: Pedigree = { ...rivera, nodes: rivera.nodes.filter((n) => n.generation === 0) };
	assert.deepEqual(layout(siblings, 'en', false, words).gens, []);
	assert.deepEqual(layout(rivera, 'en', false, words).gens.map((g) => g.label), ['I', 'II', 'III']);
});

// Walkthrough W52, W71: the drawing shows "IAM 99" and "MI 52"; the legend spells each short name out.
test('the legend spells out every short condition name the drawing shows, once', () => {
	const two = [mi, { ...mi, onset_age: 60 }];
	const nodes = [node({ id: 'a', relationship: 'FTH', generation: -1, slot: 1, conditions: two as PedigreeNode['conditions'] }), node({ id: 'b', relationship: 'MTH', generation: -1, slot: 2, conditions: [mi] as PedigreeNode['conditions'] })];
	assert.deepEqual(abbreviations(nodes, 'es'), [['IAM', 'infarto de miocardio']]);
	assert.deepEqual(abbreviations(nodes, 'en'), [['MI', 'heart attack']]);
	// a short name that is the full name, or a masked relative, adds nothing
	const same = { ...mi, short_en: 'Heart attack' };
	assert.deepEqual(abbreviations([node({ id: 'c', relationship: 'SIS', generation: 0, slot: 3, conditions: [same] as PedigreeNode['conditions'] })], 'en'), []);
	assert.deepEqual(abbreviations([node({ id: 'd', relationship: 'SIS', generation: 0, slot: 3, masked: true, conditions: [mi] as PedigreeNode['conditions'] })], 'en'), []);
});
