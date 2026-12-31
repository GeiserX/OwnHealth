// The Genome screen's PGx gene grid and its chip note, in both languages.
import { test } from 'node:test';
import { readFileSync } from 'node:fs';
import { comparisonStart, dataSize, datasetsWithFiles } from '../src/lib/logic/genome.ts';
import assert from 'node:assert/strict';
import { findingTexts, groupHla, hlaMoreInOwnGenome, hlaResult, hlaTyping } from '../src/lib/logic/genome.ts';
import { ca } from '../src/lib/i18n/ca.ts';
import { dict } from '../src/lib/i18n/dict.ts';
import type { Lang } from '../src/lib/i18n/langs.ts';
import { LANGS, tableOf } from '../src/lib/i18n/tables.ts';
import { COVERAGE_REASONS, draftAfterSubmit, genomeEmpty, gridCall, limitLines, rawGenomeFile, resultCell, svNote, type GridRow } from '../src/lib/logic/genome.ts';

const tr = (lang: 'en' | 'es') => (k: string) => (dict[lang] as Record<string, string>)[k] ?? k;
const en = tr('en');
const es = tr('es');

const row = (extra: Partial<GridRow>): GridRow => ({
	status: 'found',
	diplotype: null,
	phenotype: null,
	markers: [],
	coverage: { state: 'assessed', reason: null },
	sv_coverage: null,
	...extra
});

test('file sizes reach gigabytes, and a dataset that names no file is left out of the file list', () => {
	assert.equal(dataSize(null), '');
	assert.equal(dataSize(500), '1 KB');
	assert.equal(dataSize(5 * 1048576), '5.0 MB');
	assert.equal(dataSize(90 * 1073741824), '90.0 GB');
	const named = { files: [{ role: 'calls_vcf', path: 'vcf/s.vcf.gz' }], inputs: [] };
	const inputsOnly = { files: [], inputs: [{ kind: 'cram', path: '/data/s.cram' }] };
	const old = { files: [], inputs: [] };
	assert.deepEqual(datasetsWithFiles([named, old, inputsOnly]), [named, inputsOnly]);
	assert.deepEqual(datasetsWithFiles(undefined), []);
});

test('an absence on partial coverage reads as partial with its reason, never as an assessed negative', () => {
	const r = row({ status: 'not_assessed', coverage: { state: 'partial', reason: 'paralog' } });
	assert.equal(gridCall(r, en), 'partial coverage · a similar gene nearby (paralog)');
	assert.equal(gridCall(r, es), 'cobertura parcial · un gen parecido cerca (parálogo)');
	assert.notEqual(gridCall(r, en), en('gen_grid_no_finding'));
	const covered = row({ status: 'not_assessed', coverage: { state: 'assessed', reason: null } });
	assert.equal(gridCall(covered, en), 'assessed · no call in the file');
});

test('a coverage reason is words in the reader language, never the code', () => {
	const r = row({ status: 'not_assessed', coverage: { state: 'not_assessed', reason: 'no_bam' } });
	assert.equal(gridCall(r, es), 'no evaluado · sin archivo de alineamiento (BAM)');
	assert.equal(gridCall(r, en), 'not assessed · no alignment file (BAM)');
	// a code we have no words for shows nothing of it
	const odd = row({ status: 'not_assessed', coverage: { state: 'not_assessed', reason: 'brand_new_code' } });
	assert.equal(gridCall(odd, en), 'not assessed');
	for (const code of COVERAGE_REASONS) {
		for (const lang of ['en', 'es'] as const) {
			const s = (dict[lang] as Record<string, string>)['gen_grid_reason_' + code];
			assert.ok(s && !s.includes('_'), `${lang} gen_grid_reason_${code}`);
		}
	}
});

test('structural variants not assessed show under their gene, assessed ones say nothing', () => {
	const r = row({ diplotype: '*1/*41', sv_coverage: { state: 'not_assessed', reason: 'no_bam' } });
	assert.equal(svNote(r, en), 'structural variants: not assessed · no alignment file (BAM)');
	assert.equal(svNote(r, es), 'variantes estructurales: no evaluado · sin archivo de alineamiento (BAM)');
	assert.equal(svNote(row({ sv_coverage: { state: 'assessed', reason: null } }), en), null);
	assert.equal(svNote(row({}), en), null);
});

