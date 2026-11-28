// A corrected name, birth date, sex at birth or country (PUT /profiles/{p}/identity) shows in the
// Activity log as the fields that changed, in words, with the codes as they changed and never the hashes
// the row keeps of the name and the date. Sister or brother is a relationship of its own on both languages.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { dict } from '../src/lib/i18n/dict.ts';
import { RELATIONSHIPS, auditActionKey, auditDetail } from '../src/lib/logic/people.ts';

const row = (args: string) => ({ via: 'ui', tool: 'PUT /api/profiles/identity', action: 'profile_change', args_summary: args, resource_type: null, resource_ids: null });

for (const [lang, title, want] of [
	['en', 'Personal details changed', 'Name · Birth date · Sex at birth: female → unknown · Country: ES → —'],
	['es', 'Datos personales cambiados', 'Nombre · Fecha de nacimiento · Sexo al nacer: mujer → desconocido · País: ES → —']
] as const) {
	test(`activity: a corrected profile reads as the fields that changed in ${lang}`, () => {
		const table = dict[lang] as Record<string, string>;
		const t = (k: string) => table[k] ?? k;
		const r = row('display_name=h:0123456789ab>h:ba9876543210;birth_date=h:aaaaaaaaaaaa>-;sex_at_birth=female>unknown;country=ES>-');
		const key = auditActionKey(r);
		assert.equal(key, 'i2_act_profile_change');
		assert.equal(t(key ?? ''), title);
		const detail = auditDetail(r, { t, scope: (s) => s, n: (k, n) => `${n} ${k}` });
		assert.equal(detail, want);
		assert.ok(!/h:[0-9a-f]{12}/.test(detail), detail);
	});
}

test('activity: an unknown field in a profile change is left out, never shown raw', () => {
	const t = (k: string) => (dict.en as Record<string, string>)[k] ?? k;
	const detail = auditDetail(row('country=ES>PT;nickname=h:0123456789ab>h:ba9876543210'), { t, scope: (s) => s, n: (k, n) => `${n} ${k}` });
	assert.equal(detail, 'Country: ES → PT');
});

test('the relationship list offers a sister or brother, labelled in every table', () => {
	assert.deepEqual([...RELATIONSHIPS], ['child', 'parent', 'partner', 'sibling', 'other']);
	assert.equal(dict.en.h1_rel_sibling, 'sibling');
	assert.equal(dict.es.h1_rel_sibling, 'hermana o hermano');
});
