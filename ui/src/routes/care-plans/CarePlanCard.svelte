<script lang="ts">
	import '#lib/components/pages2/pages2.css';
	import { listCarePlans, type CarePlan, type CarePlanKind } from '#lib/api/care-plans';
	import { listRecords } from '#lib/api/manage';
	import type { ProfileSummary, RecordOut } from '#lib/api/types';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { errText, Loader } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { linkedId, linkTargets, splitVersions } from './care-plans';
	import CarePlanForm from './CarePlanForm.svelte';

	let { profile, kind, canWrite }: { profile: ProfileSummary; kind: CarePlanKind; canWrite: boolean } = $props();

	const appointments = $derived(kind === 'appointment');
	const heading = $derived(t(appointments ? 'cp_appointments' : 'cp_supplement_plans'));
	const addLabel = $derived(t(appointments ? 'cp_add_appointment' : 'cp_add_plan'));
	const rows = new Loader<CarePlan[]>();
	const links = new Loader<RecordOut[]>();
	const groups = $derived(splitVersions(rows.data ?? []));
	const targets = $derived(linkTargets(kind, links.data ?? []));
	const writable = $derived(canWrite && profile.scopes.includes('read:records'));
	const editSensitive = $derived(profile.scopes.includes('read:sensitive') && !profile.break_glass);
	const dateTime = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium', timeStyle: 'short' }));
	const dateOnly = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium', timeZone: 'UTC' }));

	let editor = $state<{ row: CarePlan | null; retracting?: boolean } | null>(null);
	let busy = $state(false);
	let dialog: HTMLDialogElement | undefined = $state();
	const dialogTitle = $derived(
		editor?.row ? t(editor.retracting ? 'me_retract' : 'me_correct') + ' · ' + rowTitle(editor.row) : addLabel
	);

	function load() {
		const slug = profile.slug;
		return rows.run(async () => (await listCarePlans(slug, kind)).items, slug);
	}

	function loadLinks() {
		const slug = profile.slug;
		return links.run(async () => (await listRecords(slug, appointments ? 'visit' : 'medication', true)).items, slug);
	}

	$effect(() => {
		if (profile.scopes.includes('read:records')) {
			void load();
			void loadLinks();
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

	function rowTitle(row: CarePlan) {
		return row.kind === 'appointment' ? row.title : row.name;
	}
</script>

{#snippet field(label: string, value: string | null)}
	{#if value}
		<div><dt>{t(label)}</dt><dd>{value}</dd></div>
	{/if}
{/snippet}

{#snippet entries(items: CarePlan[])}
	{#each items as row (row.id)}
		{@const link = linkedId(row)}
		{@const target = link ? targets.byId.get(link) : undefined}
		{@const isAppointment = row.kind === 'appointment'}
		<article class="entry" aria-label={rowTitle(row)}>
			<div class="entry-head">
				<strong>{rowTitle(row)}</strong>
				<span class="chip">{t(isAppointment ? 'cp_appointment_' + row.appointment_status : 'cp_decision_' + row.decision)}</span>
				{#if row.sensitivity.length}<span class="chip">{t('i2_sens_chip')}</span>{/if}
				{#if row.status !== 'current'}<span class="chip">{t('med_st_' + row.status)}</span>{/if}
			</div>
			<dl>
				{#if row.kind === 'appointment'}
					{@render field('cp_start_time', dateTime.format(new Date(row.starts_at)))}
					{@render field('cp_end_time', row.ends_at ? dateTime.format(new Date(row.ends_at)) : null)}
					{@render field('cp_provider', row.provider)}
					{@render field('cp_location', row.location)}
					{@render field('cp_preparation', row.prep)}
				{:else}
					{@render field('me_f_dose', row.dose_text)}
					{@render field('med_f_schedule', row.schedule_text)}
					{@render field('med_reason', row.reason_text)}
					{@render field('cp_start_date', row.starts_on ? dateOnly.format(new Date(row.starts_on)) : null)}
					{@render field('me_f_end', row.ends_on ? dateOnly.format(new Date(row.ends_on)) : null)}
				{/if}
				{#if link && (target || (!links.loading && !links.error))}
					<div>
						<dt>{t(isAppointment ? 'cp_linked_visit' : 'cp_linked_course')}</dt>
						<dd>
							{#if target}
								<a href={isAppointment ? '/timeline' : '/drug-check'}>{target.title || t('h1_ty_visit')}</a>
							{:else}
								{t('cp_link_unavailable')}
							{/if}
						</dd>
					</div>
				{/if}
				{#if row.status !== 'current'}
					{@render field('me_reason', row.status_reason === 'corrected' ? null : row.status_reason)}
				{/if}
			</dl>
			{#if isAppointment && row.status === 'current'}
				<div class="p2row">
					<a class="btn sm" href={'/notes?appointment=' + row.id}>{t('cp_visit_prep')}</a>
					<a class="btn sm" href={'/care-plans/questions?appointment=' + row.id}>{t('vq_open')}</a>
				</div>
			{/if}
			{#if writable && row.status === 'current' && (editSensitive || row.sensitivity.length === 0)}
				<div class="p2row">
					<button type="button" class="btn sm" aria-haspopup="dialog" onclick={() => (editor = { row })}>{t('me_correct')}</button>
					<button type="button" class="btn sm no" aria-haspopup="dialog" onclick={() => (editor = { row, retracting: true })}>{t('me_retract')}</button>
				</div>
			{/if}
		</article>
	{:else}
		<div class="dim">{t('me_none')}</div>
	{/each}
{/snippet}

<section class="card care-card" aria-labelledby={'care-' + kind}>
	<div class="p2row card-head">
		<h2 id={'care-' + kind}>{heading}</h2>
		{#if writable}
			<button type="button" class="btn sm" aria-haspopup="dialog" onclick={() => (editor = { row: null })}>{addLabel}</button>
		{/if}
	</div>
	{#if !profile.scopes.includes('read:records')}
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
		{#if appointments}
			<section aria-labelledby="care-planned">
				<h3 id="care-planned">{t('cp_planned_appointments')}</h3>
				{@render entries(groups.planned)}
			</section>
			<section aria-labelledby="care-completed">
				<h3 id="care-completed">{t('cp_completed_appointments')}</h3>
				{@render entries(groups.completed)}
			</section>
			{#if groups.cancelled.length}
				<section aria-labelledby="care-cancelled">
					<h3 id="care-cancelled">{t('cp_cancelled_appointments')}</h3>
					{@render entries(groups.cancelled)}
				</section>
			{/if}
		{:else}
			<p class="muted plan-note">{t('cp_plan_note')}</p>
			{@render entries(groups.plans)}
		{/if}
		{#if groups.history.length}
			<details>
				<summary>{t('cp_version_history')}</summary>
				{@render entries(groups.history)}
			</details>
		{/if}
	{/if}
</section>

<dialog
	bind:this={dialog}
	class="p2dlg editor"
	aria-labelledby={'care-editor-' + kind}
	oncancel={(event) => { event.preventDefault(); close(); }}
>
	{#if editor}
		{#key editor}
			<div class="card">
				<h3 id={'care-editor-' + kind}>{dialogTitle}</h3>
				<CarePlanForm
					profile={profile.slug}
					{kind}
					row={editor.row}
					retracting={editor.retracting ?? false}
					canChangeLink={!editor.row || editSensitive}
					{targets}
					loadingLinks={links.loading}
					linkError={links.error}
					onretrylinks={loadLinks}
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
	.care-card section + section,
	details {
		border-top: 1px solid var(--line);
		margin-top: 12px;
		padding-top: 10px;
	}
	.card-head {
		justify-content: space-between;
		margin-bottom: 8px;
	}
	h2 {
		font-size: 14px;
		margin: 0;
	}
	.plan-note {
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
