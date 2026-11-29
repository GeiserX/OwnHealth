// A corrected name, birth date, sex at birth or country (PUT /profiles/{p}/identity) shows in the
// Activity log as the fields that changed, in words, with the codes as they changed; the row never holds
// a name or a date. Sister or brother is a relationship of its own on both languages. The edit form asks
// for a name before it sends, and its saved note links the words "Import & review" in every language.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { dict } from '../src/lib/i18n/dict.ts';
import { ca } from '../src/lib/i18n/ca.ts';
import { de } from '../src/lib/i18n/de.ts';
import { fr } from '../src/lib/i18n/fr.ts';
import { it } from '../src/lib/i18n/it.ts';
import { pt } from '../src/lib/i18n/pt.ts';
import { RELATIONSHIPS, around, auditActionKey, auditDetail, identityNameProblem } from '../src/lib/logic/people.ts';

const row = (args: string) => ({ via: 'ui', tool: 'PUT /api/profiles/identity', action: 'profile_change', args_summary: args, resource_type: null, resource_ids: null });

for (const [lang, title, want] of [
	['en', 'Personal details changed', 'Name · Birth date · Sex at birth: female → unknown · Country: ES → — · Account name · Household name'],
	['es', 'Datos personales cambiados', 'Nombre · Fecha de nacimiento · Sexo al nacer: mujer → desconocido · País: ES → — · Nombre de la cuenta · Nombre del hogar']
] as const) {
	test(`activity: a corrected profile reads as the fields that changed in ${lang}`, () => {
		const table = dict[lang] as Record<string, string>;
		const t = (k: string) => table[k] ?? k;
		const r = row('display_name=changed;birth_date=changed;sex_at_birth=female>unknown;country=ES>-;account_name=changed;household_name=changed');
		const key = auditActionKey(r);
		assert.equal(key, 'i2_act_profile_change');
		assert.equal(t(key ?? ''), title);
		const detail = auditDetail(r, { t, scope: (s) => s, n: (k, n) => `${n} ${k}` });
		assert.equal(detail, want);
	});
}

test('activity: an unknown field in a profile change is left out, never shown raw', () => {
	const t = (k: string) => (dict.en as Record<string, string>)[k] ?? k;
	const detail = auditDetail(row('country=ES>PT;nickname=changed'), { t, scope: (s) => s, n: (k, n) => `${n} ${k}` });
	assert.equal(detail, 'Country: ES → PT');
});

test('the relationship list offers a sister or brother, labelled in every table', () => {
	assert.deepEqual([...RELATIONSHIPS], ['child', 'parent', 'partner', 'sibling', 'other']);
	assert.equal(dict.en.h1_rel_sibling, 'sibling');
	assert.equal(dict.es.h1_rel_sibling, 'hermana o hermano');
});

test('the edit form asks for a name before it sends one of spaces only', () => {
	assert.equal(identityNameProblem(''), 'pid_name_needed');
	assert.equal(identityNameProblem('   '), 'pid_name_needed');
	assert.equal(identityNameProblem(' Ana García López '), null);
});

const tables = { en: dict.en, es: dict.es, ca, de, fr, it, pt } as Record<string, Record<string, string>>;
for (const [lang, table] of Object.entries(tables)) {
	test(`the saved note links the words that name Import & review in ${lang}`, () => {
		const parts = around(table.pid_not_rechecked, table.nav_imp);
		assert.ok(parts, `${lang}: "${table.nav_imp}" is not in "${table.pid_not_rechecked}"`);
		assert.equal(parts.join(''), table.pid_not_rechecked);
		assert.equal(parts[1], table.nav_imp);
		for (const k of ['pid_minor', 'pid_of_age', 'pid_name_needed', 'pid_same_name', 'pid_me_stale', 'pid_account_name']) assert.ok(table[k], `${lang} ${k}`);
		assert.ok(!/widen|amplía|erweitert|élargit|amplia|alarga/i.test(table.i2_su_d), `${lang}: ${table.i2_su_d}`);
	});
}

test('a sentence without the words gives no link parts', () => {
	assert.equal(around('Nothing to link here.', 'Import & review'), null);
});
