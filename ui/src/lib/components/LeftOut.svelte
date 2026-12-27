<script lang="ts">
	// One line on an import's receipt: how many parts were left out, and why. Nothing when none were.
	import { tf, tp } from '#lib/components/pages1/util.svelte';
	import { leftOut } from '#lib/logic/left_out';

	/** `reasons` as the import counted them; `all` counts every skipped resource, not only the parts of a panel. */
	let { reasons, all = false }: { reasons: unknown; all?: boolean } = $props();

	const parts = $derived(leftOut(reasons, all));
	// the reasons add up to the parts; with no part of a panel among them there is nothing to explain
	const why = $derived(
		parts.noValue || parts.unread
			? [
					parts.noValue ? tf('i2_left_out_no_value', { n: parts.noValue }) : '',
					parts.unread ? tf('i2_left_out_unread', { n: parts.unread }) : '',
					parts.other ? tf('i2_left_out_other', { n: parts.other }) : ''
				]
					.filter(Boolean)
					.join(', ')
			: ''
	);
</script>

{#if parts.n}<div class="dim" style="font-size:11.5px">{tp('i2_left_out', parts.n)}{why ? ` (${why})` : ''}</div>{/if}
