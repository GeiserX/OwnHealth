// The doctor summary screen: options chosen for one person never carry over to another.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const page = readFileSync(new URL('../src/routes/summary/+page.svelte', import.meta.url), 'utf8');

test('summary: a change of profile clears the sensitive tick, so it is chosen again for each person', () => {
	const effects = [...page.matchAll(/\$effect\(\(\) => \{([\s\S]*?)\n\t\}\);/g)].map((m) => m[1]);
	const onProfile = effects.filter((body) => /void prof\?\.slug;/.test(body));
	assert.equal(onProfile.length, 1, 'one effect runs on a change of profile');
	assert.match(onProfile[0], /\bsensitive = false;/);
});

test('summary: the IPS (FHIR) button asks the export for the IPS in the language of the sheet', () => {
	const manage = readFileSync(new URL('../src/lib/api/manage.ts', import.meta.url), 'utf8');
	assert.match(page, /exportIps\(slug, lang\)/);
	assert.match(manage, /\{ fmt: 'ips', lang \}/);
	assert.match(manage, /SUMMARY_SPECIALTIES = \[[^\]]*'ips'\]/);
});

test('summary: a passkey prompt that was closed leaves the page as it was, for the sheet, the IPS file and the emergency card', () => {
	const card = readFileSync(new URL('../src/routes/summary/IceCard.svelte', import.meta.url), 'utf8');
	const cancelled = String.raw`\(e instanceof ApiError && e\.code === 'step_up_required'\) \|\| passkeyClosed\(e\)`;
	assert.match(page, new RegExp(String.raw`if \(!\(${cancelled}\)\) error = e;`));
	assert.match(page, new RegExp(String.raw`if \(!\(${cancelled}\)\) ipsNote = 'failed';`));
	assert.match(card, new RegExp(String.raw`if \(!mounted \|\| ${cancelled}\) return;`));
});
