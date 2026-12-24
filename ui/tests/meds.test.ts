// The Medications screen: which medicines are current, the history grouped per medicine, and the code chips.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { appliesToGene, speaksOf, codeChips, courseDates, decisionOf, decisionReasonOf, geneCheck, historyGroups, medicationState, pgxFor, replacedReason, supplementRows, uncalledGenes, type MedRecord } from '../src/lib/logic/meds.ts';
import * as logic from '../src/lib/logic/meds.ts';
import { LANGS } from '../src/lib/i18n/langs.ts';

const rec = (id: string, detail: Record<string, unknown>, extra: Partial<MedRecord> = {}): MedRecord => ({
	id,
	title: String(detail.name ?? ''),
	detail,
	status: 'current',
	status_reason: null,
	supersedes: null,
	recorded_at: '2026-11-01T10:00:00Z',
	...extra
});

test('a medicine is current between its start and its stop, as the server counts it', () => {
	const today = '2026-11-10';
	assert.equal(medicationState(rec('a', { name: 'A', med_status: 'active', started: today }), today), 'active');
	assert.equal(medicationState(rec('b', { name: 'B', med_status: 'stopped', started: '2022-06-20', stopped: today }), today), 'stopped');
	assert.equal(medicationState(rec('c', { name: 'C', med_status: 'active', started: '2026-12-01' }), today), 'later');
	assert.equal(medicationState(rec('d', { name: 'D', med_status: 'on_hold', started: '2026-01-01' }), today), 'on_hold');
	assert.equal(medicationState(rec('e', { name: 'E', med_status: 'active' }), today), 'active', 'no dates');
	assert.equal(medicationState(rec('f', { name: 'F', med_status: 'active' }, { status: 'superseded' }), today), 'superseded');
	assert.equal(medicationState(rec('g', { name: 'G', med_status: 'stopped', started: '2026-01-01', stopped: '2026-12-01' }), today), 'active', 'stops later');
});

test('the history groups the pause and the restart of one medicine, newest first', () => {
	const groups = historyGroups(
		[
			rec('omep', { name: 'Omeprazole', ingredient: 'omeprazole', started: '2026-04-01', med_status: 'active' }),
			rec('old', { name: 'Atorvastatin', ingredient: 'atorvastatin', started: '2022-06-20', stopped: '2025-12-01', med_status: 'stopped', reason_text: 'paused' }),
			rec('new', { name: 'Atorvastatin', ingredient: 'Atorvastatin ', started: '2026-03-10', med_status: 'active' }),
			rec('v1', { name: 'Vitamin D3', kind: 'supplement', started: '2025-10-01', med_status: 'active' }, { status: 'superseded', status_reason: 'dose corrected' })
		],
		'2026-11-10'
	);
	assert.deepEqual(
		groups.map((g) => [g.title, g.entries.map((e) => e.id), g.current, g.state]),
		[
			['Omeprazole', ['omep'], true, null],
			['Atorvastatin', ['new', 'old'], true, null],
			['Vitamin D3', ['v1'], false, null]
		]
	);
});

test('a medicine not taken today is labelled by its newest version, never stopped by default', () => {
	const today = '2026-11-10';
	const state = (...rows: MedRecord[]) => historyGroups(rows, today)[0].state;
	assert.equal(state(rec('s', { name: 'S', med_status: 'stopped', started: '2022-01-01', stopped: '2025-12-01' })), 'stopped');
	assert.equal(state(rec('h', { name: 'H', med_status: 'on_hold', started: '2026-01-01' })), 'on_hold');
	assert.equal(state(rec('f', { name: 'F', med_status: 'active', started: '2026-12-01' })), 'later', 'starts later');
	assert.equal(state(rec('r', { name: 'R', med_status: 'active', started: '2026-01-01' }, { status: 'retracted' })), 'retracted');
	assert.equal(
		state(
			rec('old', { name: 'P', med_status: 'stopped', started: '2022-01-01', stopped: '2025-01-01' }),
			rec('new', { name: 'P', med_status: 'on_hold', started: '2025-06-01' })
		),
		'on_hold',
		'the newest course decides'
	);
});

