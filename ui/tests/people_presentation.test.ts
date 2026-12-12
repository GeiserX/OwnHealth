import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import * as people from '../src/lib/logic/people.ts';
import * as loads from '../src/lib/logic/loader.ts';
import * as api from '../src/lib/api/types.ts';
import * as genome from '../src/lib/logic/genome.ts';
import { LANGS } from '../src/lib/i18n/langs.ts';
import { pluralKey } from '../src/lib/logic/plural.ts';

const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8');
const twins = ['alex', 'alex-2'].map(slug => ({slug, display_name: 'Alex Rivera'}));

test('04 masked shares are revocable only', () => {
	assert.equal(people.canToggleShare({masked:true, minor:null, categories:['labs']}, 'labs'), true);
	assert.equal(people.canToggleShare({masked:true, minor:null, categories:['labs']}, 'cascade'), false);
	assert.equal(people.canToggleShare({masked:false, minor:true, categories:[]}, 'cascade'), false);
});
test('25 a missing grant differs from a missing object', () => {
	assert.equal(loads.failure(404,'profile_not_granted'), 'revoked');
	assert.equal(loads.failure(404,'not_found'), 'failed');
	assert.equal(loads.failure(403,'insufficient_scope'), 'withheld');
	assert.equal(loads.failure(), 'failed');
});
test('26 invite language survives a fragment and a differing browser locale', () => {
	const url = new URL(people.inviteLanguage('https://example.test/enroll#code=sample','es'));
	assert.equal(url.hash, '#code=sample');
	assert.equal(url.searchParams.get('lang'), 'es');
});
test('27 a failed provider callback maps to a translated error', () => {
	for (const {table} of LANGS) {
		assert.ok(table[people.providerMessage('oidc_not_linked')!]);
		assert.ok(table[people.providerMessage('oidc_wrong_user')!]);
		assert.equal(people.providerMessage(null), null);
	}
});
test('28 repeated searches match only visible genes and variants', () => {
	const rows = [{gene:'CYP2D6', variant:'rs42'}, {gene:'BRCA1', variant:'rs24'}];
	assert.deepEqual(genome.searchRows(rows,'cyp2d6', r => r.variant), rows.slice(0,1));
	assert.deepEqual(genome.searchRows(rows,'RS24', r => r.variant), rows.slice(1));
});
test('30 every server call and zygosity has a translation and GT survives a facts-only answer', () => {
	const states = read('../../server/crates/ownhealth-genome/src/lib.rs').match(/pub const CALL_STATES.*?= \[(.*?)\]/)![1];
	assert.deepEqual(api.CALL_STATES, [...states.matchAll(/"([a-z_]+)"/g)].map(m => m[1]));
	const zyg = read('../../server/crates/ownhealth-genome/src/lookup.rs').split('let zygosity =')[1].split('};')[0];
	for (const {table} of LANGS) {
		for (const [prefix, source] of [['call_', states], ['i2_zyg_', zyg]]) {
			for (const [,value] of source.matchAll(/"([a-z_]+)"/g)) {
				if (prefix==='i2_zyg_' && value==='alt') continue;
				assert.ok(table[prefix + value], prefix + value);
			}
		}
		const t = (key:string) => (table as Record<string,string>)[key] ?? key;
		assert.equal(genome.callWord('call_', 'future', t),table.i2_zyg_unknown);
		assert.equal(genome.resultCell({category:'carrier',zygosity:'future'},t,t),table.i2_zyg_unknown);
		assert.equal(genome.callValue({gt:'0/1'}), 'GT 0/1');
		assert.equal(genome.callValue({genotype:'A/C',gt:'0/1'}), 'A/C');
	}
});
test('31 repeated names include their distinct short names', () => {
	assert.deepEqual(twins.map(p => people.personLabel(p,twins)), ['Alex Rivera · alex','Alex Rivera · alex-2']);
	assert.equal(people.personLabel(twins[0],twins.slice(0,1)), 'Alex Rivera');
});
test('34 reference uses only the management ID, including when prefixes match', () => {
	const refs = ['aaaaaaaa-0000-0000-0000-000000000001','aaaaaaaa-0000-0000-0000-000000000002'].map(id => people.reference(id));
	assert.notEqual(refs[0],refs[1]);
});
test('35 permission instants follow local midnight and dates stay on their calendar day', async () => {
	const c = await import('../src/lib/logic/calendar.ts');
	const old = process.env.TZ;
	try {
		process.env.TZ = 'Europe/Madrid';
		for (const lang of ['es-ES','en-GB']) {
			assert.match(c.formatInstant('2026-12-12T23:30:00Z',lang), /13.*2026.*0?0:30/);
			assert.match(c.formatInstant('2026-12-12',lang), /12.*2026/);
			assert.equal(c.relativeTime('2027-01-01T22:30Z',new Date('2027-01-02T23:30Z'),lang),'2027-01-01');
			assert.equal(c.relativeTime('2026-03-28T22:30Z',new Date('2026-03-29T20:30Z'),lang),new Intl.RelativeTimeFormat(lang,{numeric:'auto'}).format(-1,'day'));
		}
	} finally { if (old) process.env.TZ=old; else delete process.env.TZ; }
});
test('37 load failure cannot be mistaken for no messages', () => {
	assert.equal(loads.collection(null, new Error('offline')),'failed');
	assert.equal(loads.collection([], null),'empty');
	assert.equal(loads.collection([{}], null),'ready');
});
test('38 empty and late handoffs update the warning', () => {
	assert.equal(people.handoffLost([]), true);
	assert.equal(people.handoffLost([{size:3}]), false);
});
test('40 dark controls have 3:1 contrast against the card', () => {
	const css=read('../src/lib/styles/app.css');
	const light=(name:string) => css.match(new RegExp('--'+name+':#([a-f0-9]{6})'))![1].match(/../g)!.reduce((sum,x,i)=>sum+[.2126,.7152,.0722][i]*((parseInt(x,16)/255+.055)/1.055)**2.4,0);
	assert.ok((light('control-border')+.05)/(light('surface')+.05)>=3);
	assert.match(read('../src/lib/components/pages2/pages2.css'), /\.p2in\{[^}]*var\(--control-border\)/);
});
test('45 static sources cannot be activated', () => {
	assert.equal(people.openable(null,()=>{}),false);
	assert.equal(people.openable('src',undefined),false);
	assert.equal(people.openable('src',()=>{}),true);
});
test('46 localized counts and file sizes', () => {
	for (const {code,table,intl} of LANGS) {
		for (const key of ['i2_rc_left','i2_minor_rule']) {
			assert.equal(pluralKey(code,1,key,k=>k in table), key+'_one');
			for (const n of [0,1,2,12345]) assert.ok(table[pluralKey(code,n,key,k=>k in table)]);
		}
		assert.equal(people.sizeLabel(1572864,intl),new Intl.NumberFormat(intl).format(1.5)+' MB');
	}
});
test('47 the setup identity row can stack on a small phone', () => {
	assert.match(read('../src/lib/components/pages2/LoginScreen.svelte'),/@media[^{]*max-width[^}]*\.su-row\s*\{[^}]*grid-template-columns:\s*minmax\(0, 1fr\)\s*;/);
});
test('48 translated heading and title distinguish missing from failed', () => {
	for (const {table} of LANGS) {
		assert.equal(table[loads.errorTitle(500)],table.nf_err);
		assert.equal(table[loads.errorTitle(404)],table.nf_t);
	}
});
