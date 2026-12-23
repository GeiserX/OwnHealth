<script lang="ts">
	// Correct or withdraw one lab value, the way diagnoses and medicines are corrected: a correction is a new
	// version that replaces the value, a withdrawal takes it out; both keep the earlier one with the reason.
	import '#lib/components/pages2/pages2.css';
	import { onMount } from 'svelte';
	import { addManualObservation, retractObservation, searchObservations } from '#lib/api';
	import type { ObservationOut, TrendPoint } from '#lib/api/types';
	import { changedMeanwhile, correctionLab, correctionValue, rangeClearing } from '#lib/logic/manual_entry';
	import { appForm } from '#lib/actions/appForm';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { errText, tf } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';

	let {
		profile,
		point,
		alias_group,
		mode,
		onsaved,
		oncancel
	}: {
		profile: string;
		point: TrendPoint;
		alias_group: string;
		mode: 'correct' | 'retract';
		/** `what`: the line to show once it is saved, or (`refused`) once a newer version refused it. */
		onsaved: (what: string, refused?: boolean) => void;
		oncancel: () => void;
	} = $props();

	let reason = $state('');
	let value = $state('');
	let unit = $state('');
	// the lab the value names; a value read from a report shows the report's issuer, which a correction keeps
	let lab = $state('');
	// A range that is wrong (a printed interval read as a normal range) goes with its flag: the
	// correction says the value has none. Offered only when the value has a range.
	let clearRange = $state(false);
	const hasRange = $derived(!!point.range || point.ref_low != null || point.ref_high != null);
	let busy = $state(false);
	let error = $state<string | null>(null);
	// A correction keeps the row's printed name, day and code, so the value lands in the same chart.
	let row = $state<ObservationOut | null>(null);

	// The parent keys this editor by session. Seed its fields once so a trend refresh for a
	// different correction cannot replace a draft with the value from the server.
	onMount(() => {
		if (mode !== 'correct') return;
		const id = point.id;
		searchObservations(profile, { alias_group, units: 'as_reported' })
			.then((r) => {
				const found = r.items.find((o) => o.id === id) ?? null;
				row = found;
				if (found) {
					value = correctionValue(found.value, found.comparator, found.printed.value);
					unit = found.printed.unit ?? '';
					lab = found.lab ?? '';
				} else error = t('err_not_found');
			})
			.catch((e) => (error = errText(e)));
	});

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy) return;
		error = null;
		// a reason of spaces says nothing: asked for here, as an empty one is, for a correction too
		if (!reason.trim()) {
			error = t(mode === 'retract' ? 'cp_reason_required' : 'bio_fix_reason_required');
			return;
		}
		busy = true;
		// the callback of the editor that sent this save, even if the page has moved on when it lands
		const done = onsaved;
		try {
			if (mode === 'retract') {
				await retractObservation(profile, point.id, reason.trim());
				done(t('bio_done_retract'));
			} else if (row) {
				const clearing = rangeClearing(clearRange);
				const saved = await addManualObservation(profile, {
					name: row.printed.name,
					value: value.trim(),
					unit: unit.trim() || null,
					effective_at: row.date,
					loinc: row.loinc,
					lab: correctionLab(lab, row.lab),
					corrects: row.id,
					...clearing.field,
					reason: reason.trim()
				});
				if (clearing.kept(saved)) {
					error = t('bio_fix_clear_range_kept');
					return;
				}
				done(t('bio_done_correct'));
			}
		} catch (err) {
			// this version is gone, so the form cannot save: the page loads the current one
			if (changedMeanwhile(err)) done(t('bio_fix_changed'), true);
			else error = errText(err);
		} finally {
			busy = false;
		}
	}
	const uid = $props.id();
</script>

<form use:appForm class="p2row" style="margin:4px 0" onsubmit={submit} use:focusOnOpen={{ oncancel }}>
	{#if mode === 'correct'}
		<b style="flex-basis:100%;font-size:13px">{tf('bio_fix_t', { date: point.date })}</b>
		<span class="muted" style="font-size:12px;flex-basis:100%">{t('bio_fix_d')}</span>
		<label class="p2lbl" for="{uid}-v">{t('me_f_value')}</label>
		<input autocomplete="off" id="{uid}-v" class="p2in" style="width:8em" bind:value required maxlength="200" disabled={!row} />
		<label class="p2lbl" for="{uid}-u">{t('me_f_unit')}</label>
		<input autocomplete="off" id="{uid}-u" class="p2in" style="width:7em" bind:value={unit} maxlength="40" disabled={!row} />
		<label class="p2lbl" for="{uid}-l">{t('me_f_lab')}</label>
		<input autocomplete="off" id="{uid}-l" class="p2in" style="width:12em" bind:value={lab} maxlength="120" disabled={!row} />
		{#if hasRange}
			<label class="muted" style="flex-basis:100%;font-size:12px;display:flex;gap:6px;align-items:center"
				><input type="checkbox" bind:checked={clearRange} disabled={!row || busy} />{t('bio_fix_clear_range')}</label
			>
		{/if}
	{:else}
		<span class="muted" style="font-size:12px;flex-basis:100%">{t('me_retract_d')}</span>
	{/if}
	<input autocomplete="off" class="p2in" style="flex:1;min-width:140px" bind:value={reason} required maxlength="500" placeholder={t('me_reason')} aria-label={t('me_reason')} />
	<span style="display:inline-flex;gap:6px;white-space:nowrap">
		<button class="btn sm" type="button" onclick={oncancel}>{t('i2_cancel')}</button>
		{#if mode === 'retract'}
			<button class="btn sm no" type="submit" disabled={busy}>{t('me_retract')}</button>
		{:else}
			<button class="btn sm" type="submit" disabled={busy || !row}>{t('me_save_corr')}</button>
		{/if}
	</span>
	{#if error}<div class="p2err" role="alert" style="flex-basis:100%">{error}</div>{/if}
</form>
