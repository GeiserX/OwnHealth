// The MCP & access budget card: an expired token is not live, and the card shows the live token used
// last unless the person picks another one.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { budgetToken, expiredTokens, liveTokens } from '../src/lib/logic/people.ts';

const now = new Date('2026-12-10T12:00:00Z');
const tok = (id: string, expires: string, used: string | null, revoked: string | null = null) => ({
	id,
	revoked_at: revoked,
	expires_at: expires,
	last_used_at: used
});
// newest first, as the server lists them: a short-lived token that expired after it was used last
const list = [
	tok('newer-expired', '2026-12-09T00:00:00Z', '2026-12-08T23:00:00Z'),
	tok('live-old-use', '2027-03-01T00:00:00Z', '2026-12-01T09:00:00Z'),
	tok('live-recent-use', '2027-02-01T00:00:00Z', '2026-12-10T08:00:00Z'),
	tok('revoked', '2027-02-01T00:00:00Z', '2026-12-10T11:00:00Z', '2026-12-10T11:30:00Z')
];

test('an expired token is listed apart and never picked for the budget', () => {
	const live = liveTokens(list, now);
	assert.deepEqual(live.map((x) => x.id), ['live-old-use', 'live-recent-use']);
	assert.deepEqual(expiredTokens(list, now).map((x) => x.id), ['newer-expired']);
	assert.equal(budgetToken(live, null)?.id, 'live-recent-use');
});

test('a picked token wins while it is live; once it expires the default comes back', () => {
	assert.equal(budgetToken(liveTokens(list, now), 'live-old-use')?.id, 'live-old-use');
	const later = new Date('2027-02-15T00:00:00Z');
	assert.equal(budgetToken(liveTokens(list, later), 'live-recent-use')?.id, 'live-old-use');
	assert.equal(budgetToken(liveTokens(list, new Date('2027-04-01T00:00:00Z')), null), null);
});

test('the page tool names the five scopes an unextracted page needs, in every language', async () => {
	const { dict } = await import('../src/lib/i18n/dict.ts');
	const tables: Record<string, { i2_tool_page: string }> = { en: dict.en, es: dict.es };
	for (const code of ['ca', 'de', 'fr', 'it', 'pt']) {
		tables[code] = (await import(`../src/lib/i18n/${code}.ts`))[code];
	}
	for (const [code, table] of Object.entries(tables)) {
		const text = table.i2_tool_page;
		// gate.rs PAGE_ALL_SCOPES; read:genome_raw and read:wearables are not needed
		for (const scope of ['read:labs', 'read:vitals', 'read:records', 'read:genome', 'read:sensitive']) {
			assert.ok(text.includes(scope), `${code}: ${scope} in ${text}`);
		}
		assert.ok(!text.includes('read:wearables') && !text.includes('genome_raw'), `${code}: ${text}`);
	}
});
