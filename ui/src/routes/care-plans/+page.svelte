<script lang="ts">
	import { t } from '#lib/i18n/index.svelte';
	import { app, currentProfile } from '#lib/state/app.svelte';
	import CarePlanCard from './CarePlanCard.svelte';
	import DirectivesCard from './DirectivesCard.svelte';

	const profile = $derived(currentProfile());
	const canWrite = $derived(profile?.role !== 'viewer' && app.me?.auth.kind !== 'token');
</script>

<div class="ph">
	<div>
		<h1>{t('cp_nav')}</h1>
		{#if profile}<div class="sub">{profile.display_name}</div>{/if}
	</div>
	{#if profile}<a class="btn sm" href="/care-plans/questions">{t('vq_title')}</a>{/if}
	{#if profile && canWrite}<a class="btn sm" href="/import-review">{t('nav_imp')}</a>{/if}
</div>

{#if profile}
	{#key profile.slug}
		<div class="care-plans">
			<CarePlanCard {profile} {canWrite} kind="appointment" />
			<CarePlanCard {profile} {canWrite} kind="supplement_plan" />
			<DirectivesCard {profile} {canWrite} />
		</div>
	{/key}
{/if}

<style>
	.care-plans {
		display: grid;
		grid-template-columns: repeat(2, minmax(0, 1fr));
		gap: 12px;
		align-items: start;
	}
	@media (max-width: 1100px) {
		.care-plans {
			grid-template-columns: 1fr;
		}
	}
</style>