test('the history and the supplements card read a kept seasonal supplement the same way', () => {
	const today = '2026-11-10';
	const vitD = (decision?: string) =>
		rec('d3', { name: 'Vitamin D3', kind: 'supplement', med_status: 'stopped', started: '2025-10-01', stopped: '2026-03-31', ...(decision ? { decision } : {}) });
	for (const [decision, want] of [['keep', 'on_hold'], ['stop', 'stopped'], [undefined, 'stopped']] as const) {
		const r = vitD(decision);
		assert.equal(historyGroups([r], today)[0].state, want, `history, decision ${decision}`);
		assert.equal(medicationState(r, today), want, `supplements card, decision ${decision}`);
	}
	const later = rec('f', { name: 'F', kind: 'supplement', med_status: 'active', started: '2026-12-01', decision: 'keep' });
	assert.equal(historyGroups([later], today)[0].state, 'later', 'a kept supplement that starts later still reads later');
	const drug = rec('m', { name: 'M', kind: 'medication', med_status: 'stopped', started: '2025-10-01', stopped: '2026-03-31', decision: 'keep' });
	assert.equal(historyGroups([drug], today)[0].state, 'stopped', 'keep is a supplement decision: an ended medicine still reads ended');
});

test('each History version of a kept seasonal supplement reads on hold, like its group', () => {
	const today = '2026-11-10';
	const first = rec('d3a', { name: 'Vitamin D3', kind: 'supplement', med_status: 'stopped', started: '2025-11-01', stopped: '2026-03-31' }, { status: 'superseded' });
	const kept = rec('d3b', { name: 'Vitamin D3', kind: 'supplement', med_status: 'stopped', started: '2025-11-01', stopped: '2026-03-31', decision: 'keep' }, { recorded_at: '2026-11-02T10:00:00Z' });
	const [group] = historyGroups([first, kept], today);
	assert.equal(group.state, 'on_hold');
	assert.deepEqual(group.entries.map((r) => medicationState(r, today)), ['on_hold', 'superseded'], 'the live version agrees with the group; the replaced one stays corrected');
	assert.equal(medicationState({ ...kept, status: 'provisional' }, today), 'on_hold');
	assert.equal(medicationState({ ...kept, status: 'retracted' }, today), 'retracted');
	const ended = (detail: Record<string, unknown>) => medicationState(rec('x', { name: 'X', med_status: 'stopped', started: '2025-11-01', stopped: '2026-03-31', ...detail }), today);
	assert.equal(ended({ kind: 'supplement', decision: 'stop' }), 'stopped', 'a supplement the person stopped has ended');
	assert.equal(ended({ kind: 'supplement' }), 'stopped', 'no decision');
	assert.equal(ended({ kind: 'medication', decision: 'keep' }), 'stopped', 'keep is a supplement decision: an ended medicine still reads ended');
});

test('History versions use course dates before calling a kept supplement paused', () => {
	const today = '2026-11-10';
	const dates = { name: 'Synthetic supplement', kind: 'supplement', med_status: 'stopped', decision: 'keep' };
	const taking = rec('taking', { ...dates, started: today, stopped: '2026-12-10' });
	const later = rec('later', { ...dates, started: '2026-11-11', stopped: '2026-12-10' });
	const paused = rec('paused', { ...dates, started: '2026-10-10', stopped: today });
	const unknown = rec('unknown', { ...dates, started: '2026-10-10' });
	assert.equal(courseDates(unknown).end, 'unknown');
	assert.deepEqual([taking, later, paused, unknown].map((r) => medicationState(r, today)), ['active', 'later', 'on_hold', 'on_hold']);
});

test('PGx answers show only for the profile they were asked for, and never on a supplement', () => {
	const views = { slug: 'alex', views: { atorvastatin: { pgx: [{ gene: 'SLCO1B1' }] } } };
	assert.deepEqual(pgxFor(views, 'alex', 'atorvastatin', 'medication'), { pgx: [{ gene: 'SLCO1B1' }] });
	assert.equal(pgxFor(views, 'sam', 'atorvastatin', 'medication'), null, 'another profile');
	assert.equal(pgxFor(views, 'alex', 'atorvastatin', 'supplement'), null, 'a supplement');
	assert.equal(pgxFor(null, 'alex', 'atorvastatin', 'medication'), null);
});

