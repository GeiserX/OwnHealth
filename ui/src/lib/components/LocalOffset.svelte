<script lang="ts">
	import { t } from '#lib/i18n/index.svelte';
	import { occurrences, offsetLabel } from '#lib/logic/calendar';

	let { local, label, choice = $bindable('') }: {local:string; label:string; choice:string} = $props();
	const options = $derived(occurrences(local));
</script>

{#if local && !options.length}
	<div role="alert" class="p2err">{label} · {t('err_local_time')}</div>
{:else if options.length > 1}
	<label>{label} · {t('clock_repeat')}
		<select class="p2in" bind:value={choice}>
			<option value="">—</option>
			{#each options as iso (iso)}<option value={iso}>{offsetLabel(iso)}</option>{/each}
		</select>
	</label>
{/if}
