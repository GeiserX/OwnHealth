<script lang="ts">
	import { appForm } from '#lib/actions/appForm';
	import { untrack } from 'svelte';
	import {
		INTERVAL_CLASSIFICATIONS, INTERVAL_PRECISIONS, retractPeriod, savePeriod,
		type CyclePeriod, type DateBasis, type Precision
	} from '#lib/api/cycle';
	import { ApiError } from '#lib/api/core';
	import { errText, tf } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { codedText, storedBound } from './cycle';

	let {
		profile, row, retracting, onsaved, oncancel
	}: {
		profile: string;
		row: CyclePeriod | null;
		retracting: boolean;
		onsaved: () => void;
		oncancel: () => void;
	} = $props();

	// The inputs follow the precision: a date for a day, a month for a month, a year for a year.
	function shown(value: string | null, precision: Precision | null): string {
		if (!value) return '';
		if (precision === 'year') return value.slice(0, 4);
		if (precision === 'month') return value.slice(0, 7);
		return value;
	}
	const form = $state(
		untrack(() => ({
			start: shown(row?.start_on ?? null, row?.start_precision ?? 'day'),
			startPrecision: (row?.start_precision ?? 'day') as Precision,
			endKnown: row ? row.end_on !== null : true,
			end: shown(row?.end_on ?? null, row?.end_precision ?? 'day'),
			endPrecision: (row?.end_precision ?? 'day') as Precision,
			basis: (row?.classification ?? 'reported') as DateBasis
		}))
	);
	let reason = $state('');
	let busy = $state(false);
	let error = $state<string | null>(null);

	const inputType = (p: Precision) => (p === 'day' ? 'date' : p === 'month' ? 'month' : 'text');
	const placeholder = (p: Precision) => (p === 'day' ? 'YYYY-MM-DD' : p === 'month' ? 'YYYY-MM' : 'YYYY');
	const valid = (value: string, p: Precision) =>
		p === 'day' ? /^\d{4}-\d{2}-\d{2}$/.test(value) : p === 'month' ? /^\d{4}-\d{2}$/.test(value) : /^\d{4}$/.test(value);

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		if (busy) return;
		error = null;
		if ((retracting || row) && !reason.trim()) {
			error = t('cp_reason_required');
			return;
		}
		busy = true;
		try {
			if (retracting && row) {
				await retractPeriod(profile, row.id, reason.trim());
			} else {
				const start = form.start.trim();
				const end = form.end.trim();
				if (!valid(start, form.startPrecision) || (form.endKnown && !valid(end, form.endPrecision))) {
					error = t('cy_period_dates');
					return;
				}
				const body = {
					start_on: storedBound(start, form.startPrecision, false),
					end_on: form.endKnown ? storedBound(end, form.endPrecision, true) : null,
					start_precision: form.startPrecision,
					end_precision: form.endKnown ? form.endPrecision : null,
					classification: form.basis
				};
				if (body.end_on && body.end_on < body.start_on) {
					error = tf('cy_err_end_order', { box: t('cy_end_known') });
					return;
				}
				await savePeriod(profile, body, row?.id, row ? reason.trim() : undefined);
			}
			onsaved();
		} catch (err) {
			// the stored period it overlaps, in the person's language (never the server's English)
			const coded = err instanceof ApiError ? codedText(err.code, err.detail, { t, tf, locale: intlLocale(i18n.lang) }) : null;
			error = coded ?? (err instanceof ApiError && err.code === 'period_overlap' ? t('cy_period_overlap') : errText(err));
		} finally {
			busy = false;
		}
	}
</script>

<form use:appForm class="p2form" onsubmit={submit}>
	<fieldset disabled={busy}>
		{#if retracting}
			<p class="muted">{t('cp_retract_note')}</p>
		{:else}
			<div class="fields">
				<label>
					{t('i2_mc_start_precision')}
					<select class="p2in" bind:value={form.startPrecision} onchange={() => (form.start = '')}>
						{#each INTERVAL_PRECISIONS as p (p)}<option value={p}>{t('cy_prec_' + p)}</option>{/each}
					</select>
				</label>
				<label>
					{t('i2_mc_start_on')}
					<input class="p2in" autocomplete="off" type={inputType(form.startPrecision)} inputmode={form.startPrecision === "year" ? "numeric" : undefined} placeholder={placeholder(form.startPrecision)} bind:value={form.start} required />
				</label>
			</div>
			<label class="check">
				<input type="checkbox" bind:checked={form.endKnown} />
				{t('cy_end_known')}
			</label>
			{#if form.endKnown}
				<div class="fields">
					<label>
						{t('i2_mc_end_precision')}
						<select class="p2in" bind:value={form.endPrecision} onchange={() => (form.end = '')}>
							{#each INTERVAL_PRECISIONS as p (p)}<option value={p}>{t('cy_prec_' + p)}</option>{/each}
						</select>
					</label>
					<label>
						{t('i2_mc_end_on')}
						<input class="p2in" autocomplete="off" type={inputType(form.endPrecision)} inputmode={form.endPrecision === "year" ? "numeric" : undefined} placeholder={placeholder(form.endPrecision)} bind:value={form.end} required />
					</label>
				</div>
			{/if}
			<label>
				{t('i2_mc_classification')}
				<select class="p2in" bind:value={form.basis}>
					{#each INTERVAL_CLASSIFICATIONS as b (b)}<option value={b}>{t('cy_basis_' + b)}</option>{/each}
				</select>
			</label>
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
	.check {
		display: flex;
		gap: 6px;
		align-items: center;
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