test('every current medicine gets a gene-check state: a drug the table lacks is not assessed, never blank', () => {
	const views = { slug: 'alex', views: { atorvastatin: { pgx: [] }, zolpidem: null, warfarin: null }, missing: ['zolpidem'], cpic: '2026-11-07' };
	assert.equal(geneCheck(views, 'alex', 'atorvastatin', 'medication'), 'checked');
	assert.equal(geneCheck(views, 'alex', 'zolpidem', 'medication'), 'missing', 'not in the drug table');
	assert.equal(geneCheck(views, 'alex', 'warfarin', 'medication'), 'failed', 'the check itself failed');
	assert.equal(geneCheck(views, 'alex', 'folic acid', 'supplement'), 'supplement', 'supplements are not in CPIC');
	assert.equal(geneCheck(views, 'alex', 'codeine', 'medication'), 'pending', 'not asked yet');
	assert.equal(geneCheck(views, 'sam', 'zolpidem', 'medication'), 'pending', 'another profile');
	assert.equal(geneCheck(null, 'alex', 'zolpidem', 'medication'), 'pending');
});

test('a gene check that found no call, or could not read the genome, is not assessed, never "CPIC has no gene guidance"', () => {
	const shared = { by_scope: [] as string[] };
	const views = {
		slug: 'alex',
		views: {
			// CPIC names a gene, and the genome has a call for it
			clopidogrel: { pgx: [{ gene: 'CYP2C19' }], drug: { genes: ['CYP2C19'] }, withheld: shared },
			// CPIC names no gene for this drug: the one case that may say "no gene guidance"
			ibuprofen: { pgx: [], drug: { genes: [] as string[] }, withheld: shared },
			// CPIC names genes, but the genome has no call for any of them
			simvastatin: { pgx: [], drug: { genes: ['SLCO1B1'] }, withheld: shared },
			// the reader's access does not include the genome
			warfarin: { pgx: [], drug: { genes: ['CYP2C9', 'VKORC1'] }, withheld: { by_scope: ['genome'] } },
			// withheld wins even when CPIC names no gene
			metformin: { pgx: [], drug: { genes: [] as string[] }, withheld: { by_scope: ['genome', 'labs'] } }
		}
	};
	assert.equal(geneCheck(views, 'alex', 'clopidogrel', 'medication'), 'checked');
	assert.equal(geneCheck(views, 'alex', 'ibuprofen', 'medication'), 'checked', 'CPIC has no gene for it');
	assert.equal(geneCheck(views, 'alex', 'simvastatin', 'medication'), 'nocall', 'the genome has no call for the CPIC gene');
	assert.equal(geneCheck(views, 'alex', 'warfarin', 'medication'), 'withheld', 'the genome is withheld from this reader');
	assert.equal(geneCheck(views, 'alex', 'metformin', 'medication'), 'withheld');
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		for (const k of ['med_gc_nocall', 'med_gc_withheld']) assert.ok(table[k]?.trim(), `${l.code} ${k}`);
	}
});

test('code chips show the primary code first and every received code once', () => {
	const chips = codeChips({
		code_system: 'rxnorm',
		code: '860975',
		codes: [
			{ system: 'https://example.org/fhir/sid/national-drug-code', code: '000000-0', display: 'Metformina 850 mg' },
			{ system: 'http://www.nlm.nih.gov/research/umls/rxnorm', code: '860975' },
			{ system: 'http://www.whocc.no/atc', code: 'A10BA02' }
		]
	});
	assert.deepEqual(
		chips.map((c) => `${c.label} ${c.code}`),
		['RxNorm 860975', 'example.org 000000-0', 'ATC A10BA02']
	);
	assert.equal(chips[1].display, 'Metformina 850 mg');
	assert.deepEqual(codeChips({}), []);
	assert.deepEqual(codeChips({ codes: 'not a list' }), []);
});

