<script lang="ts">
	// Write a note, save a new version of one, or retract it. A version keeps the sources this person
	// cannot see; the server adds them back.
	import { untrack } from 'svelte';
	import { appForm } from '#lib/actions/appForm';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import type { Appointment } from '#lib/api/care-plans';
	import { ApiError } from '#lib/api/core';
	import {
		APPOINTMENT_KINDS, MAX_SOURCES, NARRATIVE_MAX, NOTE_KINDS, SHORT_MAX, SINGLETON_KINDS, TITLE_MAX,
		getNote, keepQuotes, retractNote, saveNote, type NoteDetail
	} from '#lib/api/notes';
	import { errText, tf } from '#lib/components/pages1/util.svelte';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { changedSources, mergeSources } from '#lib/logic/notes';

	let {
		profile, row, from = null, kind: firstKind, appointment: firstAppointment, retracting, taken, startSingleton, seesAll, appointments,
		known, citable, labels, busy = $bindable(), onstale, onsaved, oncancel
	}: {
		profile: string;
		row: NoteDetail | null;
		/** A retracted note whose text a new note starts from. */
		from?: NoteDetail | null;
		/** The kind a new note starts as. */
		kind: string;
		/** The appointment a new note starts linked to. */
		appointment: string | null;
		retracting: boolean;
		/** Singleton kinds that already have a current version: a new one is written as an edit of it. */
		taken: string[];
		/** Whether this person may start a current state or narrative where they see none. */
		startSingleton: boolean;
		/** Whether this person sees every appointment a note can link. Someone who does not cannot
		 * link one to an existing note that shows none: it may link one hidden from them. */
		seesAll: boolean;
		/** Current appointments, the ones a note can newly link. */
		appointments: Appointment[];
		/** Every appointment version this person can see, to name a link to an earlier version. */
		known: Appointment[];
		/** Records this person can cite: their source and name. */
		citable: { src: string; name: string }[];
		labels: Map<string, string>;
		busy: boolean;
		onstale: () => void;
		onsaved: () => void;
		oncancel: () => void;
	} = $props();

	const draft = $state(
		untrack(() => {
			const base = row ?? from;
			// A restored note links its appointment only while that appointment is current.
			const linked = row ? row.appointment_id : from && appointments.some((item) => item.id === from.appointment_id) ? from.appointment_id : null;
			return {
				kind: base?.kind ?? firstKind,
				title: base?.title ?? '',
				body: base?.body ?? '',
				appointment: linked ?? firstAppointment ?? '',
				sources: [...(base?.sources ?? [])]
			};
		})
	);
	let pick = $state('');
	let reason = $state('');
	let error = $state<string | null>(null);
	let stale = $state(false);

	const kinds = $derived(NOTE_KINDS.filter((kind) => !SINGLETON_KINDS.includes(kind) || (startSingleton && !taken.includes(kind))));
	const long = $derived(draft.kind !== 'note' && (NOTE_KINDS as readonly string[]).includes(draft.kind));
	const max = $derived(long ? NARRATIVE_MAX : SHORT_MAX);
	const chars = $derived(Array.from(draft.body).length);
	const linkable = $derived(APPOINTMENT_KINDS.includes(draft.kind));
	// The server refuses this person a link on a note that shows none, whether or not one is hidden.
	const linkLocked = $derived(!!row && !row.appointment_id && !seesAll);
	const pickable = $derived(citable.filter((item) => !draft.sources.includes(item.src)));
	const when = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium', timeStyle: 'short' }));
	const optional = (text: string) => text.trim() || null;

	function sourceName(src: string) {
		return labels.get(src) ?? t('notes_cite_unknown');
	}

	/** Whether the note being corrected is still its current version: a 404 then names something
	 * else in the draft, such as an appointment, which the person can change. */
	async function stillCurrent(id: string) {
		try {
			return (await getNote(profile, id)).status === 'current';
		} catch {
			return false;
		}
	}

	function addSource() {
		if (!pick || draft.sources.length >= MAX_SOURCES) return;
		draft.sources = mergeSources(draft.sources, [pick]);
		pick = '';
	}

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		if (busy || stale) return;
		error = null;
		if (retracting && row) {
			if (!reason.trim()) {
				error = t('cp_reason_required');
				return;
			}
		} else {
			if (!draft.body.trim()) {
				error = t('notes_body_required');
				return;
			}
			if (chars > max) {
				error = tf('notes_too_long', { max });
				return;
			}
			if (row && !reason.trim()) {
				error = t('cp_reason_required');
				return;
			}
		}
		busy = true;
		try {
			if (retracting && row) {
				await withStepUp(() => retractNote(profile, row.id, reason.trim()));
			} else {
				await withStepUp(() =>
					saveNote(
						profile,
						{
							kind: draft.kind,
							title: optional(draft.title),
							body: draft.body,
							effective_at: row?.effective_at ?? null,
							appointment_id: linkable && draft.appointment ? draft.appointment : null,
							visit_id: row?.visit_id ?? null,
							relative_ids: row?.relative_ids ?? [],
							sensitivity: (row ?? from)?.sensitivity ?? [],
							sources: row ? changedSources(row.sources, draft.sources) : draft.sources,
							...(row && { quotes: keepQuotes(row.quotes), reason: reason.trim() })
						},
						row?.id
					)
				);
			}
			onsaved();
		} catch (err) {
			if (err instanceof ApiError && (err.status === 409 || (row && err.status === 404 && !(await stillCurrent(row.id))))) {
				stale = true;
				error = t('notes_stale');
				onstale();
			} else {
				// An appointment or source that stopped being available: change it and save again.
				error = errText(err);
			}
		} finally {
			busy = false;
		}
	}
