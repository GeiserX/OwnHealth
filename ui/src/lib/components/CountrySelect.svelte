<script lang="ts">
	// A profile's country, picked by name in the reader's language; the value stays the two-letter code the
	// server stores ('' for none). It decides which country's screenings and vaccines Due lists.
	import { i18n } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { countryOptions } from '#lib/logic/country';

	let { value = $bindable(''), id }: { value?: string; id?: string } = $props();
	const options = $derived(countryOptions(intlLocale(i18n.lang), value));
	// the server stores upper case; an older lower-case value still selects its country
	$effect(() => {
		if (value && value !== value.toUpperCase()) value = value.toUpperCase();
	});
</script>

<select class="p2in" {id} bind:value autocomplete="country">
	<option value="">—</option>
	{#each options as o (o.code)}<option value={o.code}>{o.name}</option>{/each}
</select>
