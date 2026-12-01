<script module lang="ts">
	export type { EntryKind } from '#lib/logic/manual_entry';
</script>

<script lang="ts">
	// Enter a value or a record by hand (observation, current medication, condition, allergy, vaccine, visit,
	// procedure), or correct a record: a correction is stored as a new version with a reason, the old one stays.
	// A form that offers several kinds keeps what was typed in each while the person switches between them.
	import '#lib/components/pages2/pages2.css';
	import { untrack } from 'svelte';
	import { addManualObservation, correctRecord, createRecord } from '#lib/api';
	import type { RecordOut } from '#lib/api/types';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { errText } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { decimalText } from '#lib/logic/format';
	import { CHOICES, FIELDS, FRESH_CHOICES, conditionEndMax, draftAfterSave, fieldText, fieldsOf, observationEffectiveAt, pendingKind, recordBody, switchKind, type EntryKind, type Fields } from '#lib/logic/manual_entry';
	import { todayIso } from '#lib/logic/people';

	let {
		profile,
		kinds = ['observation', 'medication', 'condition', 'allergy', 'immunization'],
		start: startKind = undefined,
		correcting = null,
		stopping = false,
		note = '',
		date = null,
		onsaved,
		oncancel
	}: {
		profile: string;
		kinds?: EntryKind[];
		/** The kind the form opens on (one of kinds); the first one when unset. */
		start?: EntryKind;
		correcting?: RecordOut | null;
		/** With a medicine in correcting: the person no longer takes it. Only the end date (optional) and the reason are asked. */
		stopping?: boolean;
		note?: string;
		/** The day an observation starts on; '' leaves it empty (required), null means today. */
		date?: string | null;
		/** `more`: the form still holds an unsaved draft. */
		onsaved: (kind: EntryKind, id?: string, more?: boolean) => void;
		oncancel?: () => void;
	} = $props();

	// The smoking answers as SNOMED CT codes (LOINC 72166-2), in the order the block shows them.
	const SMOKING = [['266919005', 'calc_smk_never'], ['8517006', 'calc_smk_former'], ['77176002', 'calc_smk_current']] as const;
	// The smoking block puts focus on its first answer when it opens or is chosen, after the form's own
	// focus on open (one frame), so Tab goes on to the day and Save.
	function firstAnswer(node: HTMLElement) {
		let inner = 0;
		const outer = requestAnimationFrame(() => (inner = requestAnimationFrame(() => node.querySelector<HTMLElement>('button')?.focus({ preventScroll: true }))));
		return {
			destroy() {
				cancelAnimationFrame(outer);
				cancelAnimationFrame(inner);
			}
		};
	}
	const kindName = (k: EntryKind) => (k === 'visit' ? t('h1_ty_visit') : k === 'smoking' ? t('calc_smoking') : k === 'procedure' ? t('tl_ty_procedure') : t('me_k_' + k));
	const today = todayIso();
	// A saved date stays available for the next entry of that kind and is part of its baseline.
	const savedDates: Partial<Record<'observation' | 'smoking', string>> = {};
	const baseline = (k: EntryKind): Fields => {
		if (k === 'observation') return { date: savedDates[k] ?? date ?? today, time: '', note };
		if (k === 'smoking') return { date: savedDates[k] ?? today, code: '' };
		return k === 'medication' ? { kind: 'medication' } : { ...FRESH_CHOICES[k] };
	};

	// The form starts from the props once; a parent that needs a fresh form remounts it ({#key}).
	const first = untrack(() => {
		if (correcting) {
			const k = correcting.kind as EntryKind;
			return { kind: k, f: { ...fieldsOf(k, correcting.detail), ...(stopping ? { no_longer: '1' } : {}) } };
		}
		const k = startKind && kinds.includes(startKind) ? startKind : kinds[0];
		return { kind: k, f: baseline(k) };
	});
	let kind = $state<EntryKind>(first.kind);
	let f = $state<Fields>(first.f);
	// what was typed in the other kinds of this form, kept until it is saved or the form closes; a save
	// turns the form to the next kind still holding a draft, so closing never drops one unseen
	const drafts: Partial<Record<EntryKind, Fields>> = {};
	let reason = $state(untrack(() => (stopping ? t('me_no_longer') : '')));
	let busy = $state(false);
	let error = $state<string | null>(null);
	let saved = $state(0);

	function pick(k: EntryKind) {
		if (k === kind) return;
		f = switchKind(drafts, kind, f, k, baseline);
		kind = k;
		error = null;
	}
	const val = (k: string) => fieldText(f[k]);
	const observationTime = $derived.by(() => {
		const day = val('date');
		return kind === 'observation' && !correcting && day ? observationEffectiveAt(day, val('time')) : undefined;
	});
	// A doctor's confirmation applies to the diagnosis or substance shown when it was selected.
	const identity = $derived(correcting?.kind === 'condition' ? val('text') : correcting?.kind === 'allergy' ? val('substance') : null);
	let doctorConfirmedFor = $state(untrack(() => identity));
	const verificationChoice = $derived(
		f.verification_choice === 'doctor-confirmed' && doctorConfirmedFor !== identity ? 'confirmed' : f.verification_choice
	);
	const body = () => recordBody(kind, { ...f, verification_choice: verificationChoice }, today, correcting?.detail);
	// Marking a medicine as no longer taken asks only for the day it ended, which may stay empty; alone,
	// that field is named as an end date, not as the "until" that pairs with "since".
	const shown = $derived(
		stopping
			? FIELDS[kind].filter(([k]) => k === 'stopped').map(([k, , ty, req]): typeof FIELDS[EntryKind][number] => [k, 'me_f_end', ty, req])
			: FIELDS[kind].filter(([k]) => k !== 'abatement' || f.clinical_status !== 'active' || Boolean(f.abatement))
	);
	// The line under a date that may stay empty when nobody knows it.
	const hint = (k: string) =>
		kind === 'medication' && k === 'started'
			? t('me_start_why')
			: (kind === 'medication' && k === 'stopped' && f.no_longer === '1') || (kind === 'condition' && k === 'abatement' && f.clinical_status !== 'active')
				? t('me_stop_why')
				: null;
	// A choice that may stay unsaid (an allergy's severity) is cleared by pressing its button again.
	function choose(field: string, value: string, optional = false) {
		f[field] = optional && f[field] === value ? '' : value;
		if (field === 'verification_choice' && value === 'doctor-confirmed') doctorConfirmedFor = identity;
		if (field === 'clinical_status' && value === 'active') f.abatement = '';
	}
	// A day that cannot be in the future: a value's day, a visit's day, and the end of a medicine no longer taken.
	const maxDate = (k: string) => {
		if (kind === 'condition' && k === 'abatement') return conditionEndMax(f.abatement, today, correcting?.detail.abatement);
		if (((kind === 'observation' || kind === 'smoking') && k === 'date') ||
			(kind === 'visit' && k === 'period_start') ||
			(kind === 'medication' && k === 'stopped' && f.no_longer === '1')) return today;
	};
	// A dose number is held to 1 to 99, except a stored dose that a correction leaves as it is (saved before
	// the bounds, or imported as it came), so a correction of the name or the day still saves.
	const bounded = (k: string) => !correcting || val(k) !== fieldText(correcting.detail?.[k] as string | number | null);
	const uid = $props.id();
	// The value of an observation is a number: say so in the reader's language before anything is sent.
	const isValue = (k: string) => kind === 'observation' && k === 'value';
	function checkValue(e: Event) {
		const el = e.currentTarget as HTMLInputElement;
		el.setCustomValidity(el.value.trim() && decimalText(el.value) == null ? t('err_decimal') : '');
	}
	async function save(e: SubmitEvent) {
		e.preventDefault();
		if (busy || observationTime === null) return;
		error = null;
		// no answer is chosen for the person: the block waits for one
		if (kind === 'smoking' && !SMOKING.some(([c]) => c === f.code)) {
			error = t('calc_smk_pick');
			return;
		}
		if (kind === 'observation' && !correcting && decimalText(fieldText(f.value) ?? '') == null) {
			error = t('err_decimal');
			return;
		}
		busy = true;
		const k = kind;
		const dated = k === 'observation' || k === 'smoking';
		const submitted = dated ? { ...f } : undefined;
		const submittedDate = val('date') ?? today;
		let id: string | undefined;
		try {
			if (correcting) {
				await correctRecord(profile, correcting.kind, correcting.id, { ...correcting.detail, ...body(), reason: reason.trim() });
			} else if (kind === 'smoking') {
				// the code is what counts; the words are the answer as the person saw it
				const answer = SMOKING.find(([c]) => c === f.code)!;
				id = (await addManualObservation(profile, {
					name: t('calc_smoking'),
					value: t(answer[1]),
					loinc: '72166-2',
					value_code: answer[0],
					category: 'survey',
					effective_at: submittedDate
				})).id;
			} else if (kind === 'observation') {
				id = (await addManualObservation(profile, {
					name: val('name')!,
					value: decimalText(fieldText(f.value) ?? '')!,
					unit: val('unit'),
					effective_at: observationTime ?? submittedDate,
					note: val('note')
				})).id;
			} else {
				id = (await createRecord(profile, kind, body())).id;
			}
			saved++;
			delete drafts[k];
			let lateDraft: Fields | undefined;
			if (!correcting) {
				if (dated) savedDates[k] = submittedDate;
				const fresh = baseline(k);
				if (submitted) lateDraft = draftAfterSave(submitted, f, fresh);
				f = lateDraft ?? fresh;
			}
			const next = correcting ? undefined : pendingKind(drafts, kinds, baseline);
			if (!lateDraft && next) pick(next);
			onsaved(k, id, !!(lateDraft || next));
		} catch (err) {
			error = errText(err);
		} finally {
			busy = false;
		}
	}
