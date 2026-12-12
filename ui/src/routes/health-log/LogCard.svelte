<script lang="ts">
	import '#lib/components/pages2/pages2.css';
	import { cycleLinks, listLog, type LogRecord } from '#lib/api/health-log';
	import { listRecords } from '#lib/api/manage';
	import type { ProfileSummary } from '#lib/api/types';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { errText, Loader } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { amount, elapsedMinutes, fieldKey, optionKey, split, when, type FieldUi, type KindUi, type LinkOption } from './kinds';
	import LogForm from './LogForm.svelte';

	let { profile, spec, canWrite }: { profile: ProfileSummary; spec: KindUi; canWrite: boolean } = $props();

	const rows = new Loader<LogRecord[]>();
	const links = new Loader<Record<string, LinkOption[]>>();
	const groups = $derived(split(rows.data ?? []));
	const linkFields = $derived(spec.fields.filter((f) => f.type === 'link'));
	const readable = $derived(profile.scopes.includes('read:records'));
	const writable = $derived(canWrite && readable);
	const editSensitive = $derived(profile.scopes.includes('read:sensitive') && !profile.break_glass);
	const dateTime = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium', timeStyle: 'short' }));
	const dateOnly = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium', timeZone: 'UTC' }));
	const duration = $derived(new Intl.NumberFormat(intlLocale(i18n.lang), { style: 'unit', unit: 'minute', maximumFractionDigits: 2 }));
	const heading = $derived(t(`hl_${spec.kind}_title`));
	const addLabel = $derived(t(`hl_${spec.kind}_add`));

	let editor = $state<{ row: LogRecord | null; retracting?: boolean } | null>(null);
	let busy = $state(false);
	let dialog: HTMLDialogElement | undefined = $state();
	const dialogTitle = $derived(
		editor?.row ? t(editor.retracting ? 'me_retract' : 'me_correct') + ' · ' + title(editor.row) : addLabel
	);

	function load() {
		const slug = profile.slug;
		return rows.run(async () => (await listLog(slug, spec.collection)).items, slug);
	}

	function loadLinks() {
		const slug = profile.slug;
		const allowCycle = editSensitive;
		return links.run(async () => {
			const out: Record<string, LinkOption[]> = {};
			for (const field of linkFields) {
				if (!field.recordKind) continue;
				if (field.recordKind === 'cycle_entry') {
					if (allowCycle) {
						const { items } = await cycleLinks(slug);
						out[field.name] = items
							.filter((r) => r.lifecycle === 'current' || r.lifecycle === 'superseded')
							.map((r) => ({ id: r.id, title: r.lifecycle === 'current' ? r.date : r.date + ' · ' + t('med_st_superseded') }));
					}
					continue;
				}
				const items = (await listRecords(slug, field.recordKind, true)).items;
				out[field.name] = items
					.filter((item) => item.status === 'current' || item.status === 'superseded')
					.map((record) => ({ id: record.id, title: record.title, record }));
			}
			return out;
		}, slug);
	}

	$effect(() => {
		if (readable) {
			void load();
			if (linkFields.length) void loadLinks();
		}
	});

	$effect(() => {
		if (editor && dialog && !dialog.open) dialog.showModal();
	});

	function close() {
		if (busy) return;
		dialog?.close();
		editor = null;
	}

	function saved() {
		busy = false;
		close();
		void load();
	}

	function title(row: LogRecord): string {
		const value = row[spec.titleField];
		return typeof value === 'string' && value ? value : t(`hl_${spec.kind}_untitled`);
	}

	function shown(field: FieldUi, row: LogRecord): string | null {
		const value = row[field.name];
		if (value === null || value === undefined || value === '') return null;
		if (field.type === 'datetime') return dateTime.format(new Date(String(value)));
		if (field.type === 'date') return dateOnly.format(new Date(String(value)));
		if (field.type === 'enum') return t(optionKey(spec.kind, field.name, String(value)));
		if (field.type === 'list' && Array.isArray(value)) return value.join(' · ');
		if (field.type === 'number' || field.type === 'int') return typeof value === 'number' ? amount(value, intlLocale(i18n.lang)) : String(value);
		if (field.type === 'link') {
			const target = (links.data?.[field.name] ?? []).find((r) => r.id === value);
			return target ? target.title : t('hl_link_unavailable');
		}
		return String(value);
	}

	/** The fields listed under a record: everything but its title and chip. */
	const details = $derived(spec.fields.filter((f) => f.name !== spec.titleField && f.name !== spec.chipField));
