<script lang="ts">
	import { t } from '#lib/i18n/index.svelte';
	import { personLabel } from '#lib/logic/people';
	let { people, selection, value = $bindable(''), by = 'slug' }: {
		people: {id:string;slug:string;display_name:string}[]; selection: string[]; value: string; by?: 'slug' | 'id';
	} = $props();
</script>
{#if selection.length}
	<label>{t('agent_default')}
		<select class="p2in" required value={selection.length === 1 ? selection[0] : value} disabled={selection.length === 1} onchange={e => value = e.currentTarget.value}>
			<option value="">{t('profile')}…</option>
			{#each people.filter(p => selection.includes(p[by])) as p (p.id)}
				<option value={p[by]}>{personLabel(p, people)}</option>
			{/each}
		</select>
	</label>
{/if}
