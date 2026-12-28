<script lang="ts">
	// Mockup screen #doctor-summary: the printed doctor summary. The options sit on the left (specialty,
	// language of the sheet, sensitive findings for this print); the server renders the PDF, shown on
	// the right with a download. Printing needs a fresh step-up, so the PDF is made on request only.
	// The IPS (FHIR) button downloads the same summary as an International Patient Summary file, in the
	// sheet's language; the `ips` specialty prints its twin.
	// The page holds one PDF, in memory only. When it gets the focus back it asks whether a value on that
	// PDF was corrected since, and says so beside it.
	import { onMount, tick } from 'svelte';
	import '#lib/components/pages2/pages2.css';
	import { ApiError, checkSummary, exportIps, printSummary, SUMMARY_SPECIALTIES, type SummarySpecialty } from '#lib/api';
	import IceCard from './IceCard.svelte';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { passkeyClosed } from '#lib/components/pages2/webauthn';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { LANGS, type Lang } from '#lib/i18n/langs';
	import { summaryCheck } from '#lib/logic/summary_check';
	import { currentProfile } from '#lib/state/app.svelte';

	const prof = $derived(currentProfile());
	let specialty = $state<SummarySpecialty>('gp');
	let lang = $state<Lang>(i18n.lang);
	let sensitive = $state(false);
	let busy = $state(false);
	let error = $state<unknown>(null);
	let pdf = $state<{ url: string; filename: string; key: string } | null>(null);
	let ipsBusy = $state(false);
	let ipsNote = $state<'done' | 'failed' | null>(null);
	const specName = (s: SummarySpecialty) => (s === 'ips' ? t('ips_spec') : t('sum_spec_' + s));

	const canGenome = $derived(!!prof?.scopes.includes('read:genome'));
	const sensitiveWhy = $derived(prof?.is_minor ? t('sum_sens_minor') : prof && !prof.genome_sensitive_ui ? t('sum_sens_off') : null);
	const partial = $derived(!!prof && !['read:labs', 'read:records', 'read:genome'].every((s) => (prof.scopes as string[]).includes(s)));
	// What the shown PDF was made from; a change of profile or option makes it out of date.
	const key = $derived(`${prof?.slug}|${specialty}|${lang}|${sensitive && !sensitiveWhy}`);
	const outdated = $derived(!!pdf && pdf.key !== key);

	// A value on the shown PDF was corrected or withdrawn after it was made.
	let stale = $state(false);
	let showBtn = $state<HTMLButtonElement | null>(null);
	const check = summaryCheck<{ slug: string; print: string }>({
		ask: async ({ slug, print }) => {
			try {
				return (await checkSummary(slug, print)).may_be_outdated;
			} catch (e) {
				// the person may no longer read this profile: say nothing about its records
				if (e instanceof ApiError && (e.status === 403 || e.status === 404)) return false;
				throw e;
			}
		},
		show: (old) => (stale = old)
	});
	onMount(() => {
		// the PDF leaves with the page, so a correction comes from another tab or another person
		const back = () => {
			if (document.visibilityState === 'visible') check.wake();
		};
		window.addEventListener('focus', back);
		document.addEventListener('visibilitychange', back);
		return () => {
			window.removeEventListener('focus', back);
			document.removeEventListener('visibilitychange', back);
		};
	});

	function drop() {
		if (pdf) URL.revokeObjectURL(pdf.url);
		pdf = null;
		check.drop();
		stale = false;
	}
	// Another profile: its sheet is another person's, so the old one goes, and the sensitive tick
	// was a choice for that person's print, so it is cleared too.
	$effect(() => {
		void prof?.slug;
		sensitive = false;
		ipsNote = null;
		return drop;
	});

	async function show() {
		const slug = prof?.slug;
		if (!slug || busy) return;
		busy = true;
		error = null;
		const made = key;
		try {
			// the options as they were when asked: a retry after the step-up sends these, not later ones
			const body = { lang, specialty, include_sensitive: sensitive && !sensitiveWhy };
			const { blob, filename, print } = await withStepUp(() => printSummary(slug, body));
			// the profile changed while it was made: this sheet is another person's
			if (prof?.slug !== slug) return;
			drop();
			pdf = { url: URL.createObjectURL(new Blob([blob], { type: 'application/pdf' })), filename, key: made };
			if (print) check.hold({ slug, print });
		} catch (e) {
			// a cancelled "confirm it is you" is not a failure: the page stays as it was
			if (!((e instanceof ApiError && e.code === 'step_up_required') || passkeyClosed(e))) error = e;
		} finally {
			busy = false;
		}
	}

	/** From the notice, which leaves with the old PDF: the focus goes on to the button that stays. */
	async function remake() {
		await show();
		await tick();
		if (!stale && (!document.activeElement || document.activeElement === document.body)) showBtn?.focus();
	}

	function save(url: string, filename: string) {
		const a = document.createElement('a');
		a.href = url;
		a.download = filename;
		document.body.appendChild(a);
		a.click();
		a.remove();
	}

	function download() {
		if (pdf) save(pdf.url, pdf.filename);
	}

	async function ips() {
		const slug = prof?.slug;
		if (!slug || ipsBusy) return;
		ipsBusy = true;
		ipsNote = null;
		try {
			const { blob, filename } = await withStepUp(() => exportIps(slug, lang));
			if (prof?.slug !== slug) return;
			const url = URL.createObjectURL(new Blob([blob], { type: 'application/fhir+json' }));
			save(url, filename);
			setTimeout(() => URL.revokeObjectURL(url), 1000);
			ipsNote = 'done';
		} catch (e) {
			if (!((e instanceof ApiError && e.code === 'step_up_required') || passkeyClosed(e))) ipsNote = 'failed';
		} finally {
			ipsBusy = false;
		}
	}