test('a code under an OID names its system, and the same code under two systems shows twice', () => {
	const chips = codeChips({
		codes: [
			{ system: 'urn:oid:2.16.840.1.113883.6.69', code: '000000' },
			{ system: 'urn:oid:2.16.840.1.113883.6.88', code: '000000' },
			{ system: 'urn:oid:2.16.840.1.113883.6.96', code: '000000' },
			{ system: 'urn:oid:2.16.840.1.113883.6.73', code: '000000' },
			{ system: 'urn:oid:1.2.3.4.5', code: '000000' },
			{ system: 'urn:oid:1.2.3.4.6', code: '000000' }
		]
	});
	assert.deepEqual(
		chips.map((c) => `${c.label} ${c.code}`),
		['NDC 000000', 'RxNorm 000000', 'SNOMED 000000', 'ATC 000000', 'urn:oid:1.2.3.4.5 000000', 'urn:oid:1.2.3.4.6 000000']
	);
	assert.equal(new Set(chips.map((c) => c.key)).size, chips.length, 'one key per chip');
	// an OID and the URL of one system are one code
	assert.deepEqual(
		codeChips({ code_system: 'HTTP://WWW.NLM.NIH.GOV/research/umls/rxnorm', code: '860975', codes: [{ system: 'urn:oid:2.16.840.1.113883.6.88', code: '860975' }] }).map((c) => c.label),
		['RxNorm']
	);
});

test('an agent proposal reason splits into a translatable action and the reason text', () => {
	assert.deepEqual(replacedReason('agent proposal stop'), { action: 'stop', text: null });
	assert.deepEqual(replacedReason('agent proposal change: moved to the morning'), { action: 'change', text: 'moved to the morning' });
	assert.deepEqual(replacedReason('dosis mal copiada'), { action: null, text: 'dosis mal copiada' });
	assert.deepEqual(replacedReason(null), { action: null, text: null });
});

test('the supplements card lists every live supplement, taken ones first, and reads only known decisions', () => {
	const rows = supplementRows(
		[
			rec('iron', { name: 'Iron', kind: 'supplement', started: '2025-09-01', stopped: '2025-12-15', med_status: 'stopped', decision: 'do_not_repurchase' }),
			rec('d3', { name: 'Vitamin D3', kind: 'supplement', started: '2026-01-01', med_status: 'active' }),
			rec('d3old', { name: 'Vitamin D3', kind: 'supplement', started: '2025-01-01' }, { status: 'superseded' }),
			rec('mag', { name: 'Magnesium', kind: 'supplement', med_status: 'active' }, { status: 'retracted' }),
			rec('statin', { name: 'Atorvastatin', kind: 'medication', med_status: 'active' })
		],
		'2026-11-10'
	);
	assert.deepEqual(
		rows.map((r) => r.id),
		['d3', 'iron']
	);
	assert.equal(decisionOf(rows[1].detail), 'do_not_repurchase');
	assert.equal(decisionOf(rows[0].detail), null);
	assert.equal(decisionOf({ decision: 'buy_more' }), null, 'a value we do not know shows no decision');
	assert.equal(decisionReasonOf({ decision_reason: { trust: 'untrusted_text', origin: 'person_note', text: 'Upset stomach' } }), 'Upset stomach', 'a read marks the reason');
	assert.equal(decisionReasonOf({ decision_reason: 'Upset stomach' }), 'Upset stomach');
	assert.equal(decisionReasonOf({ decision_reason: null }), null);
	const sup = (detail: Record<string, unknown>) => ({ id: 'x', status: 'current', title: 'X', detail: { kind: 'supplement', ...detail } }) as MedRecord;
	assert.equal(medicationState(sup({ med_status: 'active', started: '2026-12-01' }), '2026-11-10'), 'later', 'a future start is not stopped');
	assert.equal(medicationState(sup({ med_status: 'active', started: '2026-01-01' }), '2026-11-10'), 'active');
	assert.equal(medicationState(sup({ med_status: 'on_hold' }), '2026-11-10'), 'on_hold');
	assert.equal(medicationState(sup({ med_status: 'active', started: '2025-11-01', stopped: '2026-03-31' }), '2026-11-10'), 'stopped');
	// a stopped supplement the person decided to keep taking is paused, never ended
	assert.equal(medicationState(sup({ med_status: 'stopped', started: '2025-10-01', stopped: '2026-03-31', decision: 'keep' }), '2026-11-10'), 'on_hold');
	assert.equal(medicationState(sup({ med_status: 'stopped', started: '2025-10-01', stopped: '2026-03-31', decision: 'stop' }), '2026-11-10'), 'stopped');
	assert.equal(medicationState(sup({ med_status: 'stopped', started: '2025-10-01', stopped: '2026-03-31' }), '2026-11-10'), 'stopped', 'no decision');
	assert.equal(decisionReasonOf({ decision_reason: { trust: 'untrusted_text', origin: 'person_note', text: ' ' } }), null);
});