test('the chip note is about very rare variants, so it never reads as the chance of a common call', () => {
	for (const lang of ['en', 'es'] as const) {
		const s = (dict[lang] as Record<string, string>).gen_chip_note;
		const common = lang === 'en' ? 'common variants' : 'variantes comunes';
		const rare = lang === 'en' ? 'very rare' : 'muy raras';
		assert.ok(s.includes(common) && s.includes(rare) && s.includes('{pct}'), `${lang}: ${s}`);
		// the cell already says a clinical test confirms it (i2_confirm_clin): the note does not repeat it
		assert.ok(!/confirm(s|a) or rules|lo confirma o lo descarta/.test(s), `${lang}: ${s}`);
	}
});

test('a refused PRS reads not interpretable even when its fact carries a phenotype', () => {
	const tf = (k: string, vars: Record<string, string>) => Object.entries(vars).reduce((s, [a, b]) => s.replace(`{${a}}`, b), en(k));
	const prs = { category: 'prs', diplotype: null, phenotype: 'High', value: { percentile: 91 }, prs: { status: 'not_interpretable', reason_code: 'low_variant_match' } };
	assert.equal(resultCell(prs, en, tf), en('gen_prs_ni'));
	const ok = { ...prs, phenotype: null, prs: { status: 'interpretable', reason_code: null }, value: { percentile: 91, most_similar_pop: 'EUR' } };
	assert.ok(resultCell(ok, en, tf).includes('91'));
	const pgx = { category: 'pgx', diplotype: '*1/*2', phenotype: 'Intermediate Metabolizer', value: {} };
	assert.equal(resultCell(pgx, en, tf), '*1/*2 · Intermediate Metabolizer');
});

test('the rank of a score names its group and takes a decimal in every language', () => {
	const score = (pop: string, prs: { status: string; reason_code: string | null }) => ({ category: 'prs', diplotype: null, phenotype: null, value: { percentile: 86.4, most_similar_pop: pop }, prs });
	const words: Record<string, string> = {
		en: 'Group rank: percentile 86.4 · EUR reference group',
		es: 'Rango en el grupo: percentil 86,4 · grupo de referencia EUR',
		ca: 'Rang dins del grup: percentil 86,4 · grup de referència EUR',
		de: 'Rang in der Gruppe: Perzentil 86,4 · Referenzgruppe EUR',
		fr: 'Rang dans le groupe : percentile 86,4 · groupe de référence EUR',
		it: 'Posizione nel gruppo: percentile 86,4 · gruppo di riferimento EUR',
		pt: 'Posição no grupo: percentil 86,4 · grupo de referência EUR'
	};
	assert.deepEqual(LANGS.map((l) => l.code).sort(), Object.keys(words).sort());
	for (const l of LANGS) {
		const t = (k: string) => (l.table as unknown as Record<string, string>)[k] ?? k;
		const tf = (k: string, vars: Record<string, string>) => Object.entries(vars).reduce((s, [a, b]) => s.replace(`{${a}}`, b), t(k));
		const num = (n: number) => new Intl.NumberFormat(l.code, { maximumFractionDigits: 2 }).format(n);
		assert.equal(resultCell(score('EUR', { status: 'interpretable', reason_code: null }), t, tf, num), words[l.code], l.code);
		// a group the file does not know is refused by the server, and its word is never a population here
		assert.equal(resultCell(score('reference', { status: 'not_interpretable', reason_code: 'ancestry_outside_evaluation' }), t, tf, num), t('gen_prs_ni'), l.code);
	}
});

