<script lang="ts">
	import { generatedFiles } from '#lib/logic/generated_files';
	// Mockup screen #doctor-summary: the printed doctor summary. The options sit on the left (specialty,
	// language of the sheet, sensitive findings for this print); the server renders the PDF, shown on
	// the right with a download. Printing needs a fresh step-up, so the PDF is made on request only.
	// The IPS (FHIR) button downloads the same summary as an International Patient Summary file, in the
	// sheet's language; the `ips` specialty prints its twin.
	import '#lib/components/pages2/pages2.css';
	import { ApiError, exportIps, printSummary, SUMMARY_SPECIALTIES, type SummarySpecialty } from '#lib/api';
	import IceCard from './IceCard.svelte';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { LANGS, type Lang } from '#lib/i18n/langs';
	import { currentProfile } from '#lib/state/app.svelte';

	const prof = $derived(currentProfile());
	let specialty = $state<SummarySpecialty>('gp');
	let lang = $state<Lang>(i18n.lang);
	let sensitive = $state(false);
	let busy = $state(false);
	let error = $state<unknown>(null);
	let pdf = $state<{ url: string; filename: string } | null>(null);
	let ipsBusy = $state(false);
	let ipsNote = $state<'done' | 'failed' | null>(null);
	const specName = (s: SummarySpecialty) => (s === 'ips' ? t('ips_spec') : t('sum_spec_' + s));

	const canGenome = $derived(!!prof?.scopes.includes('read:genome'));
	const sensitiveWhy = $derived(prof?.is_minor ? t('sum_sens_minor') : prof && !prof.genome_sensitive_ui ? t('sum_sens_off') : null);
	const partial = $derived(!!prof && !['read:labs', 'read:records', 'read:genome'].every((s) => (prof.scopes as string[]).includes(s)));
	const sheet = generatedFiles();
	const exportFile = generatedFiles();
	const access = $derived(JSON.stringify(prof));
	function invalidate() {
		sheet.clear();
		pdf = null;
		error = null;
		busy = false;
	}
	$effect(() => {
		void prof?.slug;
		void access;
		void specialty;
		void lang;
		sensitive = false;
		ipsNote = null;
		ipsBusy = false;
		invalidate();
		return () => { sheet.clear(); exportFile.clear(); };
	});

	async function show() {
		const slug = prof?.slug;
		if (!slug || busy) return;
		busy = true;
		error = null;
		pdf = null;
		const made = sheet.begin();
		try {
			// the options as they were when asked: a retry after the step-up sends these, not later ones
			const body = { lang, specialty, include_sensitive: sensitive && canGenome && !sensitiveWhy };
			sensitive = false;
			const { blob, filename } = await withStepUp(() => printSummary(slug, body));
			if (!made.current()) return;
			pdf = { url: made.pdf(blob), filename };
		} catch (e) {
			if (!made.current()) return;
			if (!(e instanceof ApiError && e.code === 'step_up_required')) error = e;
		} finally {
			if (made.current()) busy = false;
		}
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
		const made = exportFile.begin();
		const language = lang;
		ipsNote = null;
		try {
			const { blob, filename } = await withStepUp(() => exportIps(slug, language));
			if (!made.current()) return;
			const url = made.keep(URL.createObjectURL(new Blob([blob], { type: 'application/fhir+json' })));
			save(url, filename);
			setTimeout(() => { if (made.current()) exportFile.clear(); }, 1000);
			ipsNote = 'done';
		} catch (e) {
			if (made.current() && !(e instanceof ApiError && e.code === 'step_up_required')) ipsNote = 'failed';
		} finally {
			if (made.current()) ipsBusy = false;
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
				<label class="opt"><input type="checkbox" bind:checked={sensitive} onchange={invalidate} disabled={!!sensitiveWhy} aria-describedby="sum-sens-d" />{t('sum_sens')}</label>
				<div class="dim hint" id="sum-sens-d">{sensitiveWhy ?? t('sum_sens_d')}</div>
			</fieldset>
		{/if}
		{#if partial}<div class="dim hint">🔒 {t('sum_scopes')}</div>{/if}
		<div class="acts">
			<button class="btn pri" onclick={show} disabled={!prof || busy} aria-busy={busy}>{busy ? t('sum_making') : t('sum_show')}</button>
			{#if pdf}
				<button class="btn" onclick={download}>{t('sum_download')}</button>
				<a class="btn" href={pdf.url} target="_blank" rel="noopener">{t('sum_open')}</a>
			{/if}
		</div>
		<div class="ips">
			<button class="btn" onclick={ips} disabled={!prof || ipsBusy} aria-busy={ipsBusy} aria-describedby="ips-d">{ipsBusy ? t('ips_making') : t('ips_fhir')}</button>
			<div class="dim hint" id="ips-d">{t('ips_fhir_d')}</div>
			<div class="hint" class:bad={ipsNote === 'failed'} role="status">{ipsNote === 'done' ? t('ips_done') : ipsNote === 'failed' ? t('ips_failed') : ''}</div>
		</div>
	</section>

	<section class="card sheet" aria-label={t('sum_frame')} aria-busy={busy}>
		{#if error}
			<NotReady {error} onretry={show} />
		{:else if pdf}
			<iframe src={pdf.url} title={t('sum_frame')}></iframe>
			<!-- phone browsers often show no PDF inside a page: there the sheet opens or downloads -->
			<div class="empty ready">{t('sum_ready')}</div>
		{:else}
			<div class="empty">{busy ? t('sum_making') : t('sum_empty')}</div>
		{/if}
	</section>
</div>

{#if prof?.role === 'owner' && !prof.break_glass}
	{#key access}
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