</script>

<form class="p2form" onsubmit={save} use:focusOnOpen={{ oncancel }} aria-label={stopping ? t('me_no_longer') : correcting ? t('me_correct') : t('me_add')}>
	{#if !correcting && kinds.length > 1}
		<div class="seg" role="group" aria-label={t('me_kind')}>
			{#each kinds as k (k)}<button type="button" class:on={k === kind} aria-pressed={k === kind} disabled={busy} onclick={() => pick(k)}>{kindName(k)}</button>{/each}
		</div>
	{/if}
	{#if kind === 'medication' && !stopping}
		<div class="seg" role="group" aria-label={t('med_f_kind')}>
			{#each ['medication', 'supplement'] as mk (mk)}<button type="button" class:on={(f.kind ?? 'medication') === mk} aria-pressed={(f.kind ?? 'medication') === mk} onclick={() => (f.kind = mk)}>{t('med_k_' + mk)}</button>{/each}
		</div>
	{/if}
	{#if kind === 'smoking'}
		<div style="display:grid;gap:3px;font-size:11.5px;color:var(--muted)">
			<span aria-hidden="true">{t('calc_smoking')}</span>
			<div class="seg" role="group" aria-label={t('calc_smoking')} use:firstAnswer>
				{#each SMOKING as [code, key] (code)}<button type="button" class:on={f.code === code} aria-pressed={f.code === code} onclick={() => (f.code = code)}>{t(key)}</button>{/each}
			</div>
		</div>
	{/if}
	<div class="mefields">
		{#each shown as [k, key, type, req] (k)}
			{@const timeInvalid = k === 'time' && observationTime === null}
			<div>
				<label
					>{t(key)}{#if isValue(k)}<input
							class="p2in"
							type="text"
							inputmode="decimal"
							pattern={'-?(\\d+([.,]\\d+)?|[.,]\\d+)'}
							bind:value={f[k]}
							required={req}
							oninput={checkValue}
						/>{:else}<input class="p2in" {type} bind:value={f[k]} required={req} readonly={k === 'abatement' && f.clinical_status === 'active'} min={type === 'number' && bounded(k) ? 1 : undefined} max={type === 'number' ? (bounded(k) ? 99 : undefined) : maxDate(k)} aria-invalid={timeInvalid || undefined} aria-describedby={timeInvalid || hint(k) ? `${uid}-${k}` : undefined} />{/if}</label
				>
				{#if timeInvalid}
					<div class="p2err" id="{uid}-{k}" role="alert">{t('err_local_time')}</div>
				{:else if hint(k)}
					<div class="dim mehint" id="{uid}-{k}">{hint(k)}</div>
				{/if}
			</div>
		{/each}
	</div>
	{#if kind === 'medication' && !stopping}
		<label class="mecheck"
			><input type="checkbox" checked={f.no_longer === '1'} onchange={(e) => (f.no_longer = e.currentTarget.checked ? '1' : '')} />{t('me_no_longer')}</label
		>
	{/if}
	{#each CHOICES[kind] ?? [] as c (c.field)}
		{@const selected = c.field === 'verification_choice' ? verificationChoice : f[c.field]}
		<div class="mechoice">
			<span aria-hidden="true">{t(c.label)}</span>
			<div class="seg" role="group" aria-label={t(c.label)}>
				{#each c.options as [v, key] (v)}<button type="button" class:on={selected === v} aria-pressed={selected === v} disabled={busy} onclick={() => choose(c.field, v, c.optional)}>{t(key)}</button>{/each}
			</div>
		</div>
	{/each}
	{#if kind === 'observation' && !correcting}
		<label>{t('me_f_note')}<input class="p2in" bind:value={f.note} maxlength="4000" /></label>
	{/if}
	{#if correcting}
		<label>{t('me_reason')}<input class="p2in" bind:value={reason} required maxlength="500" /></label>
	{/if}
	{#if error}<div class="p2err" role="alert">{error}</div>{/if}
	<div class="p2row">
		<button class="btn pri sm" type="submit" disabled={busy}>{correcting ? t('me_save_corr') : t('me_save')}</button>
		{#if oncancel}<button class="btn sm" type="button" onclick={oncancel}>{t('i2_cancel')}</button>{/if}
		{#if saved && !correcting}<span class="dim" style="font-size:11.5px" aria-live="polite">{t('me_saved')}</span>{/if}
	</div>
	<div class="note">{t('me_note')}</div>
</form>

<style>
	/* Every field gets room for its label on one line: as many columns as fit, one on a phone. */
	.mefields {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(170px, 1fr));
		gap: 8px;
		align-items: start;
	}
	.mefields input {
		width: 100%;
		box-sizing: border-box;
	}
	.mehint {
		font-size: 11px;
		margin-top: 3px;
	}
	.mechoice {
		display: grid;
		gap: 3px;
		font-size: 11.5px;
		color: var(--muted);
	}
	.mecheck {
		display: flex;
		align-items: center;
		gap: 6px;
		font-size: 12.5px;
		color: var(--text);
	}
</style>
