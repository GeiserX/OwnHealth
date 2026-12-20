// The menu listed every view in one flat column, with Import & review fifteenth. It is drawn in
// sections now: the dashboard alone, then the ways to add data, then records, care and sharing.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { NAV, NAV_GROUPS, navFor, navGroups } from '../src/lib/nav.ts';
import { dict } from '../src/lib/i18n/dict.ts';

test('every view sits in a known section, and every section has a view', () => {
	const ids = NAV_GROUPS.map((g) => g.id);
	for (const n of NAV) assert.ok(ids.includes(n.group), `${n.path} -> ${n.group}`);
	for (const id of ids) assert.ok(NAV.some((n) => n.group === id), id);
});

test('the dashboard stands alone, and the ways to add data come right after it', () => {
	const flat = navGroups(NAV).flatMap((g) => g.items.map((n) => n.path));
	assert.deepEqual(flat.slice(0, 4), ['/', '/import-review', '/inbox', '/connections']);
	assert.equal(flat.length, NAV.length);
	assert.equal(NAV_GROUPS[0].key, undefined);
});

test('every heading has a label in English and Spanish, and a section without views drops out', () => {
	for (const g of NAV_GROUPS.slice(1)) {
		assert.ok(g.key && dict.en[g.key as keyof typeof dict.en], g.id);
		assert.ok(g.key && dict.es[g.key as keyof typeof dict.es], g.id);
	}
	assert.deepEqual(navGroups(NAV.filter((n) => n.group !== 'care')).map((g) => g.id), ['home', 'data', 'records', 'share']);
	assert.ok(navGroups(navFor(false)).find((g) => g.id === 'share')!.items.every((n) => n.path !== '/links'));
});

test('the layout draws the sections with their headings as group labels', () => {
	const layout = readFileSync(new URL('../src/routes/+layout.svelte', import.meta.url), 'utf8');
	assert.match(layout, /role=\{g\.key \? 'group' : undefined\} aria-labelledby=\{g\.key \? `ng-\$\{g\.id\}` : undefined\}/);
	assert.match(layout, /id="ng-\{g\.id\}">\{t\(g\.key\)\}/);
});
