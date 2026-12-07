<script lang="ts">
	// Status is never colour alone: the dot always comes with its word.
	import { t } from '#lib/i18n/index.svelte';
	import type { Status } from '#lib/api/types';
	import { statusLabelKey } from '#lib/logic/health';

	let { status, label, hasData = false }: { status: Status | 'info'; label?: string; hasData?: boolean } = $props();
</script>

<span class="pill p-{status}"><i aria-hidden="true"></i>{label ?? t(statusLabelKey(status, hasData))}</span>