test('the doctor report names the confidence of a score in the words of this page', () => {
	const sheet = readFileSync(new URL('../../data/summary/templates.yaml', import.meta.url), 'utf8').split('\n');
	const from = sheet.indexOf('  score_confidence:');
	assert.ok(from > 0, 'the report has the words');
	for (const [i, level] of ['high', 'medium', 'low', 'unconfirmed'].entries()) {
		const line = sheet[from + 1 + i];
		assert.ok(line.startsWith(`    ${level}: `), line);
		for (const l of LANGS) {
			const words = l.table as unknown as Record<string, string>;
			const colon = l.code === 'fr' ? ' : ' : ': ';
			assert.ok(line.includes(`${l.code}: "${words.i2_confidence}${colon}${words['i2_conf_' + level]}"`), `${l.code} ${level}: ${line}`);
		}
	}
});

test('a dataset whose only call sits below the table level still shows the grid, not the import card', () => {
	const base = { findings: [], locked: [], withheld: { minor_rule: 0 }, pgx_grid: [] as { status: string }[] };
	assert.equal(genomeEmpty({ ...base, pgx_grid: [{ status: 'found' }, { status: 'not_assessed' }] }, true), false);
	assert.equal(genomeEmpty({ ...base, pgx_grid: [{ status: 'not_assessed' }, { status: 'withheld' }] }, true), true);
	assert.equal(genomeEmpty({ ...base, pgx_grid: [{ status: 'found' }] }, false), true);
});

test('an HLA marker whose presence the file does not state reads unknown, never absent', () => {
	const r = row({ markers: [{ marker: 'HLA-B*58:01', present: null }, { marker: 'HLA-B*15:02', present: false }] });
	assert.equal(gridCall(r, en), 'B*58:01 not determined · B*15:02 absent');
	assert.equal(gridCall(r, es), 'B*58:01 no determinado · B*15:02 ausente');
});

test('the finding table reads an unstated HLA marker as not determined too', () => {
	const tf = (k: string) => en(k);
	const hla = (present: unknown) => ({ category: 'hla', value: { alleles: ['HLA-B*07:02'], marker: 'HLA-B*58:01', present } });
	assert.equal(resultCell(hla(null), en, tf), 'HLA-B*07:02 · HLA-B*58:01 not determined');
	assert.equal(resultCell(hla(false), es, tf), 'HLA-B*07:02 · HLA-B*58:01 ausente');
	assert.equal(resultCell(hla(true), en, tf), 'HLA-B*07:02 · HLA-B*58:01 present');
});

test('a finding whose site was not read never reads as a result', () => {
	const tf = (k: string) => en(k);
	for (const call_state of ['no_call', 'not_on_array', 'not_covered']) {
		const pgx = { category: 'pgx', diplotype: '*1/*2', phenotype: 'Intermediate Metabolizer', value: {}, call_state };
		assert.equal(resultCell(pgx, en, tf), 'not assessed');
		assert.equal(resultCell(pgx, es, tf), 'no evaluado');
		const box = row({ status: 'not_assessed', call_state });
		assert.ok(gridCall(box, en).startsWith('not assessed'), gridCall(box, en));

		const hla = (id: string, marker: string, present: boolean, state: string) => ({
			id, category: 'hla', gene: 'HLA-B', call_state: state, drugs: [`drug_${id}`],
			value: { marker, present, alleles: [`HLA-B*0${id.slice(-1)}:01`] }
		});
		for (const present of [true, false]) {
			const unread = hla('f_1', 'HLA-B*15:02', present, call_state);
			const read = hla('f_2', 'HLA-B*58:01', false, 'ref');
			const alone = groupHla([unread])[0];
			assert.equal(alone.call_state, call_state);
			assert.equal(hlaResult(alone.value?.alleles as string[], alone.hla_markers ?? [], en), 'B*15:02 not determined');
			for (const both of [[unread, read], [read, unread]]) {
				const g = groupHla(both)[0];
				assert.equal(g.call_state, 'ref', 'the row takes the state of the marker that was read');
				assert.deepEqual(g.drugs, ['drug_f_2']);
				const text = hlaResult(g.value?.alleles as string[], g.hla_markers ?? [], en);
				assert.ok(text.includes('B*15:02 not determined') && text.includes('B*58:01 absent'), text);
				assert.ok(text.startsWith('HLA-B*02:01 · B*'), text);
			}
		}
	}
	const read = { category: 'pgx', diplotype: '*1/*2', phenotype: null, value: {}, call_state: 'alt' };
	assert.equal(resultCell(read, en, tf), '*1/*2');
});

