<script lang="ts">
	import { recordName } from '#lib/logic/recordControls';
	import { appForm } from '#lib/actions/appForm';
	// The profile's records by kind, each with Correct (a new version with a reason; a medicine's correction
	// also says "I no longer take this") and Retract (with a reason), and a form to add one by hand. The forms
	// open in a dialog wide enough for their fields, since this card sits in a narrow column; the add form
	// offers every kind and keeps what was typed in each: after a save it stays open on the next kind that
	// still holds a draft. Writing needs a role that may write (not viewer).
	import '#lib/components/pages2/pages2.css';
	import { listRecords, retractRecord } from '#lib/api';
	import type { RecordOut } from '#lib/api/types';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { errText, Loader } from '#lib/components/pages1/util.svelte';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import ManualEntry, { type EntryKind } from './ManualEntry.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { courseDates, medicationState } from '#lib/logic/meds';
	import { statusParts } from '#lib/logic/manual_entry';

	let { profile, canWrite, onchange }: { profile: string; canWrite: boolean; onchange?: () => void } = $props();
	type RK = Exclude<EntryKind, 'observation' | 'smoking'>;
	const KINDS: RK[] = ['medication', 'condition', 'allergy', 'immunization', 'visit', 'procedure'];
	const kindName = (k: RK) => (k === 'visit' ? t('h1_ty_visit') : k === 'procedure' ? t('tl_ty_procedure') : t('me_k_' + k));
	let kind = $state<RK>('medication');
	const today = new Date().toISOString().slice(0, 10);
	const recs = new Loader<RecordOut[]>();
	let adding = $state(false);
	// the record the dialog corrects
	let correcting = $state<RecordOut | null>(null);
	let retracting = $state<string | null>(null);
	let reason = $state('');
	let error = $state<string | null>(null);
	let busy = $state(false);
	let dialog: HTMLDialogElement | undefined = $state();
	const open = $derived(adding || !!correcting);
	$effect(() => {
		if (!dialog) return;
		if (open && !dialog.open) dialog.showModal();
		else if (!open && dialog.open) dialog.close();
	});
	function close() {
		adding = false;
		correcting = null;
	}

	function load() {
		const p = profile;
		const k = kind;
		recs.run(async () => (await listRecords(p, k)).items, `${p}/${k}`);
	}
	$effect(load);
	function changed(saved?: EntryKind, more = false) {
		// the list turns to the kind just saved, so the new record is in sight
		if (saved && saved !== kind && KINDS.includes(saved as RK)) kind = saved as RK;
		if (!more) close();
		retracting = null;
		load();
		onchange?.();
	}
	async function retract(e: SubmitEvent, r: RecordOut) {
		e.preventDefault();
		if (busy) return;
		busy = true;
		error = null;
		try {
			await retractRecord(profile, r.kind, r.id, reason.trim());
			reason = '';
			changed();
		} catch (err) {
			error = errText(err);
		} finally {
			busy = false;
		}
	}
	function openRetract(id: string) {
		retracting = retracting === id ? null : id;
		correcting = null;
		reason = '';
		error = null;
	}
	// The second line of a record: words, and dates that never break in the middle. A medicine says when its
	// start or its end is not known, rather than showing no date; a diagnosis or an allergy says when it is
	// over or only suspected (a mark, set apart from the rest).
	const sub = (r: RecordOut): { w?: string; d?: string; mark?: boolean }[] => {
		const d = r.detail as Record<string, string | null | undefined>;
		const parts: { w?: string; d?: string; mark?: boolean }[] = [];
		if (d.dose_text) parts.push({ w: d.dose_text });
		if (d.started) parts.push({ w: t('me_f_start'), d: d.started });
		else if (r.kind === 'medication') parts.push({ w: t('med_start_unknown') });
		if (d.stopped) parts.push({ w: t('me_f_stop'), d: d.stopped });
		if (r.kind === 'medication') {
			const state = medicationState(r, today);
			if (state !== 'active') {
				const label = t('med_st_' + state);
				parts.push({ w: courseDates(r).end === 'unknown' ? `${label}, ${t('med_end_unknown')}` : label });
			}
		}
		if (d.onset) parts.push({ d: d.onset });
		if (d.dose_number != null && Number(d.dose_number) > 0) parts.push({ w: `${t('me_f_dosen')} ${d.dose_number}` });
		if (d.occurred) parts.push({ d: d.occurred });
		if (d.performed) parts.push({ d: d.performed });
		if (d.reaction_text) parts.push({ w: d.reaction_text });
		if (d.period_start) parts.push({ d: d.period_start.slice(0, 10) });
		if (d.provider_name && d.provider_name !== r.title) parts.push({ w: d.provider_name });
		for (const p of statusParts(r.kind, r.detail)) parts.push({ w: t(p.k), d: p.d, mark: p.mark });
		return parts;
	};