// med_status stopped cannot tell a finished course from one stopped early, so it names neither: it ended.
test('a course that ended reads as ended, never as suspended, in every language', () => {
	const ended: Record<string, string> = { es: 'Terminado', en: 'Ended', de: 'Beendet', fr: 'Terminé', ca: 'Acabat', it: 'Terminato', pt: 'Terminado' };
	for (const l of LANGS) assert.equal((l.table as Record<string, string>).med_st_stopped, ended[l.code], l.code);
});

test('History has an unknown end for an explicit pause without a stop date', () => {
	const started = '2026-10-10';
	const paused = rec('pause', { started, med_status: 'on_hold' });
	assert.deepEqual(courseDates(paused), { start: started, end: 'unknown' });
	assert.deepEqual(courseDates({ ...paused, detail: { ...paused.detail, stopped: '2026-11-10' } }), { start: started, end: '2026-11-10' });
	assert.deepEqual(courseDates({ ...paused, status: 'retracted' }), { start: started, end: null });
});

test('a CPIC recommendation over two genes belongs on the card of each gene it names', () => {
	const two = 'ABCG2 No Result; SLCO1B1 Decreased Function (genotype)';
	assert.equal(appliesToGene(two, 'ABCG2'), true);
	assert.equal(appliesToGene(two, 'SLCO1B1'), true);
	assert.equal(appliesToGene('CYP2C19 Metabolizador intermedio; CYP2D6 Sin resultado (genotipo)', 'CYP2D6'), true);
	assert.equal(appliesToGene('SLCO1B1 Decreased Function (genotype)', 'SLCO1B1'), true);
	// a gene whose name starts another gene's name is not that gene
	assert.equal(appliesToGene('CYP2C19 Intermediate Metabolizer (genotype)', 'CYP2C1'), false);
	assert.equal(appliesToGene(two, 'TPMT'), false);
});

test('when genome files disagree, a quoted text is on the card of the result it rests on', () => {
	const poor = { applies_to: 'CYP2C9 Poor Metabolizer; HLA-B HLA-B*15:02 negative (genotype)', results: { CYP2C9: 'src_2' } };
	assert.equal(speaksOf(poor, { gene: 'CYP2C9', src: 'src_2' }), true);
	assert.equal(speaksOf(poor, { gene: 'CYP2C9', src: 'src_1' }), false);
	// the files agree on the marker, so its card keeps the text whichever file it came from
	assert.equal(speaksOf(poor, { gene: 'HLA-B', src: 'src_1' }), true);
	assert.equal(speaksOf({ applies_to: poor.applies_to }, { gene: 'CYP2C9', src: 'src_1' }), true);
	assert.equal(speaksOf(poor, { gene: 'CYP2D6', src: 'src_2' }), false);
});

