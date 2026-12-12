<script lang="ts">
	import type { Household, Role, Scope } from '#lib/api/types';
	import type { putGrant } from '#lib/api';
	import { scopeText } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { activeGrant, grantExpiry, localExpiry, roleCategories } from '#lib/logic/grants';

	type Grant = Household['grants'][number];
	let { household, grant, user, profile, label, busy, now, save }: {
		household: Household; grant?: Grant; user: string; profile: string; label: string;
		busy: boolean; now: number; save: (body: Parameters<typeof putGrant>[0]) => void;
	} = $props();
	let editing = $state(false);
	let role = $state<Role>('viewer');
	let categories = $state<Scope[]>([]);
	let until = $state('');
	let renew = $state(false);
	const expired = $derived(!!grant && !activeGrant(grant, now));
	const previous = $derived(expired ? [] : grant?.categories ?? []);
	const added = $derived(categories.filter(c => !previous.includes(c)));
	const removed = $derived(previous.filter(c => !categories.includes(c)));
	const expiry = $derived(grantExpiry(grant?.expires_at ?? null, until));
	const invalid = $derived((!!until && !expiry) || (!!expiry && Date.parse(expiry) <= now));
	function begin() {
		role = grant?.role ?? 'viewer';
		categories = [...(grant?.categories ?? household.role_defaults.viewer)];
		until = localExpiry(grant?.expires_at ?? null);
		renew = false;
		editing = true;
	}
	function changeRole(next: Role) {
		role = next;
		if (next !== 'owner') {
			const defaults = household.role_defaults[next];
			categories = grant ? roleCategories(categories, defaults) : [...defaults];
		}
	}
	function submit() {
		if (busy || invalid || (expired && !renew) || !user || !profile) return;
		save({user_id:user, profile, role, categories:[...categories], expires_at:expiry});
	}
</script>

{#if !editing}
	<button class="btn sm" disabled={busy} onclick={begin} aria-label="{expired ? t('grant_renew') : grant ? t('i2_edit') : t('st_grant_add')} · {label}">
		{expired ? t('grant_renew') : grant ? t('i2_edit') : t('st_grant_add')}
	</button>
{:else}
	<fieldset disabled={busy}>
		<legend>{label}</legend>
		<label>{t('i2_role')}
			<select class="p2in" value={role} onchange={e => changeRole(e.currentTarget.value as Role)}>
				{#each ['viewer','caregiver','guardian'] as r (r)}<option value={r}>{t('r_' + r)}</option>{/each}
			</select>
		</label>
		{#each household.allowed_locks as scope (scope)}
			<label><input type="checkbox" value={scope} bind:group={categories} /> {scopeText(scope)}</label>
		{/each}
		<label>{t('i2_t_exp')} ({t('i2_never')} ∅)
			<input type="datetime-local" class="p2in" bind:value={until} />
		</label>
		{#if invalid}<div role="alert">{t('grant_future')}</div>{/if}
		{#if expired}<label><input type="checkbox" bind:checked={renew} /> {t('grant_renew')}</label>{/if}
		<div role="status">
			<div>+ {added.map(scopeText).join(', ') || '—'}</div>
			<div>− {removed.map(scopeText).join(', ') || '—'}</div>
		</div>
		<button class="btn sm pri" disabled={invalid || (expired && !renew)} onclick={submit}>{t('pid_save')}</button>
		<button class="btn sm" onclick={() => editing = false}>{t('i2_cancel')}</button>
	</fieldset>
{/if}

<style>
	fieldset { display: grid; gap: 6px; min-width: 0; border: 1px solid var(--control-border); white-space: normal; }
	label { display: block; }
	input, select { max-width: 100%; }
</style>
