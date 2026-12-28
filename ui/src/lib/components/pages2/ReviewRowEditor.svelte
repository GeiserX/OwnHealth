<script lang="ts">
	import { appForm, fieldError } from '#lib/actions/appForm';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { t } from '#lib/i18n/index.svelte';
	import { untrack } from 'svelte';
	import { utcDay } from '#lib/logic/date_problems';
	import { decimalText } from '#lib/logic/format';

	type Observation = Record<string, string | number | null | undefined>;
	let { obs, busy, start = {}, locked = false, asksDay = false, onsave, oncancel }: {
		obs: Observation;
		busy: boolean;
		/** Typed values that the form opens with, over those of `obs`. */
		start?: Record<string, unknown>;
		/** The request with these values runs: a later one would be lost. The fields keep the focus. */
		locked?: boolean;
		/** No date was read for the row: the form asks for the collection day, and saves nothing without it (#648). */
		asksDay?: boolean;
		/** Gives a question when a saved result may already hold the reading: it is then stored only with `separateFor` that question. */
		onsave: (edits: Record<string, unknown>, separateFor?: string) => Promise<unknown>;
		oncancel: () => void;
	} = $props();
	const fields = ['value_num', 'unit_ucum', 'loinc', 'alias_group'] as const;
	const stored = () => fields.map((key) => String(obs[key] ?? ''));
	/** The values the form opened on: a list that loads again must not turn a field nobody touched into an edit. */
	const opened = stored();
	const initial = () => fields.map((key, i) => (key in start ? String(start[key] ?? '') : opened[i]));
	let ed = $state(initial());
	const dayOf = (at: unknown) => (typeof at === 'string' ? at.slice(0, 10) : '');
	let takenOn = $state(untrack(() => dayOf(start.effective_at)));
	let today = $state(utcDay());
	let invalid = $state(false);
	/** The question about the fields as they are now. It lives here, so the answer always sends what is on screen. */
	let asked = $state<'arc_maybe_saved' | 'arc_error'>();
	/** What the server asked last, for the answer. */
	let question: string | undefined;
	let typed = false;

	async function save(separateFor?: string) {
		asked = undefined;
		const value = ed[0].trim() === '' ? '' : decimalText(ed[0]);
		if (value == null) {
			invalid = true;
			return;
		}
		invalid = false;
		const edits: Record<string, unknown> = {};
		const input = [value, ...ed.slice(1)];
		for (const [index, key] of fields.entries()) {
			if (input[index] !== opened[index]) edits[key] = input[index] || null;
		}
		if (asksDay) edits.effective_at = `${takenOn}T00:00:00+00:00`;
		typed = false;
		// a question about fields that changed meanwhile is no question about these
		const answer = await onsave(edits, separateFor);
		if (typeof answer !== 'string') return;
		question = answer;
		asked = typed ? 'arc_error' : 'arc_maybe_saved';
	}

	function checkDecimal(e: Event) {
		const el = e.currentTarget as HTMLInputElement;
		fieldError(el, el.value.trim() && decimalText(el.value) == null ? 'err_decimal' : null);
	}
</script>

<form use:appForm class="p2row" onsubmit={(e) => { e.preventDefault(); void save(); }}
	oninput={() => { typed = true; asked = undefined; }} use:focusOnOpen={{ oncancel }}>
	{#if obs.printed_name}<span class="dim printed">“{obs.printed_name}”</span>{/if}
	{#if asksDay}<label>{t('i2_dp_day')}<input class="p2in" type="date" required max={today} bind:value={takenOn} readonly={locked} onfocus={() => (today = utcDay())} /></label>{/if}
	<label>{t('i2_value')}<input autocomplete="off" class="p2in num" style="width:80px" inputmode="decimal" bind:value={ed[0]} readonly={locked} oninput={checkDecimal} /></label>
	<label>{t('i2_unit')}<input autocomplete="off" class="p2in" style="width:90px" bind:value={ed[1]} readonly={locked} /></label>
	<label>{t('i2_loinc_code')}<input autocomplete="off" class="p2in mono" style="width:90px" bind:value={ed[2]} readonly={locked} /></label>
	<label title={t('i2_group_key_d')}>{t('i2_group_key')}<input autocomplete="off" class="p2in mono" style="width:120px" bind:value={ed[3]} readonly={locked} required /></label>
	<button class="btn sm ok" type="submit" disabled={busy}>{t('i2_save_accept')}</button>
	<button class="btn sm" type="button" onclick={oncancel}>{t('i2_cancel')}</button>
	{#if invalid}<span role="alert">{t('err_decimal')}</span>{/if}
	{#if asked}<p role="alert">{t(asked)}</p>{/if}
	{#if asked === 'arc_maybe_saved'}
		<button class="btn sm" type="button" disabled={busy} onclick={() => save(question)}>{t('arc_separate')}</button>
	{/if}
</form>

<style>
	form { align-items: end; }
	.printed, p { flex-basis: 100%; }
	p { margin: 0; }
	label { display: grid; gap: 2px; color: var(--muted); }
</style>
