<script lang="ts">
	import { t } from '#lib/i18n/index.svelte';
	import { app, currentProfile } from '#lib/state/app.svelte';
	import { KINDS } from './kinds';
	import LogCard from './LogCard.svelte';

	const profile = $derived(currentProfile());
	const canWrite = $derived(profile?.role !== 'viewer' && app.me?.auth.kind !== 'token');
</script>

<div class="ph">
	<div>
		<h1>{t('hl_nav')}</h1>
		{#if profile}<div class="sub">{profile.display_name}</div>{/if}
	</div>
</div>
<p class="muted intro">{t('hl_intro')}</p>

{#if profile}
	{#key profile.slug}
		<div class="health-log">
			{#each KINDS as spec (spec.kind)}
				<LogCard {profile} {spec} {canWrite} />
			{/each}
		</div>
	{/key}
{/if}

<style>
	.intro {
		margin: 0 0 12px;
		font-size: 13px;
	}
	.health-log {
		display: grid;
		grid-template-columns: repeat(2, minmax(0, 1fr));
		gap: 12px;
		align-items: start;
	}
	@media (max-width: 1100px) {
		.health-log {
			grid-template-columns: 1fr;
		}
	}
</style>
