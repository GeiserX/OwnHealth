<script lang="ts">
	// A feature this install has off, shown where its form or file picker would be: what is off, who
	// turns it on, the settings that do it (from GET /api/me), and the setup guide. `compact` is one
	// line inside a form or card; otherwise it is the page's banner.
	import { t } from '#lib/i18n/index.svelte';
	import { FEATURE_DOCS, featureOffId, featureSettings, type Feature } from '#lib/logic/features';
	import { app } from '#lib/state/app.svelte';

	// `id`: what the controls this feature turns off point at (`offAttrs`), so they say why they are off
	let { feature, compact = false, id = featureOffId(feature) }: { feature: Feature; compact?: boolean; id?: string } = $props();
	const settings = $derived(featureSettings(app.me?.features, feature));
</script>

<div {id} class={compact ? 'note fo' : 'banner fo'} role="status">
	<div>
		<b>{t('feat_off_' + feature + '_t')}</b>
		<span class="dim">{t('feat_off_' + feature + '_d')}</span>
		{#if settings.length}
			<span class="dim">{t('feat_off_settings')}</span>
			{#each settings as s, i (s)}<code class="mono">{s}</code>{i < settings.length - 1 ? ' ' : ''}{/each}
		{/if}
		<a href={FEATURE_DOCS[feature]} target="_blank" rel="noopener noreferrer">{t('feat_off_docs')} ↗</a>
	</div>
</div>

<style>
	.fo div {
		display: flex;
		flex-wrap: wrap;
		gap: 4px 6px;
		align-items: baseline;
		min-width: 0;
	}
	.fo code {
		overflow-wrap: anywhere;
	}
</style>
