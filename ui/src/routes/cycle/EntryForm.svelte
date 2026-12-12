<script lang="ts">
	import { appForm } from '#lib/actions/appForm';
	import { untrack } from 'svelte';
	import { CYCLE_FLOWS, retractEntry, saveEntry, type CycleEntry } from '#lib/api/cycle';
	import { ApiError } from '#lib/api/core';
	import { errText } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { entryBody, entryIsEmpty, painIsValid } from './cycle';

	let {
		profile, date, row, retracting, catalogue, onsaved, onstale, oncancel
	}: {
		profile: string;
		date: string;
		row: CycleEntry | null;
		retracting: boolean;
		catalogue: readonly string[];
		onsaved: () => void;
		/** The entry changed or the day was taken meanwhile (409): the page reloads and closes this editor. */
		onstale: () => void;
		oncancel: () => void;
	} = $props();

	// The form is mounted for one log, correction or retraction.
	const form = $state(
		untrack(() => ({
			flow: row?.flow ?? '',
			pain: row?.pain === null || row?.pain === undefined ? '' : String(row.pain),
			symptoms: new Set(row?.symptoms ?? []),
			note: row?.note ?? ''
		}))
	);
	let reason = $state('');
	let busy = $state(false);
	let error = $state<string | null>(null);
	const formId = $derived('cy-entry-' + date);

	function toggle(symptom: string, on: boolean) {
		const next = new Set(form.symptoms);
		if (on) next.add(symptom);
		else next.delete(symptom);
		form.symptoms = next;
	}

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		if (busy) return;
		error = null;
		if (retracting || row) {
			if (!reason.trim()) {
				error = t('cp_reason_required');
				return;
			}
		}
		const body = entryBody(date, form, catalogue);
		if (!retracting) {
			if (!painIsValid(form.pain)) {
				error = t('cy_pain_range');
				return;
			}
			if (entryIsEmpty(body)) {
				error = t('cy_need_value');
				return;
			}
		}
		busy = true;
		try {
			if (retracting && row) await retractEntry(profile, row.id, reason.trim());
			else await saveEntry(profile, body, row?.id, row ? reason.trim() : undefined);
			onsaved();
		} catch (err) {
			if (err instanceof ApiError && err.status === 409) onstale();
			else error = errText(err);
		} finally {
			busy = false;
		}
	}
</script>

<form use:appForm class="p2form" onsubmit={submit} aria-labelledby={formId}>
	<fieldset disabled={busy}>
		<legend id={formId} class="sr">{t(retracting ? 'me_retract' : row ? 'me_correct' : 'cy_log_day')}</legend>
		{#if retracting}
			<p class="muted">{t('cp_retract_note')}</p>
		{:else}
			<div class="fields">
				<label>
					{t('i2_mc_flow')}
					<select class="p2in" bind:value={form.flow}>
						<option value="">{t('cy_flow_unset')}</option>
						{#each CYCLE_FLOWS as flow (flow)}<option value={flow}>{t('cy_flow_' + flow)}</option>{/each}
					</select>
				</label>
				<label>
					{t('cy_pain_label')}
					<input class="p2in" autocomplete="off" type="text" inputmode="numeric" pattern="[0-9]*" data-hint="cy_pain_range" maxlength="2" bind:value={form.pain} />
				</label>
			</div>
			<fieldset class="symptoms">
				<legend>{t('i2_mc_symptoms')}</legend>
				{#each catalogue as symptom (symptom)}
					<label class="check">
						<input type="checkbox" checked={form.symptoms.has(symptom)} onchange={(e) => toggle(symptom, e.currentTarget.checked)} />
						{t('cy_sym_' + symptom)}
					</label>
				{/each}
			</fieldset>
			<label>{t('i2_mc_note')}<textarea class="p2in" autocomplete="off" rows="2" maxlength="4000" bind:value={form.note}></textarea></label>
		{/if}
		{#if row}<label>{t('me_reason')}<input class="p2in" autocomplete="off" bind:value={reason} maxlength="500" required /></label>{/if}
	</fieldset>
	{#if error}<div class="p2err" role="alert">{error}</div>{/if}
	<div class="p2row actions">
		<button class="btn sm" type="button" onclick={oncancel} disabled={busy}>{t('i2_cancel')}</button>
		<button class="btn sm {retracting ? 'no' : 'pri'}" type="submit" disabled={busy}>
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
	.fields {
		display: grid;
		grid-template-columns: repeat(2, minmax(0, 1fr));
		gap: 8px;
	}
	.symptoms {
		grid-template-columns: repeat(auto-fill, minmax(150px, 1fr));
		gap: 4px 10px;
		font-size: 12px;
	}
	.symptoms legend {
		margin-bottom: 4px;
		color: var(--muted);
	}
	.check {
		display: flex;
		gap: 6px;
		align-items: center;
	}
	.sr {
		position: absolute;
		width: 1px;
		height: 1px;
		overflow: hidden;
		clip: rect(0 0 0 0);
	}
	textarea {
		resize: vertical;
	}
	.actions {
		justify-content: flex-end;
	}
	@media (max-width: 540px) {
		.fields {
			grid-template-columns: 1fr;
		}
	}
</style>