test('two results of one gene do not share a key on the medicines page or in the drug check', () => {
	const read = (p: string) => readFileSync(new URL(p, import.meta.url), 'utf8');
	const page = read('../src/routes/drug-check/+page.svelte');
	const card = read('../src/lib/components/DrugCheckCard.svelte');
	assert.match(page, /\{#each badges\(r\) as x, i \(`\$\{x\.gene\}:\$\{i\}`\)\}/);
	assert.match(card, /\{#each c\.pgx as x, i \(`\$\{x\.gene\}:\$\{i\}`\)\}/);
	assert.match(card, /x\.usual_dose_not_quoted \? 'i2_usual_not_quoted' : 'i2_no_recs'/);
	assert.equal(card.match(/speaksOf\(gd, x\)/g)?.length, 2);
});

test('a drug with a result for only some of its CPIC genes names the others as not assessed', () => {
	const shared = { by_scope: [] as string[] };
	const genes = ['NUDT15', 'TPMT'];
	assert.deepEqual(uncalledGenes({ pgx: [{ gene: 'TPMT' }], drug: { genes }, withheld: shared }), ['NUDT15']);
	assert.deepEqual(uncalledGenes({ pgx: [{ gene: 'TPMT' }, { gene: 'NUDT15' }], drug: { genes }, withheld: shared }), []);
	assert.deepEqual(uncalledGenes({ pgx: [], drug: { genes }, withheld: shared }), [], 'the row already says nothing was assessed');
	assert.deepEqual(uncalledGenes({ pgx: [], drug: { genes }, withheld: { by_scope: ['genome'] } }), []);
	assert.deepEqual(uncalledGenes(null), []);
	// the row shows them beside the badges
	const src = readFileSync(new URL('../src/routes/drug-check/+page.svelte', import.meta.url), 'utf8');
	assert.match(src, /\{#each uncalledGenes\(view\(r\)\) as gene \(gene\)\}[^\n]*med_pgx_na/);
});

// #525: the server says which drug a record is (`drug_identity`), and the page has one rule for it.
const is = (drug: string, text_drug?: string): Partial<MedRecord> => ({ drug_identity: { drug, conflict: text_drug ? { code_drug: drug, text_drug } : null } });
const source = (p: string) => readFileSync(new URL(p, import.meta.url), 'utf8');
const grouped = (rows: MedRecord[]) => historyGroups(rows, '2026-11-10').map((g) => [g.title, g.entries.map((e) => e.id)]);

test('a medicine known only by its code is asked about as the coded drug', () => {
	assert.equal(typeof logic.drugOf, 'function', 'meds.ts says which drug to ask about');
	const coded = rec('z', { name: 'Zorvexil', code_system: 'rxnorm', code: '32968' }, is('clopidogrel'));
	assert.equal(logic.drugOf(coded), 'clopidogrel');
	assert.equal(logic.drugOf({ ...coded, detail: { ...coded.detail, ingredient: 'zorvexilum' } }), 'clopidogrel', 'before the ingredient');
	// the gene check is keyed by the same drug, so its row is no longer "not assessed"
	const views = { slug: 'alex', views: { clopidogrel: { pgx: [{ gene: 'CYP2C19' }], drug: { genes: ['CYP2C19'] } } }, missing: ['Zorvexil'] };
	assert.equal(geneCheck(views, 'alex', logic.drugOf(coded), 'medication'), 'checked');
});

test('a medicine with no identity is asked about by its ingredient, then its name, then its title', () => {
	assert.equal(typeof logic.drugOf, 'function', 'meds.ts says which drug to ask about');
	for (const none of [{ drug_identity: null }, {}]) {
		assert.equal(logic.drugOf(rec('a', { name: 'Zorvexil', ingredient: 'zorvexilum' }, none)), 'zorvexilum');
		assert.equal(logic.drugOf(rec('b', { name: ' Zorvexil ', ingredient: ' ' }, none)), 'Zorvexil');
		assert.equal(logic.drugOf(rec('c', {}, { title: 'Zorvexil 5 mg', ...none })), 'Zorvexil 5 mg');
	}
});

test('one drug under two names is one History group, and each version keeps its own name', () => {
	const brand = rec('brand', { name: 'Zocor', started: '2024-01-01', stopped: '2025-01-01', med_status: 'stopped' }, is('simvastatin'));
	const combo = rec('combo', { name: 'Simvastatin / Synthetic B', started: '2025-06-01' }, is('simvastatin'));
	assert.deepEqual(grouped([brand, combo]), [['Simvastatin / Synthetic B', ['combo', 'brand']]]);
	assert.equal(typeof logic.otherName, 'function');
	assert.equal(logic.otherName(brand, 'Simvastatin / Synthetic B'), 'Zocor');
	assert.equal(logic.otherName(brand, 'zocor '), null, 'the title is not said twice');
	assert.match(source('../src/routes/drug-check/+page.svelte'), /\{#if other\}<span>· \{other\}<\/span>\{\/if\}/);
});

test('medicines and supplements with no identity group by their words, as before', () => {
	const rows = [
		rec('a', { name: 'Vitamin D3', kind: 'supplement', started: '2025-01-01' }, { drug_identity: null }),
		rec('b', { name: 'vitamin d3 ', kind: 'supplement', started: '2024-01-01' }, { drug_identity: null }),
		rec('c', { name: 'Zorvexil', started: '2023-01-01' }, { drug_identity: null })
	];
	assert.deepEqual(grouped(rows), [['Vitamin D3', ['a', 'b']], ['Zorvexil', ['c']]]);
});

test('a corrected version stays with its correction, under the corrected name', () => {
	// the first version has a wrong name and a later start, so it sorts first: it still does not name the group
	const first = rec('v1', { name: 'Zorvexol', started: '2026-05-01' }, { status: 'superseded', drug_identity: null });
	const second = rec('v2', { name: 'Zorvexil', started: '2026-03-01' }, { status: 'superseded', supersedes: 'v1', drug_identity: null });
	const third = rec('v3', { name: 'Clopidogrel', started: '2026-03-01' }, { supersedes: 'v2', recorded_at: '2026-11-02T10:00:00Z', ...is('clopidogrel') });
	assert.deepEqual(grouped([first, second, third]), [['Clopidogrel', ['v1', 'v3', 'v2']]]);
	// a link that turns back on itself does not hang the page
	assert.equal(grouped([rec('x', { name: 'X' }, { supersedes: 'y' }), rec('y', { name: 'Y' }, { supersedes: 'x' })]).flatMap(([, ids]) => ids).length, 2);
});

test('a record whose code and name differ joins the group of neither drug', () => {
	const rows = [
		rec('s', { name: 'Simvastatin', started: '2026-03-01' }, is('simvastatin')),
		rec('w', { name: 'Warfarin', started: '2026-02-01' }, is('warfarin')),
		rec('x', { name: 'Aldocumar', ingredient: 'warfarin', started: '2026-01-01' }, is('simvastatin', 'warfarin'))
	];
	assert.deepEqual(historyGroups(rows.slice(1), '2026-11-10').map((g) => g.entries.length), [1, 1], 'not with the drug of its words');
	assert.deepEqual(grouped(rows), [['Simvastatin', ['s']], ['Warfarin', ['w']], ['Aldocumar', ['x']]]);
	assert.equal(typeof logic.conflictOf, 'function');
	assert.deepEqual(logic.conflictOf(rows[2]), { code_drug: 'simvastatin', text_drug: 'warfarin' });
	assert.equal(logic.drugOf(rows[2]), 'simvastatin', 'the check uses the code');
	assert.equal(logic.conflictOf(rows[0]), null);
	assert.equal(logic.conflictOf(rec('n', { name: 'N' })), null);
});

test('a medicine only its code identifies says which drug it is checked as', () => {
	const coded = (detail: Record<string, unknown>, id: object) => logic.onlyByCode(rec('a', { code: '36567', ...detail }, id));
	assert.equal(typeof logic.onlyByCode, 'function');
	assert.equal(coded({ name: 'Enalapril' }, is('simvastatin')), 'simvastatin', 'renamed under its old code');
	assert.equal(coded({ name: 'Simvastatin 20 mg' }, is('simvastatin')), null);
	assert.equal(coded({ name: 'Zocor', ingredient: 'Simvastatin' }, is('simvastatin')), null);
	assert.equal(coded({ name: 'Aldocumar' }, is('simvastatin', 'warfarin')), null, 'a conflict has its own line');
	assert.equal(coded({ name: 'Zorvexil' }, { drug_identity: null }), null);
	assert.equal(logic.onlyByCode(rec('b', { name: 'Zocor' }, is('simvastatin'))), null, 'no code');
	assert.match(source('../src/lib/components/MedIdentity.svelte'), /\{:else if coded\}\s*<div class="muted line">\{tf\('med_checked_as', \{ drug: cap\(coded\) \}\)\}/);
	for (const l of LANGS) assert.ok((l.table as Record<string, string>).med_checked_as?.includes('{drug}'), l.code);
});

test('every card that lists medicines shows which drug each one is, by the one rule', () => {
	const uses = (path: string, tag: RegExp) => {
		const src = source(path);
		assert.match(src, /import MedIdentity from '[^']*MedIdentity\.svelte';/, path);
		assert.equal(src.match(/<MedIdentity record=\{r\} \/>/g)?.length, 1, path);
		assert.match(src, tag, path);
	};
	uses('../src/routes/drug-check/+page.svelte', /\{#each current as r \(r\.id\)\}[\s\S]*<MedIdentity record=\{r\} \/>/);
	uses('../src/lib/components/SupplementsCard.svelte', /\{#each rows as r \(r\.id\)\}[\s\S]*<MedIdentity record=\{r\} \/>/);
	uses('../src/lib/components/RecordsCard.svelte', /\{#if r\.kind === 'medication'\}<MedIdentity record=\{r\} \/>\{\/if\}/);
	// the dashboard strip and the gene grid can carry a badge or a gene of either drug, so they say it too
	assert.match(source('../src/routes/+page.svelte'), /\{#if m\.identity_conflict\}<a class="chip" href="\/drug-check">\{t\('med_id_conflict'\)\}<\/a>\{\/if\}/);
	assert.match(source('../src/routes/genome/+page.svelte'), /m\.identity_conflict \? `\$\{m\.name\} \(\$\{t\('med_id_conflict'\)\}\)` : m\.name/);
});

test('the row of a medicine in conflict says so in words, naming both drugs and the one the checks use', () => {
	const page = source('../src/routes/drug-check/+page.svelte');
	const line = source('../src/lib/components/MedIdentity.svelte');
	assert.match(line, /\{#if conflict\}[^\n]*\n[^\n]*\{t\('med_id_conflict'\)\}<\/span> <span class="muted">\{tf\('med_id_conflict_d', \{ code_drug: cap\(conflict\.code_drug\), text_drug: cap\(conflict\.text_drug\) \}\)\}/);
	assert.match(page, /\{#if conflict\}<span class="muted">· \{t\('med_id_conflict'\)\}: \{tf\('med_id_conflict_h', conflictDrugs\(conflict\)\)\}/, 'the History version');
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		assert.ok(table.med_id_conflict?.trim(), l.code);
		assert.equal(table.med_id_conflict_d.match(/\{code_drug\}/g)?.length, 2, `${l.code}: the drug of the code, and again as the one in use`);
		for (const k of ['med_id_conflict_d', 'med_id_conflict_h']) for (const d of ['{code_drug}', '{text_drug}']) assert.ok(table[k].includes(d), `${l.code} ${k} ${d}`);
	}
});

test('the drug check shows the conflict text on its medication row and knows the new relation', () => {
	const card = source('../src/lib/components/DrugCheckCard.svelte');
	assert.match(card, /\{#if m\.identity_conflict\}<div [^>]*>\{m\.identity_conflict\.text\}<\/div>\{\/if\}/);
	assert.match(card, /r === 'identity_conflict' \? 'watch'/);
});

test('every use of a medicine on the page goes through the one rule', () => {
	const page = source('../src/routes/drug-check/+page.svelte');
	assert.match(page, /import \{[^}]*\bdrugOf\b[^}]*\} from '#lib\/logic\/meds';/);
	assert.doesNotMatch(page, /const drugOf|'ingredient'/, 'no second rule on the page');
	assert.match(page, /!== 'supplement'\)\.map\(drugOf\)/);
	assert.equal(page.match(/(?:pgxFor|geneCheck)\(pgx\.data, prof\?\.slug, drugOf\(r\), r\.detail\.kind\)/g)?.length, 3);
});
