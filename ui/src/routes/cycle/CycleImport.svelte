<script lang="ts" generics="K">
	import { commitImport, exportUrl, previewImport, type ImportOutcome, type ImportPlan } from '#lib/api/cycle';
	import { ApiError } from '#lib/api/core';
	import { errText, tf } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { codedText, conflictLines, replaceClashes, rowValues, writes, type Words } from './cycle';

	// The page keys this component on the profile, so a file and its preview never outlive the
	// profile they were read for. A confirmation takes the page's key when it is sent (`begin`) and
	// hands it back when it lands: the page applies it only if that profile is still the one shown.
	let {
		profile,
		canWrite,
		begin,
		onimported
	}: { profile: string; canWrite: boolean; begin: () => K; onimported: (started: K) => void } = $props();
	const words: Words = { t, tf, get locale() { return intlLocale(i18n.lang); } };

	let file = $state<{ name: string; text: string } | null>(null);
	let plan = $state<ImportPlan | null>(null);
	let choices = $state<Record<number, 'keep' | 'replace'>>({});
	let busy = $state(false);
	let error = $state<string | null>(null);
	let outcome = $state<ImportOutcome | null>(null);
	let reason = $state('');
	const pending = $derived(plan ? conflictLines(plan).filter((l) => !choices[l]).length : 0);
	const writing = $derived(plan ? writes(plan, choices) : 0);
	const replacing = $derived(Object.values(choices).includes('replace'));
	const clashes = $derived(plan ? replaceClashes(plan, choices) : []);
	const ready = $derived(writing > 0 && !clashes.length && (!replacing || reason.trim() !== ''));

	function failText(err: unknown): string {
		return (err instanceof ApiError && codedText(err.code, err.detail, words)) || errText(err);
	}

	function problemText(p: { code: string; message: string; values?: string[]; more?: number }) {
		const key = 'cy_pr_' + p.code;
		if (t(key) === key) return p.message;
		// The refused values (unknown symptom IDs) are named after the localized text.
		return p.values?.length ? `${t(key)} ${p.values.join(', ')}${p.more ? ` (+${p.more})` : ''}` : t(key);
	}

	/** Loads a preview of the file; false when it failed (its error is then on screen). */
	async function preview(name: string, text: string): Promise<boolean> {
		busy = true;
		error = null;
		outcome = null;
		plan = null;
		choices = {};
		try {
			plan = await previewImport(profile, text, name);
			return true;
		} catch (err) {
			error = failText(err);
			return false;
		} finally {
			busy = false;
		}
	}

	async function picked(event: Event & { currentTarget: HTMLInputElement }) {
		const f = event.currentTarget.files?.[0];
		event.currentTarget.value = '';
		if (!f) return;
		busy = true;
		file = null;
		plan = null;
		outcome = null;
		error = null;
		reason = '';
		try {
			const bytes = await f.arrayBuffer();
			// Keep a UTF-8 BOM in the original document. The server strips it for parsing.
			const text = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(bytes);
			file = { name: f.name, text };
			await preview(f.name, text);
		} catch (err) {
			error = err instanceof TypeError ? t('cy_err_csv_not_utf8') : errText(err);
		} finally {
			busy = false;
		}
	}

	async function confirm() {
		const f = file;
		if (!f || !plan || busy || !ready) return;
		busy = true;
		error = null;
		const started = begin();
		try {
			const done = await commitImport(profile, {
				csv: f.text,
				filename: f.name,
				fingerprint: plan.fingerprint,
				resolutions: choices,
				reason: replacing ? reason.trim() : null
			});
			outcome = done.outcome;
			plan = null;
			file = null;
			reason = '';
			onimported(started);
		} catch (err) {
			if (err instanceof ApiError && err.code === 'stale_preview') {
				// Only a new preview may claim one is shown; a failed one keeps its own error.
				if (await preview(f.name, f.text)) error = t('cy_import_stale');
			} else error = failText(err);
		} finally {
			busy = false;
		}
	}
</script>

<section class="card import" aria-labelledby="cy-import">
	<div class="p2row head">
		<h2 id="cy-import">{t('cy_import')}</h2>
		<!-- the server names the file: cycle.csv, or cycle.zip when the export is split into parts -->
		<a class="btn sm" href={exportUrl(profile)} download>{t('cy_export')}</a>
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
							<td class="vals">
								{#if row.action === 'conflict'}<div class="dim">{t('cy_in_file')}</div>{/if}
								{#each rowValues(row.values, words) as v, i (i)}<div>{v}</div>{/each}
								{#if row.ignored.length}<div class="dim">{tf('cy_ignored', { fields: row.ignored.join(', ') })}</div>{/if}
							</td>
							<td>
								<strong>{t('cy_act_' + row.action)}</strong>
								{#each row.problems as p, i (i)}<div class="p2err">{problemText(p)}</div>{/each}
								{#if row.same_record?.length}
									<div class="dim">{tf('cy_same_record', { lines: [row.line, ...row.same_record].join(', ') + (row.same_record_more ? ' …' : '') })}</div>
								{/if}
								{#if row.action === 'conflict'}
									<div class="stored">
										<div class="dim">{t('cy_stored')}</div>
										{#each rowValues(row.existing, words) as v, i (i)}<div>{v}</div>{/each}
									</div>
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
		{#each clashes as lines (lines.join(','))}<p class="p2err" role="alert">{tf('cy_err_one_replacement', { lines: lines.join(', ') })}</p>{/each}
		{#if replacing}
			<label class="reason">
				{t('cy_reason_label')}
				<input type="text" autocomplete="off" bind:value={reason} placeholder={t('cy_import_reason')} maxlength="500" required />
			</label>
		{/if}
		<div class="p2row actions">
			<button class="btn sm" type="button" onclick={() => { plan = null; file = null; reason = ''; }} disabled={busy}>{t('i2_cancel')}</button>
			{#if writing}
				<button class="btn sm pri" type="button" onclick={confirm} disabled={busy || !ready}>{t('cy_import_confirm')}</button>
			{:else}
				<span class="dim">{t('cy_import_nothing')}</span>
			{/if}
		</div>
	{/if}
</section>

<style>
	.import {
		min-width: 0;
		max-width: 100%;
	}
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
		max-width: 100%;
	}
	.vals,
	.stored {
		overflow-wrap: anywhere;
	}
	.stored {
		margin-top: 4px;
	}
	.reason {
		display: grid;
		gap: 4px;
		margin-top: 8px;
		font-size: 12px;
	}
	.reason input {
		min-width: 0;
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
