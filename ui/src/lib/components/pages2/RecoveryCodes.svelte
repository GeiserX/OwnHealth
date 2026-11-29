<script lang="ts">
	// The recovery codes, shown once (first-run setup, an invite, Settings): the list, a Copy button
	// with a visible answer, and a .txt download named after the household, the person and the day.
	// When the browser refuses the clipboard, Copy selects the codes so the person can copy them by hand.
	import { tf } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { todayIso } from '#lib/logic/people';
	import { recoveryFileName, recoveryFileText } from '#lib/logic/recovery';

	let {
		codes,
		person,
		household = '',
		el = $bindable()
	}: {
		codes: string[];
		/** The person the codes sign in: the file's header names them. */
		person: string;
		/** The household, so the file tells installs apart. */
		household?: string;
		/** The list itself, so a page can move focus to it. */
		el?: HTMLElement;
	} = $props();

	let said = $state<'copied' | 'selected' | null>(null);
	let timer: ReturnType<typeof setTimeout> | undefined;
	// Counts the code sets shown: a copy that ends after new codes came says nothing about them.
	let shown = 0;
	// New codes replace the list in place (Settings): the answer about the old ones goes with them.
	$effect(() => {
		void codes;
		shown++;
		said = null;
		clearTimeout(timer);
	});

	function selectCodes() {
		const sel = window.getSelection();
		if (!el || !sel) return;
		const r = document.createRange();
		r.selectNodeContents(el);
		sel.removeAllRanges();
		sel.addRange(r);
	}
	async function copy() {
		clearTimeout(timer);
		const set = shown;
		try {
			if (!navigator.clipboard?.writeText) throw new Error('no clipboard');
			await navigator.clipboard.writeText(codes.join('\n'));
			if (set !== shown) return;
			said = 'copied';
			timer = setTimeout(() => (said = null), 4000);
		} catch {
			if (set !== shown) return;
			selectCodes();
			said = 'selected';
		}
	}
	function download() {
		const day = todayIso();
		const blob = new Blob([recoveryFileText(codes, tf('i2_rc_file_head', { name: person, day }))], { type: 'text/plain;charset=utf-8' });
		const url = URL.createObjectURL(blob);
		const a = document.createElement('a');
		a.href = url;
		a.download = recoveryFileName(household, person, day);
		document.body.append(a);
		a.click();
		a.remove();
		setTimeout(() => URL.revokeObjectURL(url), 1000);
	}
</script>

<div class="p2secret" style="columns:2" data-testid="recovery-codes" tabindex="-1" bind:this={el}>{#each codes as c (c)}<div>{c}</div>{/each}</div>
<div class="p2row rc-acts">
	<button class="btn" type="button" onclick={copy}>{t('i2_rc_copy')}</button>
	<button class="btn" type="button" onclick={download}>{t('i2_rc_download')}</button>
	<span class="dim" role="status">{said === 'copied' ? '✓ ' + t('i2_rc_copied') : said === 'selected' ? t('i2_rc_selected') : ''}</span>
</div>
<div class="note" style="color:var(--watch)">{t('i2_rc_once')}</div>

<style>
	.rc-acts {
		align-items: center;
		flex-wrap: wrap;
	}
	.rc-acts span {
		font-size: 12px;
	}
</style>
