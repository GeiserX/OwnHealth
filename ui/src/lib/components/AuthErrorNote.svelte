<script lang="ts" module>
	// Shared by every copy: the layout swaps its bare and full shells while the session loads, and the
	// code has already left the address by then.
	let code = $state<string | null>(null);
</script>

<script lang="ts">
	// A failed OIDC sign-in, link or step-up returns with ?auth_error=<code>: it is said once, in the
	// reader's language, and the code leaves the address so a reload does not say it again.
	import '#lib/components/pages2/pages2.css';
	import { page } from '$app/state';
	import { replaceState } from '$app/navigation';
	import { dict } from '#lib/i18n/dict';
	import { t } from '#lib/i18n/index.svelte';
	import { tf } from '#lib/components/pages1/util.svelte';
	import { authErrorKey, withoutAuthError } from '#lib/logic/auth_error';

	$effect(() => {
		const c = page.url.searchParams.get('auth_error');
		if (!c) return;
		code = c;
		replaceState(withoutAuthError(page.url), page.state);
	});
</script>

{#if code}
	<div class="p2err" role="alert" style="display:flex;gap:8px;align-items:center;justify-content:space-between;margin:8px 0">
		<span>{tf(authErrorKey(code, (k) => k in dict.en), { code })}</span>
		<button class="btn sm" type="button" onclick={() => (code = null)}>{t('fm_inv_close')}</button>
	</div>
{/if}
