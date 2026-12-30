<script lang="ts">
	// The mockup's floating tooltip (.tip), positioned next to the pointer and kept inside the window: at
	// high zoom the window is narrower than a point's distance from its left edge plus the tooltip.
	import type { Snippet } from 'svelte';
	import { tipPlace } from '#lib/logic/axis';

	let { x, y, children }: { x: number; y: number; children: Snippet } = $props();
	let w = $state(0);
	let h = $state(0);
	let vw = $state(0);
	let vh = $state(0);
	const at = $derived(tipPlace(x, y, w, h, vw, vh));
</script>

<svelte:window bind:innerWidth={vw} bind:innerHeight={vh} />
<div class="tip" role="tooltip" bind:offsetWidth={w} bind:offsetHeight={h} style="display:block;width:max-content;max-width:min(280px, calc(100vw - 16px));left:{at.left}px;top:{at.top}px">{@render children()}</div>