</script>

<div class="ph">
	<div>
		<h1>{t('sum_nav')}{prof ? ' · ' + prof.display_name : ''}</h1>
		<div class="sub">{t('sum_sub')}</div>
	</div>
</div>

<div class="sumgrid">
	<section class="card" aria-labelledby="sum-opts">
		<h3 id="sum-opts">{t('sum_opts')}</h3>
		<fieldset>
			<legend>{t('sum_spec')}</legend>
			{#each SUMMARY_SPECIALTIES as s (s)}
				<label class="opt"><input type="radio" name="specialty" value={s} bind:group={specialty} />{specName(s)}</label>
			{/each}
			<div class="dim hint">{t('sum_spec_d')}</div>
		</fieldset>
		<fieldset>
			<legend>{t('sum_lang')}</legend>
			{#each LANGS as l (l.code)}
				<label class="opt"><input type="radio" name="lang" value={l.code} bind:group={lang} />{l.name}</label>
			{/each}
		</fieldset>
		{#if canGenome}
			<fieldset>
				<label class="opt"><input type="checkbox" bind:checked={sensitive} disabled={!!sensitiveWhy} aria-describedby="sum-sens-d" />{t('sum_sens')}</label>
				<div class="dim hint" id="sum-sens-d">{sensitiveWhy ?? t('sum_sens_d')}</div>
			</fieldset>
		{/if}
		{#if partial}<div class="dim hint">🔒 {t('sum_scopes')}</div>{/if}
		<div class="acts">
			<button class="btn pri" bind:this={showBtn} onclick={show} disabled={!prof || busy} aria-busy={busy}>{busy ? t('sum_making') : t('sum_show')}</button>
			{#if pdf}
				<button class="btn" onclick={download} disabled={outdated}>{t('sum_download')}</button>
				<!-- out of date: no href and out of the tab order, so neither a click nor Enter opens the old sheet -->
				<a class="btn" href={outdated ? undefined : pdf.url} target="_blank" rel="noopener" aria-disabled={outdated} tabindex={outdated ? -1 : undefined}>{t('sum_open')}</a>
			{/if}
		</div>
		<div class="ips">
			<button class="btn" onclick={ips} disabled={!prof || ipsBusy} aria-busy={ipsBusy} aria-describedby="ips-d">{ipsBusy ? t('ips_making') : t('ips_fhir')}</button>
			<div class="dim hint" id="ips-d">{t('ips_fhir_d')}</div>
			<div class="hint" class:bad={ipsNote === 'failed'} role="status">{ipsNote === 'done' ? t('ips_done') : ipsNote === 'failed' ? t('ips_failed') : ''}</div>
		</div>
	</section>

	<section class="card sheet" aria-label={t('sum_frame')} aria-busy={busy}>
		<!-- in the page before its text, so a screen reader says the notice once -->
		<div role="status">{#if stale}<div class="banner">{t('sum_stale')}</div>{/if}</div>
		{#if stale}<button class="btn remake" onclick={remake} disabled={busy}>{t('sum_remake')}</button>{/if}
		{#if error}
			<NotReady {error} onretry={show} />
		{:else if pdf}
			{#if outdated}<div class="banner">{t('sum_changed')}</div>{/if}
			<iframe src={pdf.url} title={t('sum_frame')}></iframe>
			<!-- phone browsers often show no PDF inside a page: there the sheet opens or downloads -->
			<div class="empty ready">{t('sum_ready')}</div>
		{:else}
			<div class="empty">{busy ? t('sum_making') : t('sum_empty')}</div>
		{/if}
	</section>
</div>

{#if prof?.role === 'owner' && !prof.break_glass}
	{#key prof.slug}
		<IceCard slug={prof.slug} />
	{/key}
{/if}


<style>
	.sumgrid {
		display: grid;
		grid-template-columns: minmax(240px, 300px) 1fr;
		gap: 14px;
		align-items: start;
	}
	fieldset {
		border: 0;
		margin: 0 0 12px;
		padding: 0;
	}
	legend {
		font-size: 12px;
		color: var(--muted);
		margin-bottom: 4px;
	}
	.opt {
		display: flex;
		gap: 8px;
		align-items: center;
		padding: 3px 0;
		font-size: 13px;
	}
	.opt input {
		accent-color: var(--accent);
	}
	.hint {
		font-size: 11.5px;
		margin-top: 4px;
	}
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: 8px;
		margin-top: 6px;
	}
	.ips {
		border-top: 1px solid var(--line);
		margin-top: 12px;
		padding-top: 10px;
	}
	.bad {
		color: var(--out);
	}
	.acts a[aria-disabled='true'] {
		pointer-events: none;
		opacity: 0.5;
	}
	.sheet {
		min-height: 420px;
	}
	.sheet iframe {
		display: block;
		width: 100%;
		height: calc(100vh - 190px);
		min-height: 520px;
		border: 0;
		border-radius: 6px;
		background: #f4f2ee;
	}
	.banner {
		margin-bottom: 8px;
	}
	.remake {
		margin-bottom: 10px;
	}
	.ready {
		display: none;
	}
	@media (max-width: 860px) {
		.sumgrid {
			grid-template-columns: 1fr;
		}
		.sheet {
			min-height: 0;
		}
		.sheet iframe {
			display: none;
		}
		.ready {
			display: block;
		}
	}
</style>