</script>

<div class="card">
	<h3>{t('me_records')}{#if canWrite}<span class="r"><button class="btn sm" onclick={() => ((adding = true), (correcting = null))} aria-haspopup="dialog">{t('me_add')}</button></span>{/if}</h3>
	<div class="seg fill" role="group" aria-label={t('me_kind')} style="margin-bottom:6px">
		{#each KINDS as k (k)}<button class:on={k === kind} aria-pressed={k === kind} onclick={() => (kind = k)}>{kindName(k)}</button>{/each}
	</div>
	{#if recs.error}
		<NotReady error={recs.error} onretry={load} />
	{:else}
		{#each recs.data ?? [] as r (r.id)}
			{@const details = sub(r)}
			<div style="padding:5px 0;border-top:1px solid #1c2632">
				<div class="p2row">
					<div style="flex:1;min-width:0">
						<b>{r.title || kindName(kind)}</b>
						{#if details.length}
							<div class="dim" style="font-size:11px">
								{#each details as x, i (i)}{i ? ' · ' : ''}{#if x.mark}<span class="chip">{x.w}</span>{:else}{x.w ?? ''}{x.w && x.d ? ' ' : ''}{#if x.d}<span class="num" style="white-space:nowrap">{x.d}</span>{/if}{/if}{/each}
							</div>
						{/if}
					</div>
					{#if canWrite}
						<button class="btn sm" onclick={() => ((correcting = r), (adding = false), (retracting = null))} aria-haspopup="dialog" aria-label={recordName(t('me_correct'), r, r.title || kindName(kind))}>{t('me_correct')}</button>
						<button class="btn sm no" onclick={() => openRetract(r.id)} aria-expanded={retracting === r.id} aria-label={recordName(t('me_retract'), r, r.title || kindName(kind))}>{t('me_retract')}</button>
					{/if}
				</div>
				{#if retracting === r.id}
					<form use:appForm class="p2row" style="margin-top:4px" onsubmit={(e) => retract(e, r)} use:focusOnOpen={{ oncancel: () => (retracting = null) }}>
						<span class="muted" style="font-size:12px;flex-basis:100%">{t('me_retract_d')}</span>
						<input autocomplete="off" class="p2in" style="flex:1;min-width:140px" bind:value={reason} required maxlength="500" placeholder={t('me_reason')} aria-label={t('me_reason')} />
						<!-- the two buttons wrap together, never one beside the box and one under it -->
						<span class="p2row" style="flex:none;flex-wrap:nowrap">
							<button class="btn sm" type="button" onclick={() => (retracting = null)}>{t('i2_cancel')}</button>
							<button class="btn sm no" type="submit" disabled={busy} aria-label={recordName(t('me_retract'), r, r.title || kindName(kind))}>{t('me_retract')}</button>
						</span>
					</form>
					{#if error}<div class="p2err" role="alert">{error}</div>{/if}
				{/if}
			</div>
		{:else}
			<div class="dim" style="font-size:12px">{recs.loading ? t('loading') : t('me_none')}</div>
		{/each}
	{/if}
</div>

<!-- Escape closes it through the form's own cancel; a close by the browser ends the form the same way -->
<dialog bind:this={dialog} class="p2dlg medlg" aria-labelledby="medlg-h" onclose={close}>
	{#if open}
		<div class="card">
			<h3 id="medlg-h">{correcting ? `${t('me_correct')} · ${correcting.title || kindName(kind)}` : t('me_add')}</h3>
			{#if correcting}
				{#key correcting}<ManualEntry {profile} {correcting} onsaved={() => changed()} oncancel={close} />{/key}
			{:else}
				<ManualEntry {profile} kinds={KINDS} start={kind} onsaved={(k, _id, more) => changed(k, more)} oncancel={close} />
			{/if}
		</div>
	{/if}
</dialog>

<style>
	/* the forms' fields side by side, each label on one line */
	.medlg {
		width: min(760px, 94vw);
	}
</style>
