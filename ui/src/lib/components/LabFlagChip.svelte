<script lang="ts">
	// A lab's own flag in words, in the colours of the status words, with the code as printed in the tooltip.
	import { t } from '#lib/i18n/index.svelte';
	import { labFlag } from '#lib/logic/labflag';

	let { code }: { code: string } = $props();
	const f = $derived(labFlag(code));
</script>

{#if f}
	<span class="pill p-{f.status}" title="{t('h1_lg_flags')} · {code}"><i aria-hidden="true"></i>{t(f.key)}</span>
{:else}
	<span class="flag" title={t('h1_lg_flags')}>{code}</span>
{/if}
