<script lang="ts">
	// Notes: the current state and the profile narrative first, then every other note. ?appointment=
	// shows the notes that prepare for or follow one appointment (linked from Care plans).
	import '#lib/components/pages2/pages2.css';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { listCarePlans, type Appointment } from '#lib/api/care-plans';
	import { ApiError } from '#lib/api/core';
	import { listRecords } from '#lib/api/manage';
	import { listNotes, SINGLETON_KINDS, type NoteDetail, type NoteSummary } from '#lib/api/notes';
	import type { RecordOut } from '#lib/api/types';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import SourcePanel from '#lib/components/pages1/SourcePanel.svelte';
	import { Loader } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { groupNotes } from '#lib/logic/notes';
	import { app, currentProfile } from '#lib/state/app.svelte';
	import NoteForm from './NoteForm.svelte';
	import NoteView from './NoteView.svelte';

	const CITABLE: RecordOut['kind'][] = ['condition', 'medication', 'allergy', 'immunization', 'procedure', 'visit'];

	const profile = $derived(currentProfile());
	const appointmentFilter = $derived(page.url.searchParams.get('appointment'));
	const readable = $derived(!!profile && profile.scopes.includes('read:records'));
	const writable = $derived(readable && profile?.role !== 'viewer' && app.me?.auth.kind !== 'token');
	const editSensitive = $derived(!!profile && profile.scopes.includes('read:sensitive') && !profile.break_glass);
	// A current state or narrative this person cannot see may exist, so only someone who sees every
	// version may start one (the server answers alike either way).
	const startSingleton = $derived(writable && editSensitive);
	const notes = new Loader<NoteSummary[]>();
	const appointments = new Loader<Appointment[]>();
	const records = new Loader<RecordOut[]>();
	const groups = $derived(groupNotes(notes.data ?? []));
	// A failed lookup of what a note can link or cite; a scope this person lacks is not a failure.
	const linksError = $derived([records.error, appointments.error].find((error) => error && !(error instanceof ApiError && error.status === 403)) ?? null);
	const current = $derived((appointments.data ?? []).filter((row) => row.status === 'current'));
	const shownAppointment = $derived(appointmentFilter ? (appointments.data ?? []).find((row) => row.id === appointmentFilter) : undefined);
	const labels = $derived(new Map((records.data ?? []).map((row) => [row.src, row.title || t('notes_cite_unknown')])));
	const citable = $derived((records.data ?? []).filter((row) => row.status === 'current').map((row) => ({ src: row.src, name: row.title || t('notes_cite_unknown') })));
	const taken = $derived(SINGLETON_KINDS.filter((kind) => (notes.data ?? []).some((row) => row.kind === kind && row.status === 'current')));
	const when = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium' }));

	let opened = $state<string | null>(null);
	let editor = $state<{ row: NoteDetail | null; kind: string; retracting?: boolean; from?: NoteDetail } | null>(null);
	let busy = $state(false);
	let dialog: HTMLDialogElement | undefined = $state();
	let viewKey = $state(0);

	function load() {
		if (!profile) return;
		const slug = profile.slug;
		const filter = appointmentFilter;
		const query = { lifecycle: 'all' as const, ...(filter ? { appointment_id: filter } : {}) };
		void notes.run(async () => (await listNotes(slug, query)).items, slug + (filter ?? ''));
	}

	function loadLinks() {
		if (!profile) return;
		const slug = profile.slug;
		void appointments.run(async () => (await listCarePlans(slug, 'appointment')).items, slug);
		void records.run(async () => (await Promise.all(CITABLE.map((kind) => listRecords(slug, kind)))).flatMap((answer) => answer.items), slug);
	}

	$effect(() => {
		if (readable) {
			load();
			loadLinks();
		}
	});

	// ?appointment= names an appointment of the profile it was opened from; another profile's notes
	// start unfiltered, so a new note does not link that appointment.
	let filterProfile: string | null = null;
	$effect(() => {
		const slug = profile?.slug;
		if (!slug) return;
		if (appointmentFilter && filterProfile !== null && slug !== filterProfile) {
			void goto('/notes', { replace: true, reset: false });
		}
		filterProfile = slug;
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
		viewKey++;
		load();
	}

	function write(kind: string) {
		retryLinks();
		editor = { row: null, kind };
	}

	/** Look the appointments and citable records up again when an earlier lookup failed. */
	function retryLinks() {
		if (linksError) loadLinks();
	}

	function noteName(row: NoteSummary) {
		return row.title || t('notes_kind_' + row.kind);
	}

	/** Whether this person can write a retracted note's text again: a sensitive one needs sensitive
	 * access, and a current state or narrative is either replaced (one they see) or started. */
	function restorable(row: NoteSummary) {
		if (!writable || (!editSensitive && row.sensitivity.length > 0)) return false;
		return !SINGLETON_KINDS.includes(row.kind) || startSingleton || taken.includes(row.kind);
	}
</script>

{#snippet viewer(row: NoteSummary)}
	{#if profile}
		{#key viewKey}
			<NoteView
				{profile}
				id={row.id}
				{labels}
				editable={writable && (editSensitive || row.sensitivity.length === 0)}
				onedit={(note) => {
					retryLinks();
					editor = { row: note, kind: note.kind };
				}}
				onretract={(note) => (editor = { row: note, kind: note.kind, retracting: true })}
				onrestore={restorable(row) ? (note) => (editor = { row: null, kind: note.kind, from: note }) : undefined}
			/>
		{/key}
	{/if}
{/snippet}

{#snippet entry(row: NoteSummary)}
	<article class="entry" aria-labelledby={'nt-row-' + row.id}>
		<div class="entry-head">
			<strong id={'nt-row-' + row.id}>{noteName(row)}</strong>
			{#if row.title}<span class="chip">{t('notes_kind_' + row.kind)}</span>{/if}
			{#if row.sensitivity.length}<span class="chip">{t('i2_sens_chip')}</span>{/if}
			<span class="dim">{when.format(new Date(row.written_at))}</span>
			<button
				type="button"
				class="btn sm open"
				aria-expanded={opened === row.id}
				aria-controls={'nt-view-' + row.id}
				onclick={() => (opened = opened === row.id ? null : row.id)}>{t('notes_open')}</button>
		</div>
		{#if opened === row.id}
			<div id={'nt-view-' + row.id} class="view">{@render viewer(row)}</div>
		{/if}
	</article>
{/snippet}

{#snippet pinned(row: NoteSummary | null, kind: string, empty: string)}
	<section class="card pinned" aria-labelledby={'nt-' + kind}>
		<div class="p2row head">
			<h2 id={'nt-' + kind}>{t('notes_kind_' + kind)}</h2>
		</div>
		{#if row}
			{@render viewer(row)}
		{:else}
			<p class="dim">{t(empty)}</p>
			{#if startSingleton}
				<button type="button" class="btn sm pri" aria-haspopup="dialog" onclick={() => write(kind)}>{t('notes_write')}</button>
			{:else if writable}
				<p class="dim">{t('notes_start_needs_sensitive')}</p>
			{/if}
		{/if}
	</section>
{/snippet}

<div class="ph">
	<div>
		<h1>{t('notes_nav')}</h1>
		{#if profile}<div class="sub">{profile.display_name}</div>{/if}
	</div>
	{#if writable}
		<button type="button" class="btn" aria-haspopup="dialog" onclick={() => write(appointmentFilter ? 'visit_prep' : 'note')}>{t('notes_add')}</button>
	{/if}
</div>

{#if profile}
	<p class="muted lead">{t('notes_lead')}</p>
	{#if !readable}
		<p class="muted">{t('err_insufficient_scope')}</p>
	{:else if notes.error}
		<NotReady error={notes.error} onretry={load} />
	{:else if !notes.data}
		<div class="dim" role="status">{t('loading')}</div>
	{:else}
		{#if linksError}
			<NotReady error={linksError} onretry={loadLinks} />
		{/if}
		{#if appointmentFilter}
			<div class="p2row filter">
				<strong>{t('notes_for_appointment')}{shownAppointment ? ': ' + shownAppointment.title + ' · ' + when.format(new Date(shownAppointment.starts_at)) : ''}</strong>
				<a class="btn sm" href="/notes">{t('notes_show_all')}</a>
			</div>
		{:else}
			<div class="pins">
				{@render pinned(groups.currentState, 'current_state', 'notes_current_none')}
				{@render pinned(groups.narrative, 'profile_narrative', 'notes_narrative_none')}
			</div>
		{/if}
		<section class="card" aria-labelledby="nt-other">
			<h2 id="nt-other">{appointmentFilter ? t('notes_nav') : t('notes_other')}</h2>
			{#each groups.others as row (row.id)}
				{@render entry(row)}
			{:else}
				<div class="dim">{t('notes_none')}</div>
			{/each}
		</section>
		{#if groups.retracted.length}
			<details class="card retracted">
				<summary><h2>{t('notes_retracted')} ({groups.retracted.length})</h2></summary>
				{#each groups.retracted as row (row.id)}
					{@render entry(row)}
				{/each}
			</details>
		{/if}
	{/if}
{/if}

<dialog
	bind:this={dialog}
	class="p2dlg editor"
	aria-labelledby="nt-editor"
	oncancel={(event) => {
		event.preventDefault();
		close();
	}}
>
	{#if editor && profile}
		{#key editor}
			<div class="card">
				<h3 id="nt-editor">
					{editor.row
						? t(editor.retracting ? 'me_retract' : 'me_correct') + ' · ' + (editor.row.title || t('notes_kind_' + editor.row.kind))
						: editor.from
							? t('notes_restore') + ' · ' + (editor.from.title || t('notes_kind_' + editor.from.kind))
							: t('notes_add')}
				</h3>
				<NoteForm
					profile={profile.slug}
					row={editor.row}
					from={editor.from ?? null}
					kind={editor.kind}
					{startSingleton}
					seesAll={editSensitive}
					appointment={appointmentFilter}
					retracting={editor.retracting ?? false}
					{taken}
					appointments={current}
					known={appointments.data ?? []}
					{citable}
					{labels}
					onstale={load}
					onsaved={saved}
					oncancel={close}
					bind:busy
				/>
			</div>
		{/key}
	{/if}
</dialog>

<SourcePanel />

<style>
	.lead {
		margin: 0 0 12px;
		max-width: 70ch;
	}
	.pins {
		display: grid;
		grid-template-columns: repeat(2, minmax(0, 1fr));
		gap: 12px;
		align-items: start;
		margin-bottom: 12px;
	}
	@media (max-width: 1100px) {
		.pins {
			grid-template-columns: 1fr;
		}
	}
	.head {
		justify-content: space-between;
	}
	h2 {
		font-size: 14px;
		margin: 0 0 8px;
	}
	.filter {
		justify-content: space-between;
		flex-wrap: wrap;
		margin-bottom: 12px;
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
	.open {
		margin-left: auto;
	}
	.view {
		margin-top: 8px;
	}
	.retracted {
		margin-top: 12px;
	}
	.retracted summary {
		cursor: pointer;
	}
	.retracted summary h2 {
		display: inline;
	}
	.editor {
		width: min(720px, 94vw);
		color-scheme: dark;
	}
</style>
