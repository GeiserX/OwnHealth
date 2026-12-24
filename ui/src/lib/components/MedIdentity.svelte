<script lang="ts">
	// Which drug a medicine or supplement is checked as, on every card that lists it: a line when its saved
	// code and its words name different drugs, and a line when only the code names the drug. The server says
	// which drug it is (`drug_identity`), so all cards agree. Nothing shows when the name says it already.
	import { cap, tf } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { conflictOf, onlyByCode, type Identified } from '#lib/logic/meds';

	let { record }: { record: Identified } = $props();
	const conflict = $derived(conflictOf(record));
	const coded = $derived(onlyByCode(record));
</script>

{#if conflict}
	<div class="line"><span class="pill p-watch"><i aria-hidden="true"></i>{t('med_id_conflict')}</span> <span class="muted">{tf('med_id_conflict_d', { code_drug: cap(conflict.code_drug), text_drug: cap(conflict.text_drug) })}</span></div>
{:else if coded}
	<div class="muted line">{tf('med_checked_as', { drug: cap(coded) })}</div>
{/if}

<style>
	.line {
		font-size: 12px;
		margin-top: 3px;
	}
</style>
