<script lang="ts">
	import type { Snippet } from 'svelte';
	let { locked, children }: { locked: boolean; children: Snippet } = $props();
</script>

<fieldset disabled={locked}>{@render children()}</fieldset>

<style>
	fieldset { display: contents; }
</style>
