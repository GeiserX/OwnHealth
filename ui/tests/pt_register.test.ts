// The Portuguese table speaks to the reader as "tu" (Escolhe, Escreve, o teu…), as most of it always
// did. Strings added later used "você" forms (Escolha, Escreva, o seu direito), so one screen switched
// register between a hint and its error. This keeps the whole table on one register.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { pt } from '../src/lib/i18n/pt.ts';

// Imperatives in the "você" form, at the start of a sentence (several are also nouns mid-sentence:
// "a escolha", "o uso"), and phrases that address the reader as "você".
// A second imperative after ", ou" is lower case ("Carrega …, ou liga …"), so the verbs match in either case.
const VOCE_IMPERATIVE = /(^|[.!?:;]\s+|,\s+ou\s+)(Preencha|Escolha|Escreva|Verifique|Carregue|Use|Marque|Deixe|Experimente|Envie|Abra|Adicione|Tente|Clique|Introduza|Selecione|Confirme|Guarde|Indique|Importe|Copie|Cole|Volte|Corrija|Peça|Veja|Ative|Ligue)\b/i;
// JavaScript's \b counts "ê" as a non-word letter, so the boundaries are Unicode-aware lookarounds.
const VOCE_PHRASE = /(?<![\p{L}\p{N}_])(você|se não souber|o seu direito|o seu teste|dos seus genes|experimente o|carregue o|envie-o|Verifique o que escreveu|rejeite)(?![\p{L}\p{N}_])/iu;

function voce(text: string): boolean {
	return VOCE_IMPERATIVE.test(text) || VOCE_PHRASE.test(text);
}

test('every Portuguese string addresses the reader as "tu"', () => {
	const bad = Object.entries(pt as Record<string, string>)
		.filter(([, v]) => voce(v))
		.map(([k, v]) => `${k}: ${v}`);
	assert.deepEqual(bad, []);
});

test('the "tu" table is the majority it is aligned to', () => {
	const values = Object.values(pt as Record<string, string>);
	const tu = values.filter((v) => /(^|[.!?:;]\s+)(Escolhe|Escreve|Abre|Tenta|Copia|Pede|Importa|Adiciona|Carrega|Verifica|Usa|Preenche)\b|\b(teu|tua|teus|tuas|podes)\b/.test(v)).length;
	assert.ok(tu > 100, `only ${tu} strings in the "tu" register`);
});

test('control: the check sees a "você" string', () => {
	for (const s of ['Preencha este campo.', 'Deixe vazio se não souber.', 'O seu direito a pedir uma cópia', 'Não está na tabela. Verifique a ortografia ou experimente o nome.', 'Carrega uma exportação, ou ligue Oura.', 'Você pode continuar.', 'Pode continuar, você.', 'Isto é para você', 'Se for de outra pessoa, rejeite o documento.'])
		assert.ok(voce(s), s);
	for (const s of ['Preenche este campo.', 'A tabela depende da escolha do titular.', 'o seu registo no ficheiro', 'Carrega uma exportação, ou liga Oura.', 'Se for de outra pessoa, rejeita o documento.'])
		assert.ok(!voce(s), s);
});
