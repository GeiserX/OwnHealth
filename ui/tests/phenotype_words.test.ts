// Gene results in the reader's language: the phenotype a genome fact carries ("Rapid Metabolizer") shows
// in the screen's language wherever a person reads it (Medications chips, the drug check, the Genome
// screen), with the gene and the alleles as written. A term with no words shows as written.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { dict } from '../src/lib/i18n/dict.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { gridCall, phenotypeText, resultCell, type GridRow } from '../src/lib/logic/genome.ts';

const tr = (table: Record<string, string>) => (k: string) => table[k] ?? k;
const es = tr(dict.es as Record<string, string>);
const en = tr(dict.en as Record<string, string>);

test('a CPIC phenotype reads in Spanish and the gene symbol stays as is', () => {
	assert.equal(phenotypeText('Rapid Metabolizer', es), 'Metabolizador rápido');
	assert.equal(phenotypeText('Normal Metabolizer', es), 'Metabolizador normal');
	assert.equal(phenotypeText('Poor Metabolizer', es), 'Metabolizador lento');
	assert.equal(phenotypeText('Intermediate Metabolizer', es), 'Metabolizador intermedio');
	assert.equal(phenotypeText('Ultrarapid Metabolizer', es), 'Metabolizador ultrarrápido');
	assert.equal(phenotypeText('Decreased Function', es), 'Función disminuida');
	assert.equal(phenotypeText('Poor Function', es), 'Función deficiente');
	assert.equal(phenotypeText('normal  function', es), 'Función normal');
	assert.equal(phenotypeText('Increased Function', es), 'Función aumentada');
	assert.equal(phenotypeText('Rapid Metabolizer', en), 'Rapid Metabolizer');
});

test('G6PD calls and a carrier result read in Spanish, a hyphen joining words like a space', () => {
	assert.equal(phenotypeText('Normal', es), 'Actividad normal');
	assert.equal(phenotypeText('Deficient', es), 'Deficiente');
	assert.equal(phenotypeText('Variable', es), 'Actividad variable');
	assert.equal(phenotypeText('Carrier', es), 'Portador');
	assert.equal(phenotypeText('Non-carrier', es), 'No portador');
	assert.equal(phenotypeText('Non-carrier', en), 'Non-carrier');
});

test('an allele result keeps its allele, and a term with no words shows as written', () => {
	assert.equal(phenotypeText('HLA-B*58:01 negative', es), 'HLA-B*58:01 negativo');
	assert.equal(phenotypeText('VKORC1 -1639 G/A', es), 'VKORC1 -1639 G/A');
	assert.equal(phenotypeText(null, es), null);
});

test('every language has words for every phenotype term English has', () => {
	const keys = Object.keys(dict.en).filter((k) => k.startsWith('pgx_ph_'));
	assert.ok(keys.length >= 17, `${keys.length} pgx_ph_ keys`);
	for (const l of LANGS) {
		const t = tr(l.table as Record<string, string>);
		for (const k of keys) {
			const term = (dict.en as Record<string, string>)[k];
			const s = phenotypeText(term, t);
			assert.ok(s && s.trim(), `${l.code} ${k}`);
			if (l.code !== 'en') assert.notEqual(s, term, `${l.code} ${k} reads in English`);
		}
	}
});

test('the Genome screen gene box and finding table name the phenotype in the reader language', () => {
	const r: GridRow = { status: 'found', diplotype: '*1/*17', phenotype: 'Rapid Metabolizer', markers: [], coverage: { state: 'assessed', reason: null }, sv_coverage: null };
	assert.equal(gridCall(r, es), '*1/*17 · Metabolizador rápido');
	assert.equal(gridCall(r, en), '*1/*17 · Rapid Metabolizer');
	const tf = (k: string) => es(k);
	assert.equal(resultCell({ category: 'pgx', diplotype: '*1/*5', phenotype: 'Decreased Function' }, es, tf), '*1/*5 · Función disminuida');
});
