<script lang="ts" module>
	// Shared by every copy: the layout swaps its bare and full shells while the session loads, and the
	// code has already left the address by then.
	let code = $state<string | null>(null);
	let done = $state(false);
</script>

<script lang="ts">
	// A failed OIDC sign-in, link or step-up returns with ?auth_error=<code>, and a finished step-up
	// with ?step_up=done: each is said once, in the reader's language, and leaves the address so a
	// reload does not say it again. Any link can carry ?step_up=done, so "done" is said only when the
	// session confirms a fresh step-up.
	import '#lib/components/pages2/pages2.css';
	import { page } from '$app/state';
	import { replaceState } from '$app/navigation';
	import { dict } from '#lib/i18n/dict';
	import { t } from '#lib/i18n/index.svelte';
	import { tf } from '#lib/components/pages1/util.svelte';
	import { getAuthState } from '#lib/api/manage';
	import { authErrorKey, stepUpConfirmed, withoutAuthError } from '#lib/logic/auth_error';

	$effect(() => {
		const c = page.url.searchParams.get('auth_error');
		const stepped = page.url.searchParams.get('step_up') === 'done';
		if (!c && !stepped) return;
		code = c;
		done = false;
		replaceState(withoutAuthError(page.url), page.state);
		if (stepped && !c) getAuthState().then((s) => (done = stepUpConfirmed(true, s)), () => {});
	});
</script>

{#if code}
	<div class="p2err" role="alert" style="display:flex;gap:8px;align-items:center;justify-content:space-between;margin:8px 0">
		<span>{tf(authErrorKey(code, (k) => k in dict.en), { code })}</span>
		<button class="btn sm" type="button" onclick={() => (code = null)}>{t('fm_inv_close')}</button>
	</div>
{:else if done}
	<div class="note" role="status" style="display:flex;gap:8px;align-items:center;justify-content:space-between;margin:8px 0">
		<span>{t('stepup_done')}</span>
		<button class="btn sm" type="button" onclick={() => (done = false)}>{t('fm_inv_close')}</button>
	</div>
{/if}