test('the stale texts name the OwnGenome command that re-runs the out-of-date steps', () => {
	for (const lang of ['en', 'es'] as const) {
		const d = dict[lang] as Record<string, string>;
		for (const k of ['gen_stale_title', 'gen_stale_steps']) {
			assert.ok(d[k].includes('bin/og recheck --sample <name> --rerun'), `${lang} ${k}: ${d[k]}`);
		}
		assert.ok(d.gen_stale_title.includes('{by}') && d.gen_stale_title.includes('{steps}'), `${lang}: ${d.gen_stale_title}`);
	}
});

test('one HLA row per gene: the typing once, every tested allele, the lowest confidence', () => {
	const typing = ['HLA-B*07:02', 'HLA-B*44:02'];
	const hla = (id: string, marker: string, present: boolean, confidence = 'medium') => ({
		id,
		category: 'hla',
		gene: marker.split('*')[0],
		confidence,
		call_state: present ? 'alt' : 'ref',
		value: { alleles: typing, marker, present }
	});
	const pgx = { id: 'f_p', category: 'pgx', gene: 'CYP2C19', confidence: 'high', call_state: 'alt', value: {} };
	const input = [pgx, hla('f_1', 'HLA-B*58:01', false), hla('f_2', 'HLA-B*57:01', true, 'low'), hla('f_3', 'HLA-B*15:02', false), hla('f_4', 'HLA-A*31:01', false)];
	const rows = groupHla(input);
	assert.deepEqual(rows.map((r) => r.id), ['f_p', 'f_1', 'f_4']);
	const b = rows[1];
	assert.deepEqual(b.hla_markers?.map((m) => m.id), ['f_1', 'f_2', 'f_3']);
	assert.equal(b.confidence, 'low');
	assert.equal(b.call_state, 'alt');
	assert.deepEqual(b.value?.alleles, typing);
	assert.equal(input[1].confidence, 'medium', 'the finding itself is not changed');
	assert.equal(input[1].call_state, 'ref');
	assert.equal(hlaResult(b.value?.alleles as string[], b.hla_markers ?? [], en), 'HLA-B*07:02 · HLA-B*44:02 · B*58:01 ' + en('i2_absent') + ' · B*57:01 ' + en('i2_present') + ' · B*15:02 ' + en('i2_absent'));
	assert.equal(rows[2].hla_markers?.length, 1);
});

test('an HLA row reads alt when any marker is present, the first one included, in any order', () => {
	const hla = (id: string, marker: string, present: boolean) => ({
		id,
		category: 'hla',
		gene: 'HLA-B',
		confidence: 'medium',
		call_state: null,
		value: { alleles: ['HLA-B*07:02', 'HLA-B*44:02'], marker, present }
	});
	const markers = [hla('f_1', 'HLA-B*57:01', true), hla('f_2', 'HLA-B*58:01', false)];
	assert.equal(groupHla(markers)[0].call_state, 'alt');
	assert.equal(groupHla([...markers].reverse())[0].call_state, 'alt');
	assert.equal(markers[0].call_state, null, 'the finding itself is not changed');
});

test('an HLA row keeps each marker source and every typing whole', () => {
	const hla = (id: string, src: string, marker: string, alleles: string[]) => ({
		id,
		src,
		category: 'hla',
		gene: 'HLA-B',
		confidence: 'medium',
		call_state: 'ref',
		value: { alleles, marker, present: false }
	});
	const homozygous = ['HLA-B*07:02', 'HLA-B*07:02'];
	const same = groupHla([hla('f_1', 'src_a', 'HLA-B*58:01', homozygous), hla('f_2', 'src_b', 'HLA-B*57:01', homozygous)]);
	assert.deepEqual(same[0].hla_markers?.map((m) => m.src), ['src_a', 'src_b']);
	assert.deepEqual(same[0].value?.alleles, homozygous, 'a repeated allele is kept');
	assert.equal(hlaTyping(same[0].value?.alleles as string[], same[0].hla_markers ?? []), 'HLA-B*07:02 · HLA-B*07:02');
	const other = ['HLA-B*44:02', 'HLA-B*08:01'];
	const differ = groupHla([hla('f_1', 'src_a', 'HLA-B*58:01', homozygous), hla('f_2', 'src_b', 'HLA-B*57:01', other)]);
	assert.deepEqual(differ[0].value?.alleles, homozygous, 'never a union neither file reported');
	assert.equal(hlaTyping(differ[0].value?.alleles as string[], differ[0].hla_markers ?? []), 'HLA-B*07:02 · HLA-B*07:02 / HLA-B*44:02 · HLA-B*08:01');
});

