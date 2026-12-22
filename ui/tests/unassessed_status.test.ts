import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import * as health from '../src/lib/logic/health.ts';

const read = (rel: string) => readFileSync(new URL(rel, import.meta.url), 'utf8');

test('statusLabelKey maps nodata with measured data to unassessed and empty nodata to nodata', () => {
	const fn = (health as Record<string, unknown>).statusLabelKey as
		| ((status: string, hasData?: boolean) => string)
		| undefined;
	assert.equal(typeof fn, 'function', 'statusLabelKey helper must be exported from logic/health.ts');
	assert.equal(fn!('nodata', true), 'unassessed');
	assert.equal(fn!('nodata', false), 'nodata');
	assert.equal(fn!('nodata'), 'nodata');
	assert.equal(fn!('ok', true), 'ok');
	assert.equal(fn!('watch', true), 'watch');
	assert.equal(fn!('out', true), 'out');
	assert.equal(fn!('stale', true), 'stale');
	assert.equal(fn!('info', false), 'info');
});

test('StatusChip, overview, biomarkers, and DrugCheckCard route marker status through hasData / statusLabelKey', () => {
	const chip = read('../src/lib/components/StatusChip.svelte');
	assert.match(chip, /statusLabelKey\(status,\s*hasData\)/, 'StatusChip must use statusLabelKey(status, hasData)');

	const overview = read('../src/routes/+page.svelte');
	assert.match(overview, /<StatusChip status=\{s\.status\} hasData=\{s\.markers\.length > 0\} \/>/);
	assert.match(overview, /statusLabelKey\(m\.status,\s*true\)/);

	const bio = read('../src/routes/biomarkers/+page.svelte');
	assert.match(bio, /<StatusChip status=\{statusOf\.get\(g\.latest\.alias_group\)!\} hasData=\{true\} \/>/);
	assert.match(bio, /<StatusChip status=\{marker\.status\} hasData=\{true\} \/>/);
	assert.match(bio, /statusLabelKey\(m\.status,\s*true\)/);
	// The latest result with no card marker, no status and no flag reads Unassessed, numeric or not:
	// the rules engine counts every stored result as data (`Marker::has_data`), and /trend sends a
	// text result (`1/160`, `Negative`) as `value: null` with its `printed` text.
	assert.match(bio, /\{:else if last\.flag\}<LabFlagChip code=\{last\.flag\} \/>\{:else\}<StatusChip status="nodata" hasData=\{true\} \/>\{\/if\}/);
	assert.doesNotMatch(bio, /\{:else if last\.value != null\}<StatusChip status="nodata"/);
	// The list follows the same rule: a row whose marker is not among the capped dashboard rows reads
	// its flag, else Unassessed, never a dash, so the list and the detail page agree.
	// Unassessed only once the dashboard answered: while it loads the row says so, and when it failed
	// the row shows no status word and the list offers the retry.
	assert.match(
		bio,
		/\{:else if g\.latest\.interpretation\}<LabFlagChip code=\{g\.latest\.interpretation\} \/><AssumedNote compact list=\{g\.latest\.assumptions\} \/>\s*\{:else if !dash\.data && dash\.loading\}[^\n]*\{t\('loading'\)\}[^\n]*\s*\{:else if !dash\.data && dash\.error\}[^\n]*\s*\{:else\}<StatusChip status="nodata" hasData=\{true\} \/>\{\/if\}/
	);
	assert.match(bio, /\{#if !dash\.data && dash\.error\}\s*<!--[^>]*-->\s*<NotReady error=\{dash\.error\} onretry=\{loadDashboard\} \/>/);
	assert.doesNotMatch(bio, /<span class="dim">—<\/span>\{\/if\}\s*<\/td>\s*<td class="mono muted ph-hide">/);

	const drug = read('../src/lib/components/DrugCheckCard.svelte');
	assert.match(drug, /<StatusChip status=\{l\.status\} hasData=\{l\.value != null\} \/>/);
});
