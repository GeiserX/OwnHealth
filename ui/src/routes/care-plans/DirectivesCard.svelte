<script lang="ts">
	// Care directives: active and retired ones, and every earlier version. A change is a new version;
	// retiring one keeps it in the history.
	import { untrack } from 'svelte';
	import '#lib/components/pages2/pages2.css';
	import { appForm } from '#lib/actions/appForm';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { ApiError } from '#lib/api/core';
	import {
		DIRECTIVE_MAX, DIRECTIVE_STATUSES, TITLE_MAX, listDirectives, retractDirective, saveDirective, type Directive
	} from '#lib/api/notes';
	import type { ProfileSummary } from '#lib/api/types';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { errText, Loader, tf } from '#lib/components/pages1/util.svelte';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { splitDirectives } from '#lib/logic/notes';

	let { profile, canWrite }: { profile: ProfileSummary; canWrite: boolean } = $props();

	const rows = new Loader<Directive[]>();
	const groups = $derived(splitDirectives(rows.data ?? []));
	const readable = $derived(profile.scopes.includes('read:records'));
	const writable = $derived(canWrite && readable);
	const editSensitive = $derived(profile.scopes.includes('read:sensitive') && !profile.break_glass);
	const day = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium', timeZone: 'UTC' }));

	let editor = $state<{ row: Directive | null; retracting?: boolean } | null>(null);
	let draft = $state({ title: '', body: '', status: 'active' as Directive['directive_status'], effective_on: '' });
	let reason = $state('');
	let error = $state<string | null>(null);
	let stale = $state(false);
	let busy = $state(false);
	let dialog: HTMLDialogElement | undefined = $state();

	function load() {
		const slug = profile.slug;
		return rows.run(async () => (await listDirectives(slug)).items, slug);
	}

	$effect(() => {
		if (readable) void load();
	});

	$effect(() => {
		if (editor && dialog && !dialog.open) dialog.showModal();
	});

	function open(row: Directive | null, retracting = false) {
		draft = untrack(() => ({
			title: row?.title ?? '',
			body: row?.body ?? '',
			status: row?.directive_status ?? 'active',
			effective_on: row?.effective_on ?? ''
		}));
		reason = '';
		error = null;
		stale = false;
		editor = { row, retracting };
	}

	function close() {
		if (busy) return;
		dialog?.close();
		editor = null;
	}

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		if (!editor || busy || stale) return;
		const row = editor.row;
		error = null;
		if (editor.retracting || row) {
			if (!reason.trim()) {
				error = t('cp_reason_required');
				return;
			}
		}
		if (!editor.retracting && (!draft.title.trim() || !draft.body.trim())) {
			error = t('dr_required');
			return;
		}
		busy = true;
		try {
			if (editor.retracting && row) {
				await withStepUp(() => retractDirective(profile.slug, row.id, reason.trim()));
			} else {
				await withStepUp(() =>
					saveDirective(
						profile.slug,
						{
							title: draft.title.trim(),
							body: draft.body.trim(),
							status: draft.status,
							effective_on: draft.effective_on || null,
							sensitivity: row?.sensitivity ?? [],
							reason: reason.trim() || undefined
						},
						row?.id
					)
				);
			}
			busy = false;
			close();
			void load();
		} catch (err) {
			if (err instanceof ApiError && row && (err.status === 409 || err.status === 404)) {
				stale = true;
				error = t('cp_stale');
				void load();
			} else {
				error = errText(err);
			}
		} finally {
			busy = false;
		}
	}
</script>

