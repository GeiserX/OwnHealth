<script lang="ts">
	import LocalOffset from '#lib/components/LocalOffset.svelte';
	import { occurrences } from '#lib/logic/calendar';
	let startChoice = $state('');
	let endChoice = $state('');
	import { appForm } from '#lib/actions/appForm';
	import { untrack } from 'svelte';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { endBeforeStart, endMin } from '#lib/logic/date_range';
	import {
		APPOINTMENT_STATUSES, SUPPLEMENT_DECISIONS, retractCarePlan, saveCarePlan,
		type Appointment, type CarePlan, type CarePlanKind, type SupplementPlan
	} from '#lib/api/care-plans';
	import { ApiError } from '#lib/api/core';
	import type { RecordOut } from '#lib/api/types';
	import { errText, tf } from '#lib/components/pages1/util.svelte';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { appointmentTime, linkChange, linkedId, localTime, MAX_PREP, MAX_TEXT, targetDate, type linkTargets } from './care-plans';

	let {
		profile, kind, row, retracting, canChangeLink, targets, loadingLinks, linkError, busy = $bindable(),
		onretrylinks, onstale, onsaved, oncancel
	}: {
		profile: string;
		kind: CarePlanKind;
		row: CarePlan | null;
		retracting: boolean;
		canChangeLink: boolean;
		targets: ReturnType<typeof linkTargets>;
		loadingLinks: boolean;
		linkError: Error | null;
		busy: boolean;
		onretrylinks: () => void;
		onstale: () => void;
		onsaved: () => void;
		oncancel: () => void;
	} = $props();

	const appointments = $derived(kind === 'appointment');
	// The form is mounted for one add, correction or retraction.
	function appointmentDraft(value: Appointment | null) {
		return {
			title: value?.title ?? '',
			start: localTime(value?.starts_at ?? null),
			end: localTime(value?.ends_at ?? null),
			status: value?.appointment_status ?? 'planned',
			provider: value?.provider ?? '',
			location: value?.location ?? '',
			prep: value?.prep ?? ''
		};
	}
	function supplementDraft(value: SupplementPlan | null) {
		return {
			name: value?.name ?? '',
			decision: value?.decision ?? 'planned',
			dose: value?.dose_text ?? '',
			schedule: value?.schedule_text ?? '',
			reason: value?.reason_text ?? '',
			start: value?.starts_on ?? '',
			end: value?.ends_on ?? ''
		};
	}
	const appointment = $state(untrack(() => appointmentDraft(row?.kind === 'appointment' ? row : null)));
	const supplement = $state(untrack(() => supplementDraft(row?.kind === 'supplement_plan' ? row : null)));
	let selected = $state(untrack(() => row ? linkedId(row) ?? '' : ''));
	let reason = $state('');
	let error = $state<string | null>(null);
	let stale = $state(false);
	const previousLink = $derived(row ? linkedId(row) : null);
	const previousTarget = $derived(previousLink ? targets.byId.get(previousLink) : undefined);
	const keepOption = $derived(previousLink && !targets.current.some((target) => target.id === previousLink));
	const optional = (text: string) => text.trim() || null;

	function targetName(target: RecordOut) {
		const date = targetDate(target, intlLocale(i18n.lang));
		const name = target.title || t('h1_ty_visit');
		return date ? name + ' · ' + date : name;
	}

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		if (busy || stale) return;
		error = null;
		busy = true;
		try {
			if (retracting && row) {
				if (!reason.trim()) {
					error = t('cp_reason_required');
					return;
				}
				await withStepUp(() => retractCarePlan(profile, kind, row.id, reason.trim()));
			} else if (appointments) {
				const previous = row?.kind === 'appointment' ? row : null;
				const start = appointmentTime(appointment.start, previous?.starts_at ?? null, startChoice);
				const end = appointmentTime(appointment.end, previous?.ends_at ?? null, endChoice);
				if ((appointment.start && !start) || (appointment.end && !end)) {
					error = t(occurrences(!start ? appointment.start : appointment.end).length ? 'clock_repeat' : 'err_local_time');
					return;
				}
				if (!start || !appointment.title.trim()) {
					error = t('cp_required_appointment');
					return;
				}
				if (endBeforeStart(start, end)) {
					error = t('err_date_range');
					return;
				}
				if (Array.from(appointment.prep.trim()).length > MAX_PREP) {
					error = tf('cp_preparation_limit', { max: MAX_PREP });
					return;
				}
				const effective = previous?.effective_at;
				await withStepUp(() => saveCarePlan(profile, 'appointment', {
					title: appointment.title.trim(),
					starts_at: start,
					ends_at: end,
					appointment_status: appointment.status,
					provider: optional(appointment.provider),
					location: optional(appointment.location),
					prep: optional(appointment.prep),
					...(canChangeLink && linkChange('visit_id', selected, previous)),
					effective_at: effective && Date.parse(effective) !== Date.parse(previous.starts_at) ? effective : undefined,
					reason: optional(reason) ?? undefined
				}, previous?.id));
			} else {
				if (!supplement.name.trim()) {
					error = t('cp_name_required');
					return;
				}
				if (endBeforeStart(supplement.start, supplement.end)) {
					error = t('err_date_range');
					return;
				}
				await withStepUp(() => saveCarePlan(profile, 'supplement_plan', {
					name: supplement.name.trim(),
					decision: supplement.decision,
					dose_text: optional(supplement.dose),
					schedule_text: optional(supplement.schedule),
					reason_text: optional(supplement.reason),
					starts_on: optional(supplement.start),
					ends_on: optional(supplement.end),
					...(canChangeLink && linkChange('course_id', selected, row)),
					effective_at: row?.effective_at,
					reason: optional(reason) ?? undefined
				}, row?.id));
			}
			onsaved();
		} catch (err) {
			if (err instanceof ApiError && row && (err.status === 409 || err.status === 404)) {
				stale = true;
				error = t('cp_stale');
				onstale();
			} else if (err instanceof ApiError && err.code === 'care_plan_link_read_only') {
				error = t('cp_link_read_only');
			} else if (err instanceof ApiError && err.status === 422) {
				const unavailable = /^(visit_id|course_id):/.test(err.message);
				error = t(unavailable ? 'cp_link_unavailable' : 'cp_invalid');
				if (unavailable) onretrylinks();
			} else {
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
			<label>{t('me_reason')}<input autocomplete="off" class="p2in" bind:value={reason} maxlength={MAX_TEXT} required /></label>
		{:else}
			{#if appointments}
				<label>{t('cp_appointment_title')}<input autocomplete="off" class="p2in" bind:value={appointment.title} maxlength={MAX_TEXT} required /></label>
				<div class="fields">
					<label>{t('cp_start_time')}<input class="p2in" type="datetime-local" bind:value={appointment.start} required /></label>
					<LocalOffset local={appointment.start} label={t('cp_start_time')} bind:choice={startChoice} />
					<label>{t('cp_end_time')}<input class="p2in" type="datetime-local" bind:value={appointment.end} /></label>
					<LocalOffset local={appointment.end} label={t('cp_end_time')} bind:choice={endChoice} />
					<label>{t('cp_provider')}<input autocomplete="off" class="p2in" bind:value={appointment.provider} maxlength={MAX_TEXT} /></label>
					<label>{t('cp_location')}<input autocomplete="off" class="p2in" bind:value={appointment.location} maxlength={MAX_TEXT} /></label>
				</div>
				<label>
					{t('me_f_cstatus')}
					<select class="p2in" bind:value={appointment.status}>
						{#each APPOINTMENT_STATUSES as status (status)}<option value={status}>{t('cp_appointment_' + status)}</option>{/each}
					</select>
				</label>
				<label>
					{t('cp_preparation')}
					<textarea autocomplete="off" class="p2in" rows="4" bind:value={appointment.prep}></textarea>
					<span class="dim">{tf('cp_preparation_limit', { max: MAX_PREP })}</span>
				</label>
			{:else}
				<label>{t('cp_plan_name')}<input autocomplete="off" class="p2in" bind:value={supplement.name} maxlength={MAX_TEXT} required /></label>
				<label>
					{t('med_sup_decision')}
					<select class="p2in" bind:value={supplement.decision}>
						{#each SUPPLEMENT_DECISIONS as decision (decision)}<option value={decision}>{t('cp_decision_' + decision)}</option>{/each}
					</select>
				</label>
				<div class="fields">
					<label>{t('me_f_dose')}<input autocomplete="off" class="p2in" bind:value={supplement.dose} maxlength={MAX_TEXT} /></label>
					<label>{t('med_f_schedule')}<input autocomplete="off" class="p2in" bind:value={supplement.schedule} maxlength={MAX_TEXT} /></label>
				</div>
				<label>{t('med_reason')}<textarea autocomplete="off" class="p2in" rows="2" maxlength={MAX_TEXT} bind:value={supplement.reason}></textarea></label>
				<div class="fields">
					<label>{t('cp_start_date')}<input class="p2in" type="date" bind:value={supplement.start} /></label>
					<label>{t('me_f_end')}<input class="p2in" type="date" bind:value={supplement.end} min={endMin(supplement.start)} /></label>
				</div>
			{/if}
			{#if !canChangeLink}
				<span class="dim">{t('cp_link_read_only')}</span>
			{:else if !appointments || appointment.status === 'completed' || previousLink || selected}
				<label>
					{t(appointments ? 'cp_linked_visit' : 'cp_linked_course')}
					<select class="p2in" bind:value={selected} disabled={loadingLinks}>
						<option value="">{t('cp_no_link')}</option>
						{#if keepOption && previousLink}
							<option value={previousLink}>{previousTarget ? targetName(previousTarget) : t('cp_link_unavailable')}</option>
						{/if}
						{#each targets.current as target (target.id)}
							<option value={target.id}>{targetName(target)}</option>
						{/each}
					</select>
				</label>
				{#if loadingLinks}
					<span class="dim" role="status">{t('loading')}</span>
				{:else if linkError}
					<div class="p2row">
						<span class="p2err" role="alert">{errText(linkError)}</span>
						<button class="btn sm" type="button" onclick={onretrylinks}>{t('retry')}</button>
					</div>
				{:else if !targets.current.length && !previousLink}
					<span class="dim">{t(appointments ? 'cp_no_visits' : 'cp_no_courses')}</span>
				{/if}
			{/if}
			{#if row}<label>{t('me_reason')}<input autocomplete="off" class="p2in" bind:value={reason} maxlength={MAX_TEXT} /></label>{/if}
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
	.fields {
		display: grid;
		grid-template-columns: repeat(2, minmax(0, 1fr));
		gap: 8px;
	}
	@media (max-width: 540px) {
		.fields {
			grid-template-columns: 1fr;
		}
	}
	textarea {
		resize: vertical;
	}
	.actions {
		justify-content: flex-end;
	}
</style>
