<script lang="ts">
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
		el.setCustomValidity(el.value.trim() && decimalText(el.value) == null ? t('err_decimal') : '');
	}
</script>

<form class="p2row" onsubmit={save} use:focusOnOpen={{ oncancel }}>
	<input class="p2in num" style="width:80px" inputmode="decimal" bind:value={ed[0]} oninput={checkDecimal} aria-label={t('i2_value')} placeholder={t('i2_value')} />
	<input class="p2in" style="width:90px" bind:value={ed[1]} aria-label={t('i2_unit')} placeholder={t('i2_unit')} />
	<input class="p2in mono" style="width:90px" bind:value={ed[2]} aria-label="LOINC" placeholder="LOINC" />
	<input class="p2in mono" style="width:120px" bind:value={ed[3]} aria-label={t('i2_group')} placeholder={t('i2_group')} required />
	<button class="btn sm ok" type="submit" disabled={busy}>{t('i2_save_accept')}</button>
	<button class="btn sm" type="button" onclick={oncancel}>{t('i2_cancel')}</button>
	{#if invalid}<span role="alert">{t('err_decimal')}</span>{/if}
</form>