{#snippet entries(items: Directive[], editable: boolean)}
	{#each items as row (row.id)}
		<article class="entry" aria-label={row.title}>
			<div class="entry-head">
				<strong>{row.title}</strong>
				<span class="chip">{t('dr_status_' + row.directive_status)}</span>
				{#if row.sensitivity.length}<span class="chip">{t('i2_sens_chip')}</span>{/if}
				{#if row.lifecycle !== 'current'}<span class="chip">{t('med_st_' + row.lifecycle)}</span>{/if}
			</div>
			<div class="body">{row.body}</div>
			<dl>
				{#if row.effective_on}<div><dt>{t('dr_effective')}</dt><dd>{day.format(new Date(row.effective_on))}</dd></div>{/if}
				{#if row.lifecycle !== 'current' && row.status_reason && row.status_reason !== 'corrected'}
					<div><dt>{t('me_reason')}</dt><dd>{row.status_reason}</dd></div>
				{/if}
			</dl>
			{#if editable && writable && (editSensitive || row.sensitivity.length === 0)}
				<div class="p2row">
					<button type="button" class="btn sm" aria-haspopup="dialog" onclick={() => open(row)}>{t('me_correct')}</button>
					<button type="button" class="btn sm no" aria-haspopup="dialog" onclick={() => open(row, true)}>{t('me_retract')}</button>
				</div>
			{/if}
		</article>
	{:else}
		<div class="dim">{t('me_none')}</div>
	{/each}
{/snippet}

<section class="card care-card" aria-labelledby="care-directives">
	<div class="p2row card-head">
		<h2 id="care-directives">{t('dr_title')}</h2>
		{#if writable}<button type="button" class="btn sm" aria-haspopup="dialog" onclick={() => open(null)}>{t('dr_add')}</button>{/if}
	</div>
	<p class="muted lead">{t('dr_lead')}</p>
	{#if !readable}
		<p class="muted">{t('err_insufficient_scope')}</p>
	{:else if rows.error}
		<NotReady error={rows.error} onretry={load} />
	{:else if !rows.data}
		<div class="dim" role="status">{t('loading')}</div>
	{:else}
		<section aria-labelledby="dr-active">
			<h3 id="dr-active">{t('dr_active')}</h3>
			{@render entries(groups.active, true)}
		</section>
		{#if groups.retired.length}
			<section aria-labelledby="dr-retired">
				<h3 id="dr-retired">{t('dr_retired')}</h3>
				{@render entries(groups.retired, true)}
			</section>
		{/if}
		{#if groups.history.length}
			<details>
				<summary>{t('cp_version_history')}</summary>
				{@render entries(groups.history, false)}
			</details>
		{/if}
	{/if}
</section>

<dialog
	bind:this={dialog}
	class="p2dlg editor"
	aria-labelledby="dr-editor"
	oncancel={(event) => {
		event.preventDefault();
		close();
	}}
>
	{#if editor}
		<div class="card">
			<h3 id="dr-editor">{editor.row ? t(editor.retracting ? 'me_retract' : 'me_correct') + ' · ' + editor.row.title : t('dr_add')}</h3>
			<form use:appForm class="p2form" onsubmit={submit} use:focusOnOpen={{ oncancel: close }}>
				<fieldset disabled={busy}>
					{#if editor.retracting}
						<p class="muted">{t('cp_retract_note')}</p>
					{:else}
						<label>{t('dr_name')}<input class="p2in" autocomplete="off" bind:value={draft.title} maxlength={TITLE_MAX} required /></label>
						<label>
							{t('dr_text')}
							<textarea class="p2in" autocomplete="off" rows="6" bind:value={draft.body} maxlength={DIRECTIVE_MAX} required></textarea>
							<span class="dim">{tf('cp_preparation_limit', { max: DIRECTIVE_MAX })}</span>
						</label>
						<div class="fields">
							<label>
								{t('dr_status')}
								<select class="p2in" bind:value={draft.status}>
									{#each DIRECTIVE_STATUSES as status (status)}<option value={status}>{t('dr_status_' + status)}</option>{/each}
								</select>
							</label>
							<label>{t('dr_effective')}<input class="p2in" type="date" bind:value={draft.effective_on} /></label>
						</div>
					{/if}
					{#if editor.row}<label>{t('me_reason')}<input class="p2in" autocomplete="off" bind:value={reason} maxlength={TITLE_MAX} required /></label>{/if}
				</fieldset>
				{#if error}<div class="p2err" role="alert">{error}</div>{/if}
				<div class="p2row actions">
					<button class="btn sm" type="button" onclick={close} disabled={busy}>{t('i2_cancel')}</button>
					<button class="btn sm {editor.retracting ? 'no' : 'pri'}" type="submit" disabled={busy || stale}>
						{t(busy ? 'loading' : editor.retracting ? 'me_retract' : editor.row ? 'me_save_corr' : 'me_save')}
					</button>
				</div>
			</form>
		</div>
	{/if}
</dialog>

<style>
	.care-card section + section,
	details {
		border-top: 1px solid var(--line);
		margin-top: 12px;
		padding-top: 10px;
	}
	.card-head {
		justify-content: space-between;
		margin-bottom: 4px;
	}
	h2 {
		font-size: 14px;
		margin: 0;
	}
	.lead {
		font-size: 12px;
		margin: 0 0 8px;
	}
	.entry {
		padding: 9px 0;
		overflow-wrap: anywhere;
	}
	.entry + .entry {
		border-top: 1px solid var(--line);
	}
	.entry-head {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: 5px 8px;
	}
	.body {
		white-space: pre-wrap;
		margin: 6px 0;
	}
	dl {
		display: grid;
		gap: 4px;
		margin: 6px 0;
		font-size: 12px;
	}
	dl > div {
		display: grid;
		grid-template-columns: minmax(90px, 28%) 1fr;
		gap: 6px;
	}
	dt {
		color: var(--muted);
	}
	dd {
		margin: 0;
	}
	summary {
		cursor: pointer;
		color: var(--muted);
	}
	fieldset {
		display: grid;
		gap: 8px;
		padding: 0;
		border: 0;
		margin: 0;
		min-width: 0;
	}
	.fields {
		display: grid;
		grid-template-columns: repeat(2, minmax(0, 1fr));
		gap: 8px;
	}
	@media (max-width: 540px) {
		.fields {
			grid-template-columns: 1fr;
		}
	}
	textarea {
		resize: vertical;
	}
	.actions {
		justify-content: flex-end;
	}
	.editor {
		width: min(620px, 94vw);
		color-scheme: dark;
	}
</style>
