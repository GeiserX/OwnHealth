<script module lang="ts">
	export type { EntryKind } from '#lib/logic/manual_entry';
</script>

<script lang="ts">
	import { appForm, fieldError } from '#lib/actions/appForm';
	// Enter a value or a record by hand (observation, current medication, condition, allergy, vaccine, visit,
	// procedure), or correct a record: a correction is stored as a new version with a reason, the old one stays.
	// A form that offers several kinds keeps what was typed in each while the person switches between them.
	import '#lib/components/pages2/pages2.css';
	import { onDestroy, untrack } from 'svelte';
	import { addManualObservation, correctRecord, createRecord, lookupDrug } from '#lib/api';
	import type { RecordOut } from '#lib/api/types';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { cap, errText, tf } from '#lib/components/pages1/util.svelte';
	import { endMin, rangeError, rangeFields } from '#lib/logic/date_range';
	import { t } from '#lib/i18n/index.svelte';
	import { CHOICES, FIELDS, FRESH_CHOICES, MANUAL_RESULT_MAX_LENGTH, applyLabelledTitreComparator, askLater, conditionEndMax, draftAfterSave, fieldText, fieldsOf, manualValueToSend, normalizeComparator, observationEffectiveAt, parseManualValue, pendingKind, recordBody, stripInlineComparator, switchKind, toggleDay, toggleNoLonger, validateRefRange, WEEKDAYS, type Comparator, type EntryKind, type Fields, visitDayMax, medicineCode, renamedIdentified, savedIdentity } from '#lib/logic/manual_entry';
	import { todayIso } from '#lib/logic/people';
	import { stopDecision, stopPrefill } from '#lib/logic/meds';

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
		if (k === 'observation') return { date: savedDates[k] ?? date ?? today, time: '', value_cmp: '', ref_mode: 'number', ref_low: '', ref_high: '', ref_text: '', note };
		if (k === 'smoking') return { date: savedDates[k] ?? today, code: '' };
		return k === 'medication' ? { kind: 'medication' } : { ...FRESH_CHOICES[k] };
	};

	// The form starts from the props once; a parent that needs a fresh form remounts it ({#key}).
	const first = untrack(() => {
		if (correcting) {
			const k = correcting.kind as EntryKind;
			const stored = fieldsOf(k, correcting.detail);
			// a medicine stopped now ends today unless the person says another day or clears it
			return { kind: k, f: { ...stored, ...(stopping ? { no_longer: '1', stopped: fieldText(stored.stopped) ?? today } : {}) } };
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
	// A supplement being stopped can also be marked "not buying it again" here, so the person need not find
	// the decision on the Supplements card further down.
	const supplementStop = $derived(stopping && correcting?.detail.kind === 'supplement');
	// a "not buying it again" already recorded opens ticked, with its reason
	const prefill = untrack(() => (stopping && correcting ? stopPrefill(correcting.detail) : { noRebuy: false, why: '' }));
	let noRebuy = $state(prefill.noRebuy);
	let noRebuyWhy = $state(prefill.why);
	let busy = $state(false);
	// the end date the "no longer taken" box filled in, so unchecking it takes back only that day
	let autoStopped: string | null = null;
	let error = $state<string | null>(null);
	let saved = $state(0);

	// A medicine typed by hand gets the drug table's code when the person keeps the match the form
	// offers. The code is saved on the record and goes out with it; the checks read it before
	// the ingredient and the name. Asked a moment after typing stops; a supplement, or a name that already
	// has its code, is not asked about.
	let medMatch = $state<{ for: string; name: string; code_system: string; code: string } | null>(null);
	let useMedCode = $state(true);
	// the new name the person kept the saved code for; another name asks again
	let keepFor = $state<string | null>(null);
	$effect(() => {
		const name = (fieldText(f.name) ?? '').trim();
		const storedName = (fieldText(correcting?.detail?.name as string | null) ?? '').trim();
		const coded = !!correcting?.detail?.code && name === storedName;
		if (kind !== 'medication' || stopping || f.kind === 'supplement' || name.length < 3 || coded) {
			medMatch = null;
			return;
		}
		return askLater(
			() => lookupDrug(name),
			(m) => {
				medMatch = m && { for: name, ...m };
				// a saved code kept for this name is the person's answer already
				if (m) useMedCode = keepFor !== name;
			}
		);
	});
	// the match, only while it still belongs to the name in the form
	const match = $derived(medMatch && medMatch.for === (fieldText(f.name) ?? '').trim() ? medMatch : null);
	// A new name with no match taken: the saved code may be for another drug, so it goes unless kept here.
	const keepSavedCode = $derived(keepFor !== null && keepFor === (fieldText(f.name) ?? '').trim());
	const renamed = $derived(kind === 'medication' && !stopping && renamedIdentified(correcting?.detail, fieldText(f.name) ?? ''));
	// what taking the match removes: the form has no field for these, so it names them
	const replaced = $derived(renamed ? savedIdentity(correcting?.detail).filter((v) => v !== match?.code) : []);
	const medCode = () =>
		kind === 'medication' && !stopping ? medicineCode(correcting?.detail, fieldText(f.name) ?? '', useMedCode ? match : null, keepSavedCode) : {};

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
	// that field is named as an end date, not as the "until" that pairs with "since". An active diagnosis
	// shows an end only when one is stored, and that end stays editable, so a wrong one can be cleared.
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
	const maxDate = (k: string) => {
		if (kind === 'visit' && k === 'period_start') return visitDayMax(f.visit_status);
		if (kind === 'condition' && k === 'abatement') return conditionEndMax(f.abatement, today, correcting?.detail.abatement);
		if (((kind === 'observation' || kind === 'smoking') && k === 'date') ||
			(kind === 'medication' && k === 'stopped' && f.no_longer === '1')) return today;
	};
	// The end of a range starts at its start day: the browser's picker opens there and an earlier day is refused.
	const minDate = (k: string) => {
		const r = rangeFields(kind);
		return r && k === r.end ? endMin(f[r.start]) : undefined;
	};
	// A dose number is held to 1 to 99, except a stored dose that a correction leaves as it is (saved before
	// the bounds, or imported as it came), so a correction of the name or the day still saves.
	const bounded = (k: string) => !correcting || val(k) !== fieldText(correcting.detail?.[k] as string | number | null);
	const uid = $props.id();
	const COMPARATOR_OPTS: readonly [Comparator | '', string][] = [['', '='], ['<', '<'], ['<=' , '≤'], ['>', '>'], ['>=' , '≥']];
	const isValue = (k: string) => kind === 'observation' && k === 'value';
	let valueInput = $state<HTMLInputElement | undefined>();
	let rangeSubmitted = $state(false);
	const selectedCmp = $derived(normalizeComparator(fieldText(f.value_cmp)));
	const rawObs = $derived(fieldText(f.value) ?? '');
	const parsedObs = $derived(kind === 'observation' && !correcting ? parseManualValue(rawObs, selectedCmp) : null);
	const effectiveCmp = $derived(parsedObs
		? (parsedObs.kind === 'qualitative' ? '' : parsedObs.comparator ?? '')
		: (rawObs.trim() ? null : selectedCmp ?? ''));
	const isTextObs = $derived(parsedObs?.kind === 'qualitative' || parsedObs?.kind === 'titre');
	const isQualObs = $derived(parsedObs?.kind === 'qualitative');
	const refMode = $derived<'number' | 'text'>(isTextObs ? 'text' : f.ref_mode === 'text' ? 'text' : 'number');
	const rangeCheck = $derived(
		kind === 'observation' && !correcting
			? validateRefRange(refMode, fieldText(f.ref_low) ?? '', fieldText(f.ref_high) ?? '', fieldText(f.ref_text) ?? '', isTextObs)
			: ({ ok: true, ref_low: null, ref_high: null, ref_text: null } as const)
	);
	const showRangeErr = $derived(
		!rangeCheck.ok && (rangeSubmitted || Boolean(fieldText(f.ref_low) || fieldText(f.ref_high) || fieldText(f.ref_text)))
	);
	const refLowErr = $derived(showRangeErr && !rangeCheck.ok && (rangeCheck.field === 'ref_low' || rangeCheck.field === 'ref_bounds') ? t(rangeCheck.errKey) : null);
	const refHighErr = $derived(showRangeErr && !rangeCheck.ok && (rangeCheck.field === 'ref_high' || rangeCheck.field === 'ref_bounds') ? t(rangeCheck.errKey) : null);
	const refTextErr = $derived(showRangeErr && !rangeCheck.ok && rangeCheck.field === 'ref_text' ? t(rangeCheck.errKey) : null);
	$effect(() => {
		if (!valueInput || kind !== 'observation' || correcting) return;
		fieldError(valueInput, rawObs.trim() && parsedObs == null ? 'err_obs_value' : null);
	});
	function pickCmp(c: Comparator | '') {
		const stripped = stripInlineComparator(rawObs);
		const labelled = c ? applyLabelledTitreComparator(stripped, c) : null;
		f.value = labelled ?? stripped;
		f.value_cmp = labelled ? '' : c;
		error = null;
	}
	function checkValue(e: Event) {
		const el = e.currentTarget as HTMLInputElement;
		const raw = el.value;
		const typed = parseManualValue(raw);
		const chosen = normalizeComparator(fieldText(f.value_cmp));
		// keep the chosen comparator unless the value states its own or cannot take one
		if (typed && (stripInlineComparator(raw) !== raw || (chosen && parseManualValue(raw, chosen) == null))) {
			f.value_cmp = '';
		}
		const p = parseManualValue(raw, normalizeComparator(fieldText(f.value_cmp)));
		if (p && (p.kind === 'qualitative' || p.kind === 'titre')) f.ref_mode = 'text';
		else if (p?.kind === 'number' && !fieldText(f.ref_text)) f.ref_mode = 'number';
		fieldError(el, raw.trim() && p == null ? 'err_obs_value' : null);
	}
	let destroyed = false;
	onDestroy(() => (destroyed = true));

	async function save(e: SubmitEvent) {
		e.preventDefault();
		if (busy || observationTime === null) return;
		error = null;
		// no answer is chosen for the person: the block waits for one
		if (kind === 'smoking' && !SMOKING.some(([c]) => c === f.code)) {
			error = t('calc_smk_pick');
			return;
		}
		// an end before the start, said beside the form before the server refuses it
		if (rangeFields(kind) && rangeError(kind, correcting ? { ...correcting.detail, ...body() } : body())) {
			error = t('err_date_range');
			return;
		}
		let obsParsed: ReturnType<typeof parseManualValue> = null;
		let obsRange: Extract<ReturnType<typeof validateRefRange>, { ok: true }> | null = null;
		if (kind === 'observation' && !correcting) {
			obsParsed = parseManualValue(fieldText(f.value) ?? '', selectedCmp);
			if (!obsParsed) {
				error = t('err_obs_value');
				return;
			}
			const rc = validateRefRange(refMode, fieldText(f.ref_low) ?? '', fieldText(f.ref_high) ?? '', fieldText(f.ref_text) ?? '', isTextObs);
			if (!rc.ok) {
				rangeSubmitted = true;
				return;
			}
			rangeSubmitted = false;
			obsRange = rc;
		}
		busy = true;
		const k = kind;
		const dated = k === 'observation' || k === 'smoking';
		// what was sent, so an edit typed while the save is on its way survives the reset; a correction
		// never resets the form, so it needs no snapshot
		const submitted = correcting ? undefined : { ...f };
		const submittedDate = val('date') ?? today;
		let id: string | undefined;
		try {
			if (correcting) {
				await correctRecord(profile, correcting.kind, correcting.id, {
					...correcting.detail,
					// the drug table's code replaces the stored one; the form's own fields come after
					...medCode(),
					...body(),
					...(supplementStop ? stopDecision(correcting.detail, noRebuy, noRebuyWhy, todayIso()) : {}),
					reason: reason.trim()
				});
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
				const p = obsParsed!;
				id = (await addManualObservation(profile, {
					name: val('name')!,
					value: manualValueToSend(rawObs, p),
					value_cmp: p.kind === 'qualitative' ? null : p.comparator,
					unit: p.kind === 'number' ? val('unit') : null,
					ref_low: obsRange?.ref_low ?? null,
					ref_high: obsRange?.ref_high ?? null,
					ref_text: obsRange?.ref_text ?? null,
					effective_at: observationTime ?? submittedDate,
					note: val('note'),
					lab: val('lab')
				})).id;
			} else {
				id = (await createRecord(profile, kind, { ...body(), ...medCode() })).id;
			}
			// The request can finish after the parent has opened another form.
			if (destroyed) return;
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

<form use:appForm class="p2form" onsubmit={save} use:focusOnOpen={{ oncancel }} aria-label={stopping ? t('me_no_longer') : correcting ? t('me_correct') : t('me_add')}>
	{#if !correcting && kinds.length > 1}
		<div class="seg" role="group" aria-label={t('me_kind')}>
			{#each kinds as k (k)}<button type="button" class:on={k === kind} aria-pressed={k === kind} disabled={busy} onclick={() => pick(k)}>{kindName(k)}</button>{/each}
		</div>
	{/if}
	{#if kind === 'medication' && !stopping}
		<div class="seg" role="group" aria-label={t('med_f_kind')}>
			{#each ['medication', 'supplement'] as mk (mk)}<button type="button" class:on={(f.kind ?? 'medication') === mk} aria-pressed={(f.kind ?? 'medication') === mk} disabled={busy} onclick={() => (f.kind = mk)}>{t('med_k_' + mk)}</button>{/each}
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
					>{cap(t(key))}{#if isValue(k)}<input autocomplete="off"
							bind:this={valueInput}
							class="p2in"
							type="text"
							bind:value={f[k]}
							required={req}
							maxlength={MANUAL_RESULT_MAX_LENGTH}
							oninput={checkValue}
							aria-describedby="{uid}-val-hint"
						/>{:else}<input autocomplete="off" class="p2in" {type} bind:value={f[k]} required={req} disabled={kind === 'observation' && k === 'unit' && isTextObs} min={type === 'number' ? (bounded(k) ? 1 : undefined) : minDate(k)} max={type === 'number' ? (bounded(k) ? 99 : undefined) : maxDate(k)} aria-invalid={timeInvalid || undefined} aria-describedby={timeInvalid || hint(k) ? `${uid}-${k}` : undefined} />{/if}</label
				>
				{#if isValue(k)}
					<div class="dim mehint" id="{uid}-val-hint">{t('me_val_hint')}</div>
				{:else if timeInvalid}
					<div class="p2err" id="{uid}-{k}" role="alert">{t('err_local_time')}</div>
				{:else if hint(k)}
					<div class="dim mehint" id="{uid}-{k}">{hint(k)}</div>
				{/if}
			</div>
		{/each}
	</div>
	{#if kind === 'medication' && !stopping}
		<div class="mechoice">
			<span aria-hidden="true">{t('med_f_days')}</span>
			<div class="seg" role="group" aria-label={t('med_f_days')}>
				{#each WEEKDAYS as d (d)}{@const on = String(f.sched_days ?? '').split(',').includes(d)}<button type="button" class:on aria-pressed={on} disabled={busy} onclick={() => toggleDay(f, d)}>{t('med_day_' + d)}</button>{/each}
			</div>
		</div>
		<label class="mechoice"
			>{t('med_f_times')}<input autocomplete="off" class="p2in" type="text" inputmode="numeric" placeholder="08:00, 20:00" bind:value={f.sched_times} disabled={busy} /></label
		>
		<label class="mecheck"
			><input type="checkbox" checked={f.no_longer === '1'} disabled={busy} onchange={(e) => {
				// no longer taken ends today unless another day is given; unchecked, that day goes again
				autoStopped = toggleNoLonger(f, e.currentTarget.checked, today, autoStopped);
			}} />{t('me_no_longer')}</label
		>
		{#if match}
			<label class="mecheck"
				><input type="checkbox" bind:checked={useMedCode} disabled={busy} />{tf('med_code_match', { name: match.name, code: match.code })}</label
			>
		{/if}
		{#if renamed && !(match && useMedCode)}
			<label class="mecheck"
				><input type="checkbox" checked={keepSavedCode} onchange={(e) => (keepFor = e.currentTarget.checked ? (fieldText(f.name) ?? '').trim() : null)} disabled={busy} />{tf('med_code_keep', { saved: savedIdentity(correcting?.detail).join(', ') })}</label
			>
		{:else if replaced.length}
			<div class="mecheck">{tf('med_code_goes', { saved: replaced.join(', ') })}</div>
		{/if}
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
		<div class="meobs-extras">
			<div class="mechoice">
				<span aria-hidden="true">{t('me_f_cmp')}</span>
				<div class="seg" role="group" aria-label={t('me_f_cmp')}>
					{#each COMPARATOR_OPTS as [code, sym] (code)}
						<button type="button" class:on={effectiveCmp === code} aria-pressed={effectiveCmp === code} disabled={busy || (isQualObs && code !== '')} title={code === '' ? t('me_cmp_eq') : sym} onclick={() => pickCmp(code)}>{sym}</button>
					{/each}
				</div>
			</div>
			<div class="mechoice">
				<span aria-hidden="true">{t('me_f_range')}</span>
				<div class="seg" role="group" aria-label={t('me_f_range')}>
					<button type="button" class:on={refMode === 'number'} aria-pressed={refMode === 'number'} disabled={busy || isTextObs} onclick={() => (f.ref_mode = 'number')}>{t('me_ref_num')}</button>
					<button type="button" class:on={refMode === 'text'} aria-pressed={refMode === 'text'} disabled={busy} onclick={() => (f.ref_mode = 'text')}>{t('me_ref_text_mode')}</button>
				</div>
			</div>
		</div>
		<div class="mefields">
			{#if refMode === 'number'}
				<div>
					<label>{t('me_f_ref_low')}<input autocomplete="off" class="p2in" type="text" inputmode="decimal" bind:value={f.ref_low} aria-invalid={Boolean(refLowErr) || undefined} aria-describedby={refLowErr ? `${uid}-ref-low-err` : undefined} /></label>
					{#if refLowErr}<div class="p2err" id="{uid}-ref-low-err" role="alert">{refLowErr}</div>{/if}
				</div>
				<div>
					<label>{t('me_f_ref_high')}<input autocomplete="off" class="p2in" type="text" inputmode="decimal" bind:value={f.ref_high} aria-invalid={Boolean(refHighErr) || undefined} aria-describedby={refHighErr ? `${uid}-ref-high-err` : undefined} /></label>
					{#if refHighErr}<div class="p2err" id="{uid}-ref-high-err" role="alert">{refHighErr}</div>{/if}
				</div>
			{:else}
				<div>
					<label>{t('me_f_ref_text')}<input autocomplete="off" class="p2in" type="text" bind:value={f.ref_text} placeholder={t('me_ref_text_ph')} maxlength={MANUAL_RESULT_MAX_LENGTH} aria-invalid={Boolean(refTextErr) || undefined} aria-describedby={refTextErr ? `${uid}-ref-text-err` : undefined} /></label>
					{#if refTextErr}<div class="p2err" id="{uid}-ref-text-err" role="alert">{refTextErr}</div>{/if}
				</div>
			{/if}
		</div>
		<label>{t('me_f_note')}<input autocomplete="off" class="p2in" bind:value={f.note} maxlength="4000" /></label>
	{/if}
	{#if supplementStop}
		<label class="mecheck"><input type="checkbox" bind:checked={noRebuy} disabled={busy} />{t('med_stop_no_rebuy')}</label>
		{#if noRebuy}<label>{t('med_stop_no_rebuy_why')}<input autocomplete="off" class="p2in" bind:value={noRebuyWhy} maxlength="500" disabled={busy} /></label>{/if}
	{/if}
	{#if correcting}
		<label>{t('me_reason')}<input autocomplete="off" class="p2in" bind:value={reason} required maxlength="500" /></label>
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
	.meobs-extras {
		display: flex;
		flex-wrap: wrap;
		gap: 8px 16px;
		align-items: end;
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
