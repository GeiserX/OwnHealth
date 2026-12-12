<script lang="ts">
	import { appForm } from '#lib/actions/appForm';
	import { untrack } from 'svelte';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { retractLog, saveLog, type LogRecord } from '#lib/api/health-log';
	import { ApiError } from '#lib/api/core';
	import { errText, tf } from '#lib/components/pages1/util.svelte';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { body, courseLabel, draftOf, errorField, fieldKey, InvalidLocalTime, missing, optionKey, type FieldUi, type KindUi, type LinkOption } from './kinds';

	let {
		profile, spec, row, retracting, canChangeLink, targets, loadingLinks, busy = $bindable(),
		onstale, onsaved, oncancel
	}: {
		profile: string;
		spec: KindUi;
		row: LogRecord | null;
		retracting: boolean;
		canChangeLink: boolean;
		/** Linkable records by field name: what this reader can see. */
		targets: Record<string, LinkOption[]>;
		loadingLinks: boolean;
		busy: boolean;
		onstale: () => void;
		onsaved: () => void;
		oncancel: () => void;
	} = $props();

	// The form is mounted for one add, correction or retraction.
	const draft = $state<Record<string, string>>(
		untrack(() => draftOf(spec, row))
	);
	let reason = $state('');
	let error = $state<string | null>(null);
	let stale = $state(false);
	const id = (name: string) => `hl-${spec.kind}-${name}`;

	function inputType(field: FieldUi) {
		if (field.dateField) return 'time';
		if (field.type === 'datetime') return 'datetime-local';
		if (field.type === 'date') return 'date';
		return field.type === 'number' || field.type === 'int' ? 'number' : 'text';
	}

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		if (busy || stale) return;
		error = null;
		if (retracting && row) {
			if (!reason.trim()) {
				error = t('hl_reason_required');
				return;
			}
		} else {
			const empty = missing(spec, draft);
			if (empty.length) {
				error = tf('hl_missing', { fields: empty.map((name) => t(fieldKey(spec.kind, name))).join(', ') });
				return;
			}
		}
		busy = true;
		try {
			if (retracting && row) {
				await withStepUp(() => retractLog(profile, spec.collection, row.id, reason.trim()));
			} else {
				const payload = body(spec, draft, row, canChangeLink);
				if (row && reason.trim()) payload.correction_reason = reason.trim();
				await withStepUp(() => saveLog(profile, spec.collection, payload, row?.id));
			}
			onsaved();
		} catch (err) {
			if (err instanceof InvalidLocalTime) {
				error = t('err_local_time');
			} else if (err instanceof ApiError && row && (err.status === 409 || err.status === 404)) {
				stale = true;
				error = t('hl_stale');
				onstale();
			} else if (err instanceof ApiError && err.code === 'link_read_only') {
				error = t('hl_link_read_only');
			} else if (err instanceof ApiError && err.status === 422) {
				const field = errorField(spec, err.message);
				error = field ? tf('hl_check_field', { field: t(fieldKey(spec.kind, field)) }) : t('hl_invalid');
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
			<p class="muted">{t('hl_retract_note')}</p>
			<label>{t('me_reason')}<input autocomplete="off" class="p2in" bind:value={reason} maxlength={500} required /></label>
		{:else}
			<div class="fields">
				{#each spec.fields.filter((f) => f.recordKind !== 'cycle_entry' || targets[f.name]) as field (field.name)}
					{@const label = t(fieldKey(spec.kind, field.name)) + (field.required ? ' *' : '')}
					<div class:wide={field.type === 'textarea' || field.type === 'list' || field.type === 'link'}>
						{#if field.type === 'link' && !canChangeLink}
							<span>{label}</span>
							<span class="dim">{t('hl_link_read_only')}</span>
						{:else if field.type === 'link'}
							<label for={id(field.name)}>{label}</label>
							<select id={id(field.name)} class="p2in" bind:value={draft[field.name]} disabled={loadingLinks}>
								<option value="">{t('hl_no_link')}</option>
								{#if draft[field.name] && !(targets[field.name] ?? []).some((target) => target.id === draft[field.name])}
									<option value={draft[field.name]}>{t('hl_link_unavailable')}</option>
								{/if}
								{#each targets[field.name] ?? [] as target (target.id)}
									<option value={target.id}>{target.record ? courseLabel(target.record, t('src_st_' + target.record.status), intlLocale(i18n.lang)) : target.title}</option>
								{/each}
							</select>
						{:else if field.type === 'enum'}
							<label for={id(field.name)}>{label}</label>
							<select id={id(field.name)} class="p2in" bind:value={draft[field.name]}>
								<option value="">{t('hl_not_set')}</option>
								{#each field.options ?? [] as option (option)}
									<option value={option}>{t(optionKey(spec.kind, field.name, option))}</option>
								{/each}
							</select>
						{:else if field.type === 'textarea' || field.type === 'list'}
							<label for={id(field.name)}>{label}</label>
							<textarea id={id(field.name)} autocomplete="off" class="p2in" rows="3" maxlength={field.max} bind:value={draft[field.name]}></textarea>
						{:else}
							<label for={id(field.name)}>{label}</label>
							<input
								id={id(field.name)}
								class="p2in"
								autocomplete="off"
								type={inputType(field)}
								step={field.type === 'number' ? 'any' : field.type === 'int' ? 1 : undefined}
								min={field.type === 'number' ? 0 : field.min}
								max={field.type === 'int' ? field.max : undefined}
								inputmode={field.type === 'number' ? 'decimal' : field.type === 'int' ? 'numeric' : undefined}
								maxlength={field.type === 'text' ? field.max : undefined}
								required={field.required}
								value={draft[field.name]}
								oninput={(e) => draft[field.name] = e.currentTarget.value}
							/>
						{/if}
						{#if (field.type !== 'link' || canChangeLink) && t(fieldKey(spec.kind, field.name) + '_hint') !== fieldKey(spec.kind, field.name) + '_hint'}
							<span class="dim">{t(fieldKey(spec.kind, field.name) + '_hint')}</span>
						{/if}
					</div>
				{/each}
			</div>
			{#if row}<label>{t('me_reason')}<input autocomplete="off" class="p2in" bind:value={reason} maxlength={500} /></label>{/if}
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
	.fields > div {
		display: grid;
		gap: 3px;
		min-width: 0;
	}
	.fields > .wide {
		grid-column: 1 / -1;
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
