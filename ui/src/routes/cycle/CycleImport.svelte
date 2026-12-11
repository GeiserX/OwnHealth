<script lang="ts">
	import { commitImport, exportUrl, previewImport, type ImportOutcome, type ImportPlan } from '#lib/api/cycle';
	import { ApiError } from '#lib/api/core';
	import { errText, tf } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { conflictLines, rowSummary, writes } from './cycle';

	let { profile, canWrite, onimported }: { profile: string; canWrite: boolean; onimported: () => void } = $props();

	let file = $state<{ name: string; text: string } | null>(null);
	let plan = $state<ImportPlan | null>(null);
	let choices = $state<Record<number, 'keep' | 'replace'>>({});
	let busy = $state(false);
	let error = $state<string | null>(null);
	let outcome = $state<ImportOutcome | null>(null);
	const pending = $derived(plan ? conflictLines(plan).filter((l) => !choices[l]).length : 0);
	const writing = $derived(plan ? writes(plan, choices) : 0);

	function problemText(p: { code: string; message: string }) {
		const key = 'cy_pr_' + p.code;
		return t(key) !== key ? t(key) : p.message;
	}

	async function preview(name: string, text: string) {
		busy = true;
		error = null;
		outcome = null;
		plan = null;
		choices = {};
		try {
			plan = await previewImport(profile, text, name);
		} catch (err) {
			error = errText(err);
		} finally {
			busy = false;
		}
	}

	async function picked(event: Event & { currentTarget: HTMLInputElement }) {
		const f = event.currentTarget.files?.[0];
		event.currentTarget.value = '';
		if (!f) return;
		const text = await f.text();
		file = { name: f.name, text };
		await preview(f.name, text);
	}

	async function confirm() {
		const f = file;
		if (!f || !plan || busy) return;
		busy = true;
		error = null;
		try {
			const replaces = Object.values(choices).includes('replace');
			const done = await commitImport(profile, {
				csv: f.text,
				filename: f.name,
				fingerprint: plan.fingerprint,
				resolutions: choices,
				reason: replaces ? t('cy_import_reason') : null
			});
			outcome = done.outcome;
			plan = null;
			file = null;
			onimported();
		} catch (err) {
			if (err instanceof ApiError && err.code === 'stale_preview') {
				error = t('cy_import_stale');
				await preview(f.name, f.text);
				error = t('cy_import_stale');
			} else error = errText(err);
		} finally {
			busy = false;
		}
	}
</script>

<section class="card" aria-labelledby="cy-import">
	<div class="p2row head">
		<h2 id="cy-import">{t('cy_import')}</h2>
		<a class="btn sm" href={exportUrl(profile)} download="cycle.csv">{t('cy_export')}</a>
	</div>
	<p class="muted">{t('cy_import_intro')}</p>
	{#if canWrite}
		<label class="btn sm file">
			{t('cy_choose_file')}
			<input type="file" accept=".csv,text/csv,text/plain" onchange={picked} disabled={busy} />
		</label>
	{/if}
	{#if busy}<div class="dim" role="status">{t('loading')}</div>{/if}
	{#if error}<div class="p2err" role="alert">{error}</div>{/if}
	{#if outcome}
		<p role="status">
			{tf('cy_import_done', {
				days: outcome.days_added,
				periods: outcome.periods_added,
				replaced: outcome.days_replaced + outcome.periods_replaced,
				linked: outcome.linked
			})}
		</p>
	{/if}
	{#if plan && file}
		<h3>{file.name}</h3>
		<p class="dim">
			{tf('cy_counts', {
				new: plan.counts.new,
				unchanged: plan.counts.unchanged,
				corroborate: plan.counts.corroborate,
				conflict: plan.counts.conflict,
				invalid: plan.counts.invalid
			})}
		</p>
		{#if plan.unknown_columns.length}
			<p class="dim">{tf('cy_unknown_cols', { cols: plan.unknown_columns.join(', ') })}</p>
		{/if}
		<div class="scroll">
			<table>
				<thead>
					<tr><th scope="col">{t('cy_line')}</th><th scope="col">{t('cy_row_kind')}</th><th scope="col">{t('cy_row_values')}</th><th scope="col">{t('cy_row_result')}</th></tr>
				</thead>
				<tbody>
					{#each plan.rows as row (row.line)}
						<tr class={row.action}>
							<td>{row.line}</td>
							<td>{t('cy_rec_' + row.record)}</td>
							<td>
								{rowSummary(row.values)}
								{#if row.ignored.length}<div class="dim">{tf('cy_ignored', { fields: row.ignored.join(', ') })}</div>{/if}
							</td>
							<td>
								<strong>{t('cy_act_' + row.action)}</strong>
								{#each row.problems as p, i (i)}<div class="p2err">{problemText(p)}</div>{/each}
								{#if row.action === 'conflict'}
									<div class="dim">{t('cy_stored')}: {rowSummary(row.existing)}</div>
									<fieldset class="choice">
										<legend class="dim">{tf('cy_choice_for', { line: row.line })}</legend>
										<label><input type="radio" name={'cy-' + row.line} value="keep" bind:group={choices[row.line]} /> {t('cy_keep')}</label>
										<label><input type="radio" name={'cy-' + row.line} value="replace" bind:group={choices[row.line]} /> {t('cy_replace')}</label>
									</fieldset>
								{/if}
							</td>
						</tr>
					{/each}
				</tbody>
			</table>
		</div>
		{#if pending}<p class="dim">{tf('cy_pending', { n: pending })}</p>{/if}
		<div class="p2row actions">
			<button class="btn sm" type="button" onclick={() => { plan = null; file = null; }} disabled={busy}>{t('i2_cancel')}</button>
			{#if writing}
				<button class="btn sm pri" type="button" onclick={confirm} disabled={busy}>{t('cy_import_confirm')}</button>
			{:else}
				<span class="dim">{t('cy_import_nothing')}</span>
			{/if}
		</div>
	{/if}
</section>

<style>
	.head {
		justify-content: space-between;
	}
	h2 {
		font-size: 14px;
		margin: 0;
	}
	h3 {
		font-size: 13px;
		margin: 10px 0 4px;
		overflow-wrap: anywhere;
	}
	.file {
		position: relative;
		cursor: pointer;
	}
	.file input {
		position: absolute;
		inset: 0;
		opacity: 0;
		cursor: pointer;
	}
	.file:focus-within {
		outline: 2px solid var(--accent, currentColor);
	}
	.scroll {
		overflow-x: auto;
	}
	table {
		width: 100%;
		border-collapse: collapse;
		font-size: 12px;
	}
	th,
	td {
		text-align: left;
		vertical-align: top;
		padding: 5px 6px;
		border-top: 1px solid var(--line);
	}
	th {
		color: var(--muted);
		font-weight: 500;
	}
	.choice {
		border: 0;
		padding: 0;
		margin: 4px 0 0;
		display: flex;
		flex-wrap: wrap;
		gap: 4px 12px;
	}
	.actions {
		justify-content: flex-end;
		margin-top: 8px;
	}
</style>