</script>

{#snippet entries(items: LogRecord[])}
	{#each items as row (row.id)}
		{@const at = when(spec, row)}
		{@const minutes = elapsedMinutes(row)}
		<article class="entry" aria-label={title(row)}>
			<div class="entry-head">
				<strong>{title(row)}</strong>
				{#if spec.chipField && typeof row[spec.chipField] === 'string'}
					<span class="chip">{t(optionKey(spec.kind, spec.chipField, String(row[spec.chipField])))}</span>
				{/if}
				{#if row.sensitivity.length}<span class="chip">{t('i2_sens_chip')}</span>{/if}
				{#if row.status !== 'current'}<span class="chip">{t('med_st_' + row.status)}</span>{/if}
				{#if at}<span class="dim when">{(at.length === 10 ? dateOnly : dateTime).format(new Date(at))}</span>{/if}
			</div>
			<dl>
				{#each details as field (field.name)}
					{@const value = shown(field, row)}
					{#if value}
						<div><dt>{t(fieldKey(spec.kind, field.name))}</dt><dd>{value}</dd></div>
					{/if}
				{/each}
				{#if minutes !== null}
					<div><dt>{t('hl_symptom_episode_duration')}</dt><dd>{duration.format(minutes)}</dd></div>
				{/if}
				{#if row.status !== 'current' && row.status_reason && row.status_reason !== 'corrected'}
					<div><dt>{t('me_reason')}</dt><dd>{row.status_reason}</dd></div>
				{/if}
			</dl>
			{#if writable && row.status === 'current' && (editSensitive || row.sensitivity.length === 0)}
				<div class="p2row">
					<button type="button" class="btn sm" aria-haspopup="dialog" onclick={() => (editor = { row })}>{t('me_correct')}</button>
					<button type="button" class="btn sm no" aria-haspopup="dialog" onclick={() => (editor = { row, retracting: true })}>{t('me_retract')}</button>
				</div>
			{/if}
		</article>
	{:else}
		<div class="dim">{t(`hl_${spec.kind}_empty`)}</div>
	{/each}
{/snippet}

<section class="card log-card" aria-labelledby={'hl-' + spec.kind}>
	<div class="p2row card-head">
		<h2 id={'hl-' + spec.kind}>{heading}</h2>
		{#if writable}
			<button type="button" class="btn sm" aria-haspopup="dialog" onclick={() => (editor = { row: null })}>{addLabel}</button>
		{/if}
	</div>
	<p class="muted note">{t(`hl_${spec.kind}_note`)}</p>
	{#if !readable}
		<p class="muted">{t('err_insufficient_scope')}</p>
	{:else if rows.error}
		<NotReady error={rows.error} onretry={load} />
	{:else if rows.loading && !rows.data}
		<div class="dim" role="status">{t('loading')}</div>
	{:else if rows.data}
		{#if links.error}
			<div class="p2row">
				<span class="p2err" role="alert">{errText(links.error)}</span>
				<button type="button" class="btn sm" onclick={loadLinks}>{t('retry')}</button>
			</div>
		{/if}
		{@render entries(groups.current)}
		{#if groups.history.length}
			<details>
				<summary>{t('hl_history')}</summary>
				{@render entries(groups.history)}
			</details>
		{/if}
	{/if}
</section>

<dialog
	bind:this={dialog}
	class="p2dlg editor"
	aria-labelledby={'hl-editor-' + spec.kind}
	oncancel={(event) => { event.preventDefault(); close(); }}
>
	{#if editor}
		{#key editor}
			<div class="card">
				<h3 id={'hl-editor-' + spec.kind}>{dialogTitle}</h3>
				<LogForm
					profile={profile.slug}
					{spec}
					row={editor.row}
					retracting={editor.retracting ?? false}
					canChangeLink={!editor.row || editSensitive}
					targets={links.data ?? {}}
					loadingLinks={links.loading}
					onstale={load}
					onsaved={saved}
					oncancel={close}
					bind:busy
				/>
			</div>
		{/key}
	{/if}
</dialog>

<style>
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
	.note {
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
	.when {
		font-size: 12px;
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
		white-space: pre-wrap;
	}
	summary {
		cursor: pointer;
		color: var(--muted);
	}
	.editor {
		width: min(620px, 94vw);
		color-scheme: dark;
	}
</style>