test('the page says where HLA-C and class II are until the file carries them', () => {
	const f = (gene: string) => ({ id: gene, category: 'hla', gene });
	assert.equal(hlaMoreInOwnGenome([f('HLA-B')]), true);
	assert.equal(hlaMoreInOwnGenome([f('HLA-B'), f('HLA-DQB1')]), false);
	assert.equal(hlaMoreInOwnGenome([{ id: 'x', category: 'pgx', gene: 'CYP2D6' }]), false);
	for (const lang of ['en', 'es'] as const) assert.ok(tr(lang)('gen_hla_more').includes('OwnGenome'));
});

test('two datasets with the same limitation show it once, so the keyed list never repeats a key', () => {
	const tf = (k: string, v: Record<string, string>) => `${en(k)}|${v.kind}`;
	const lines = limitLines(
		['No VCF uploaded', 'No VCF uploaded', 'Free text'],
		[{ code: 'no_vcf', assay: 'wgs' }, { code: 'no_vcf', assay: 'wgs' }, null],
		tf
	);
	assert.equal(lines.length, 2);
	assert.equal(new Set(lines).size, lines.length);
	assert.equal(lines[1], 'Free text');
});

test('a withdrawal closes only the draft it submitted', () => {
	const submitted = { slug: 'alex', id: 'f_0000000000000001' };
	assert.equal(draftAfterSubmit(submitted, submitted), null);
	const opened = { slug: 'alex', id: 'f_0000000000000002' };
	assert.equal(draftAfterSubmit(opened, submitted), opened);
	// the same finding opened again is a new draft, with its own reason
	const again = { slug: 'alex', id: 'f_0000000000000001' };
	assert.equal(draftAfterSubmit(again, submitted), again);
	assert.equal(draftAfterSubmit(null, submitted), null);
});

test('raw genome files are named before upload; an OwnGenome result travels', () => {
	for (const name of ['s.bam', 'S.CRAM', 's_R1.fastq.gz', 's.fq.gz', 's.fastq', 's.bam.bai', 's.vcf', 's.ora']) {
		assert.equal(rawGenomeFile(['facts.json', name]), name, name);
	}
	for (const name of ['s_genome_facts.json', 's.vcf.gz', 's.vcf.gz.tbi', 's.g.vcf.gz', 'report.pdf', 'genome.txt', 'export.zip']) {
		assert.equal(rawGenomeFile([name]), null, name);
	}
	for (const lang of ['en', 'es'] as const) {
		const text = tr(lang)('gen_raw_file');
		assert.ok(text.includes('{name}') && text.includes('OwnGenome') && text.includes('genome-facts.json'), text);
	}
});

test('an HLA row keeps confirmation warnings, all evidence levels, and every drug label across grouped findings', () => {
	const first = {
		id: 'f_e1',
		category: 'hla',
		gene: 'HLA-B',
		confidence: 'high',
		call_state: 'ref',
		confirm_clinically: false,
		evidence: 'E1',
		drugs: ['allopurinol'],
		value: { alleles: ['HLA-B*07:02', 'HLA-B*44:02'], marker: 'HLA-B*58:01', present: false }
	};
	const second = {
		id: 'f_e2',
		category: 'hla',
		gene: 'HLA-B',
		confidence: 'medium',
		call_state: 'alt',
		confirm_clinically: true,
		evidence: 'E2',
		drugs: ['abacavir', 'allopurinol'],
		value: { alleles: ['HLA-B*07:02', 'HLA-B*44:02'], marker: 'HLA-B*57:01', present: true }
	};
	const rows = groupHla([first, second]);
	assert.equal(rows.length, 1);
	const row = rows[0];
	assert.equal(row.confirm_clinically, true, 'confirmation warning from later finding must not be dropped');
	assert.deepEqual(row.hla_evidences, ['E1', 'E2'], 'every distinct evidence level must be kept');
	assert.deepEqual(row.drugs, ['allopurinol', 'abacavir'], 'drug labels from all grouped findings must be unioned');
	assert.equal(first.confirm_clinically, false, 'the first finding itself is not mutated');
	assert.deepEqual(first.drugs, ['allopurinol'], 'the first finding drug list is not mutated');
});