</script>

<form use:appForm class="p2form" onsubmit={submit} use:focusOnOpen={{ oncancel }}>
	<fieldset disabled={busy}>
		{#if retracting}
			<p class="muted">{t('cp_retract_note')}</p>
			<label>{t('me_reason')}<input class="p2in" autocomplete="off" bind:value={reason} maxlength={TITLE_MAX} required /></label>
		{:else}
			{#if !row && !from}
				<label>
					{t('notes_kind')}
					<select class="p2in" bind:value={draft.kind}>
						{#each kinds as kind (kind)}<option value={kind}>{t('notes_kind_' + kind)}</option>{/each}
					</select>
				</label>
			{/if}
			{#if SINGLETON_KINDS.includes(draft.kind)}<p class="dim">{t('notes_singleton_hint')}</p>{/if}
			<label>{t('notes_title')}<input class="p2in" autocomplete="off" bind:value={draft.title} maxlength={TITLE_MAX} /></label>
			<label>
				{t('notes_body')}
				<textarea class="p2in" autocomplete="off" rows="12" bind:value={draft.body} aria-describedby="nt-count" required></textarea>
				<span id="nt-count" class:p2err={chars > max} class:dim={chars <= max} aria-live="polite">
					{tf('notes_chars', { n: chars, max })}
				</span>
			</label>
			{#if linkable && linkLocked}
				<p class="dim">{t('notes_link_needs_sensitive')}</p>
			{:else if linkable}
				<label>
					{t('notes_appointment')}
					<select class="p2in" bind:value={draft.appointment}>
						<option value="">{t('notes_no_appointment')}</option>
						{#if draft.appointment && !appointments.some((item) => item.id === draft.appointment)}
							{@const earlier = known.find((item) => item.id === draft.appointment)}
							<option value={draft.appointment}>
								{earlier ? earlier.title + ' · ' + when.format(new Date(earlier.starts_at)) : t('notes_appointment_hidden')}
							</option>
						{/if}
						{#each appointments as item (item.id)}
							<option value={item.id}>{item.title} · {when.format(new Date(item.starts_at))}</option>
						{/each}
					</select>
				</label>
			{/if}
			<fieldset class="sources">
				<legend>{t('notes_sources')}</legend>
				{#if draft.sources.length}
					<ul>
						{#each draft.sources as src (src)}
							<li>
								<span>{sourceName(src)}</span>
								<button
									type="button"
									class="btn sm"
									aria-label={tf('notes_cite_remove', { name: sourceName(src) })}
									onclick={() => (draft.sources = draft.sources.filter((item) => item !== src))}>×</button>
							</li>
						{/each}
					</ul>
				{:else}
					<span class="dim">{t('notes_sources_none')}</span>
				{/if}
				{#if draft.sources.length < MAX_SOURCES && pickable.length}
					<div class="p2row">
						<label class="pick">
							<span class="sr">{t('notes_cite')}</span>
							<select class="p2in" bind:value={pick}>
								<option value="">{t('notes_cite_pick')}</option>
								{#each pickable as item (item.src)}<option value={item.src}>{item.name}</option>{/each}
							</select>
						</label>
						<button type="button" class="btn sm" disabled={!pick} onclick={addSource}>{t('notes_cite_add')}</button>
					</div>
				{/if}
				<span class="dim">{tf('notes_cite_max', { max: MAX_SOURCES })} {row ? t('notes_cite_hidden') : ''}</span>
			</fieldset>
			{#if row}<label>{t('me_reason')}<input class="p2in" autocomplete="off" bind:value={reason} maxlength={TITLE_MAX} required /></label>{/if}
		{/if}
	</fieldset>
	{#if error}<div class="p2err" role="alert">{error}</div>{/if}
	<div class="p2row actions">
		<button class="btn sm" type="button" onclick={oncancel} disabled={busy}>{t('i2_cancel')}</button>
		<button class="btn sm {retracting ? 'no' : 'pri'}" type="submit" disabled={busy || stale}>
			{t(busy ? 'loading' : retracting ? 'me_retract' : row ? 'me_save_corr' : 'me_save')}
		</button>
	</div>
</form>

<style>
	fieldset {
		display: grid;
		gap: 8px;
		padding: 0;
		border: 0;
		margin: 0;
		min-width: 0;
	}
	.sources legend {
		padding: 0;
		margin-bottom: 4px;
	}
	ul {
		list-style: none;
		margin: 0;
		padding: 0;
		display: grid;
		gap: 4px;
	}
	li {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 8px;
		overflow-wrap: anywhere;
	}
	.pick {
		flex: 1;
		min-width: 0;
	}
	textarea {
		resize: vertical;
		font-family: inherit;
	}
	.actions {
		justify-content: flex-end;
	}
	.sr {
		position: absolute;
		width: 1px;
		height: 1px;
		overflow: hidden;
		clip: rect(0 0 0 0);
		white-space: nowrap;
	}
</style>
