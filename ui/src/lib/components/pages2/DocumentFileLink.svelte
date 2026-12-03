<script lang="ts">
	import { onDestroy } from 'svelte';
	import { ApiError, documentFileUrl, getDocument, requestDocumentFile } from '#lib/api';
	import type { ProfileSummary } from '#lib/api/types';
	import { errText } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { isGenomeDocument } from '#lib/logic/documents';
	import { withStepUp } from './stepup.svelte';

	let { id, label, docType, profile, filename: name, class: className, title }: {
		id: string;
		label: string;
		docType?: string | null;
		profile: ProfileSummary | null;
		filename?: string;
		class?: string;
		title?: string;
	} = $props();
	let checked = $state<{ id: string; type: string | null }>();
	const effectiveType = $derived(docType === undefined && checked?.id === id ? checked.type : docType);
	const genome = $derived(isGenomeDocument(effectiveType));
	const unavailable = $derived.by(() => {
		if (!genome || !profile) return null;
		if (profile.is_minor) return t('genome_document_minor');
		if (!profile.genome_sensitive_ui) return t('genome_document_consent');
		const scopes = ['read:genome', 'read:genome_raw', 'read:sensitive'] as const;
		return scopes.every((scope) => profile.scopes.includes(scope)) ? null : t('genome_document_scope');
	});
	let busy = $state(false);
	let error = $state<string | null>(null);
	let dialog = $state<HTMLDialogElement>();
	let opened = $state<{ url: string; filename: string; preview: 'frame' | 'image' | null } | null>(null);
	let destroyed = false;

	function release() {
		if (opened) URL.revokeObjectURL(opened.url);
		opened = null;
	}

	$effect(() => {
		if (dialog && !dialog.open) dialog.showModal();
	});
	$effect(() => {
		void id;
		void profile?.id;
		return release;
	});
	onDestroy(() => {
		destroyed = true;
		release();
	});

	async function open() {
		if (busy || unavailable) return;
		const profileId = profile?.id;
		const documentId = id;
		const current = () => !destroyed && profile?.id === profileId && id === documentId;
		busy = true;
		error = null;
		try {
			let fallbackName = name ?? label;
			if (effectiveType === undefined) {
				const metadata = await getDocument(documentId);
				if (!current()) return;
				checked = { id: documentId, type: metadata.doc_type };
				fallbackName = metadata.filename?.text ?? fallbackName;
				if (unavailable) return;
			}
			const { blob, filename } = await withStepUp(() => requestDocumentFile(documentId, fallbackName));
			if (!current()) return;
			// The server's sandbox header does not follow a Blob URL. Use an img for raster scans
			// and frame only PDFs and inert text.
			const type = blob.type.split(';')[0];
			const scan = !genome && ['image/jpeg', 'image/png', 'image/webp', 'image/gif'].includes(type);
			const previewType = scan || type === 'application/pdf' ? type
				: type === 'application/json' || type === 'text/plain' ? 'text/plain;charset=utf-8' : null;
			const url = URL.createObjectURL(blob.slice(0, blob.size, previewType ?? 'application/octet-stream'));
			opened = { url, filename, preview: scan ? 'image' : previewType ? 'frame' : null };
		} catch (e) {
			if (current() && !(e instanceof ApiError && e.code === 'step_up_required')) error = errText(e);
		} finally {
			busy = false;
		}
	}
</script>

{#if unavailable}
	<span class={className} {title}>{label}</span>
	<small class="dim unavailable">{unavailable}</small>
{:else if genome || effectiveType === undefined}
	<button type="button" class={className} class:file-link={!className || className.includes('fname')} {title} disabled={busy} onclick={open}>{label}</button>
{:else}
	<a class={className} href={documentFileUrl(id)} {title} target="_blank" rel="noopener">{label}</a>
{/if}
{#if error}<span class="p2err" role="alert">{error}</span>{/if}

{#if opened}
	<dialog class="document-view card" bind:this={dialog} aria-label={opened.filename} onclose={release}>
		<header>
			<strong>{opened.filename}</strong>
			<a class="btn sm" href={opened.url} download={opened.filename}>{t('genome_document_download')}</a>
			<button class="btn sm" type="button" onclick={() => dialog?.close()}>{t('h1_close')}</button>
		</header>
		{#if opened.preview === 'image'}
			<img alt={opened.filename} src={opened.url} />
		{:else if opened.preview === 'frame'}
			<iframe title={opened.filename} src={opened.url}></iframe>
		{/if}
	</dialog>
{/if}

<style>
	.file-link {
		background: none;
		border: 0;
		color: var(--accent);
		padding: 0;
		font: inherit;
		text-align: left;
		text-decoration: underline;
		overflow-wrap: anywhere;
		cursor: pointer;
	}
	.unavailable { display: block; }
	.document-view { width: min(960px, 92vw); color: var(--text); }
	.document-view::backdrop { background: rgb(0 0 0 / 55%); }
	header { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; margin-bottom: 8px; }
	header strong { flex: 1; overflow-wrap: anywhere; }
	img { display: block; max-width: 100%; max-height: 70vh; margin: 0 auto; }
	iframe { display: block; width: 100%; height: 70vh; border: 0; color-scheme: dark; }
</style>