test('the ClinVar status says from when a genome is compared anew, and what to do for one that cannot be compared', () => {
	const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8');
	const words = JSON.parse(read('../src/routes/genome/comparison-words.json')) as Record<string, Record<string, string>>;
	assert.deepEqual(Object.keys(words).sort(), LANGS.map((l) => l.code).sort());
	// after an upgrade, the older alerts are not shown, and until when
	const hidden: Record<string, [RegExp, RegExp]> = {
		en: [/^ClinVar alerts from before the upgrade are not shown now\./, /until a ClinVar release has been compared\./],
		es: [/^Ahora no se muestran los avisos de ClinVar anteriores a la actualización\./, /hasta que se compare una versión de ClinVar\./],
		ca: [/^Ara no es mostren els avisos de ClinVar anteriors a l'actualització\./, /fins que es compari una versió de ClinVar\./],
		de: [/^ClinVar-Hinweise aus der Zeit vor dem Upgrade werden jetzt nicht angezeigt\./, /bis eine ClinVar-Version verglichen wurde\./],
		fr: [/^Les alertes ClinVar d'avant la mise à jour ne sont pas affichées pour le moment\./, /jusqu'à ce qu'une version de ClinVar soit comparée\./],
		it: [/^Gli avvisi di ClinVar precedenti all'aggiornamento ora non sono mostrati\./, /fino a quando non viene confrontata una versione di ClinVar\./],
		pt: [/^Os alertas do ClinVar anteriores à atualização não são mostrados agora\./, /até ser comparada uma versão do ClinVar\./]
	};
	for (const [lang, w] of Object.entries(words)) {
		// the one thing that the notice names is the day of the release
		assert.deepEqual(w.starts.match(/\{\w+\}|\d/g), ['{release}'], lang);
		// before that release there is no day and no number, and the line of the list says the same for every genome
		for (const key of ['starts_next', 'list_rating']) {
			assert.match(w[key], /ClinVar/, `${lang} ${key}`);
			assert.doesNotMatch(w[key], /[{}\d]/, `${lang} ${key}`);
		}
		for (const said of hidden[lang]) assert.match(w.starts_next, said, lang);
		// if no release arrives, the line names the switch and the file, by the names that Settings has for them
		const table = tableOf(lang as Lang) as Record<string, string>;
		for (const key of ['i2_settings', 'gen_cv_set_t']) {
			assert.ok(w.starts_next.toLowerCase().includes(table[key].toLowerCase()), `${lang} ${key}`);
		}
		assert.match(w.starts_next, /internet/i, lang);
		assert.match(w.failed_help, /VCF/, lang);
		assert.match(w.unsupported_help, /GRCh38/, lang);
	}
	const page = read('../src/routes/genome/GenomeComparisons.svelte');
	for (const key of ['copy[start]', "'failed_help'", "'unsupported_help'"]) assert.ok(page.includes(key), key);
	assert.ok(read('../src/routes/genome/+page.svelte').includes('comparisonWords[i18n.lang].list_rating'));
	assert.equal(comparisonStart({ starts_next: true, starts_release: null }), 'starts_next');
	assert.equal(comparisonStart({ starts_next: false, starts_release: '2026-10-08' }), 'starts');
	// a person of age, and a genome that no older app compared
	assert.equal(comparisonStart({ starts_next: false, starts_release: null }), null);
});

test('an HLA row keeps a non-null stale warning from any grouped marker and stays unstale when all are current', () => {
	const staleInfo = { finding_version: '2024-01', current_version: '2026-01' };
	const fresh = {
		id: 'f_fresh',
		category: 'hla',
		gene: 'HLA-B',
		confidence: 'high',
		call_state: 'ref',
		stale: null as typeof staleInfo | null,
		value: { alleles: ['HLA-B*07:02', 'HLA-B*44:02'], marker: 'HLA-B*58:01', present: false }
	};
	const laterStale = {
		id: 'f_stale',
		category: 'hla',
		gene: 'HLA-B',
		confidence: 'high',
		call_state: 'ref',
		stale: staleInfo,
		value: { alleles: ['HLA-B*07:02', 'HLA-B*44:02'], marker: 'HLA-B*57:01', present: false }
	};
	const secondFresh = {
		...laterStale,
		id: 'f_fresh2',
		stale: null
	};
	const mixed = groupHla([fresh, laterStale]);
	assert.equal(mixed.length, 1);
	assert.deepEqual(mixed[0].stale, staleInfo, 'non-null stale from a later marker must be kept');
	assert.equal(fresh.stale, null, 'the first finding itself is not mutated');

	const allCurrent = groupHla([fresh, secondFresh]);
	assert.equal(allCurrent.length, 1);
	assert.equal(allCurrent[0].stale, null, 'an all-current group must stay unstale');
});

test('a minor reads the same words in a gene box whether or not a call is kept back', () => {
	const box = row({ status: 'not_assessed', coverage: { state: 'assessed', reason: null } });
	assert.equal(gridCall(box, en, true), 'no result shown');
	assert.equal(gridCall(box, es, true), 'ningún resultado mostrado');
	assert.equal(gridCall(box, (k) => ca[k] ?? k, true), 'cap resultat mostrat');
	assert.equal(gridCall(box, en), 'assessed · no call in the file');
	// the note names no number, gene or category
	for (const lang of ['en', 'es'] as const) assert.doesNotMatch((dict[lang] as Record<string, string>).i2_minor_rule, /\{/);
});

test('a finding shows the words of its file, and nothing where the file has none', () => {
	const words = (text: string) => ({ text });
	assert.deepEqual(findingTexts({ summary: words(' One copy. Uncertain. '), confidence_basis: 'one caller' }), [{ label: '', summary: 'One copy. Uncertain.', basis: 'one caller' }]);
	assert.deepEqual(findingTexts({ summary: words('One copy.'), confidence_basis: null }), [{ label: '', summary: 'One copy.', basis: '' }]);
	assert.deepEqual(findingTexts({ summary: null, confidence_basis: 'one caller' }), [{ label: '', summary: '', basis: 'one caller' }]);
	for (const none of [{}, { summary: null, confidence_basis: null }, { summary: words(' '), confidence_basis: '' }]) assert.deepEqual(findingTexts(none), []);
});

test('a grouped HLA row keeps the words of every tested allele, and says shared words once', () => {
	const hla = (id: string, marker: string, summary: string | null, basis: string | null) => ({
		id,
		category: 'hla',
		gene: 'HLA-B',
		confidence: 'medium',
		call_state: 'ref',
		value: { alleles: ['HLA-B*07:02'], marker, present: false },
		summary: summary === null ? null : { text: summary },
		confidence_basis: basis
	});
	const [row] = groupHla([
		hla('f_1', 'HLA-B*58:01', 'not found', 'typed from reads'),
		hla('f_2', 'HLA-B*57:01', 'not certain', 'typed from reads'),
		hla('f_3', 'HLA-B*15:02', 'not found', 'typed from reads'),
		hla('f_4', 'HLA-B*15:02', 'not found', 'typed from reads'),
		hla('f_5', 'HLA-B*13:01', null, null)
	]);
	assert.deepEqual(findingTexts(row), [
		{ label: 'B*58:01, B*15:02', summary: 'not found', basis: 'typed from reads' },
		{ label: 'B*57:01', summary: 'not certain', basis: 'typed from reads' }
	]);
	assert.deepEqual(findingTexts(groupHla([hla('f_1', 'HLA-B*58:01', 'not found', null)])[0]), [{ label: '', summary: 'not found', basis: '' }]);
});
