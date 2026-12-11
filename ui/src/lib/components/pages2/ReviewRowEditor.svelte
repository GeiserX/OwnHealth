<script lang="ts">
	import { appForm, fieldError } from '#lib/actions/appForm';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { t } from '#lib/i18n/index.svelte';
	import { decimalText } from '#lib/logic/format';

	type Observation = Record<string, string | number | null | undefined>;
	let { obs, busy, onsave, oncancel }: {
		obs: Observation;
		busy: boolean;
		onsave: (edits: Record<string, unknown>) => Promise<unknown>;
		oncancel: () => void;
	} = $props();
	const fields = ['value_num', 'unit_ucum', 'loinc', 'alias_group'] as const;
	const initial = () => fields.map((key) => String(obs[key] ?? ''));
	let ed = $state(initial());
	let invalid = $state(false);

	function save(e: SubmitEvent) {
		e.preventDefault();
		const value = ed[0].trim() === '' ? '' : decimalText(ed[0]);
		if (value == null) {
			invalid = true;
			return;
		}
		invalid = false;
		const edits: Record<string, unknown> = {};
		const input = [value, ...ed.slice(1)];
		for (const [index, key] of fields.entries()) {
			if (input[index] !== String(obs[key] ?? '')) edits[key] = input[index] || null;
		}
		void onsave(edits);
	}

	function checkDecimal(e: Event) {
		const el = e.currentTarget as HTMLInputElement;
		fieldError(el, el.value.trim() && decimalText(el.value) == null ? 'err_decimal' : null);
	}
</script>

<form use:appForm class="p2row" onsubmit={save} use:focusOnOpen={{ oncancel }}>
	{#if obs.printed_name}<span class="dim printed">“{obs.printed_name}”</span>{/if}
	<label>{t('i2_value')}<input autocomplete="off" class="p2in num" style="width:80px" inputmode="decimal" bind:value={ed[0]} oninput={checkDecimal} /></label>
	<label>{t('i2_unit')}<input autocomplete="off" class="p2in" style="width:90px" bind:value={ed[1]} /></label>
	<label>{t('i2_loinc_code')}<input autocomplete="off" class="p2in mono" style="width:90px" bind:value={ed[2]} /></label>
	<label title={t('i2_group_key_d')}>{t('i2_group_key')}<input autocomplete="off" class="p2in mono" style="width:120px" bind:value={ed[3]} required /></label>
	<button class="btn sm ok" type="submit" disabled={busy}>{t('i2_save_accept')}</button>
	<button class="btn sm" type="button" onclick={oncancel}>{t('i2_cancel')}</button>
	{#if invalid}<span role="alert">{t('err_decimal')}</span>{/if}
</form>

<style>
	form { align-items: end; }
	.printed { flex-basis: 100%; }
	label { display: grid; gap: 2px; color: var(--muted); }
</style>
