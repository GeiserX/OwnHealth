<script lang="ts">
	// Questions for a visit: the person ticks questions from the preparation text of their appointments
	// and from their visit preparation notes, sees the sheet and prints it. ?appointment= lists the questions of one appointment (linked from Care plans).
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { t } from '#lib/i18n/index.svelte';
	import { currentProfile } from '#lib/state/app.svelte';
	import VisitQuestions from './VisitQuestions.svelte';

	const profile = $derived(currentProfile());
	const appointment = $derived(page.url.searchParams.get('appointment'));

	// ?appointment= names an appointment of the profile it was opened from; another profile starts
	// with all its questions.
	let filterProfile: string | null = null;
	$effect(() => {
		const slug = profile?.slug;
		if (!slug) return;
		if (appointment && filterProfile !== null && slug !== filterProfile) {
			void goto('/care-plans/questions', { replace: true, reset: false });
		}
		filterProfile = slug;
	});
</script>

<div class="ph">
	<div>
		<h1>{t('vq_title')}{profile ? ' · ' + profile.display_name : ''}</h1>
		<div class="sub">{t('vq_lead')}</div>
	</div>
	<a class="btn sm" href="/care-plans">{t('cp_nav')}</a>
</div>

{#if !profile}
	<div class="card"><div class="empty">{t('h1_noprofile')} <a href="/family">{t('h1_noprofile_link')}</a></div></div>
{:else if !profile.scopes.includes('read:records')}
	<div class="card"><p class="muted">{t('err_insufficient_scope')}</p></div>
{:else if !profile.own_scopes.includes('read:records')}
	<div class="card"><p class="muted">{t('vq_emergency')}</p></div>
{:else}
	<!-- the ticks, the preview and the PDF belong to one person and one list: they go with it -->
	{#key profile.slug + '|' + (appointment ?? '')}
		<VisitQuestions slug={profile.slug} {appointment} />
	{/key}
{/if}
