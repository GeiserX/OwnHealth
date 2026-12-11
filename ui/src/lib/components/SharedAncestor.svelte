<script lang="ts">
	// A shared relative in full, under the family drawer (data-gap design 7): who may edit it, the
	// profiles that show it, each fact with where its value comes from, the values files disagree on and
	// the claims that support or dispute it, its files and its change history. An editor links it to
	// another profile, lets a linked person edit (the creator only), attaches files, and adds or
	// withdraws claims. "Use this value" puts a file's value in the form above, which saves it with the
	// revision guard. Logic in #lib/logic/sharedAncestor.
	import {
		addClaim,
		ancestorFileUrl,
		getSharedAncestor,
		getSharedHistory,
		linkDescendant,
		setEditor,
		uploadAncestorFile,
		withdrawClaim,
		type Assertion,
		type FamilyCatalog,
		type FieldValue,
		type SharedAncestor,
		type SharedField,
		type SharedHistoryEntry
	} from '#lib/api/family';
	import type { Uuid } from '#lib/api/types';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { Loader, cap, errRaw, errText, tf } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { assertionChoices, claimText, fieldLabel, linkEditor, sourceText, standing, valueText } from '#lib/logic/sharedAncestor';

	let {
		profile,
		member,
		catalog,
		revision,
		onusevalue,
		onchanged
	}: {
		profile: string;
		member: Uuid;
		catalog: FamilyCatalog;
		/** The revision the family list shows: a change there reloads this view. */
		revision: Uuid | null;
		/** Put a file's value in the form above. */
		onusevalue: (field: string, value: FieldValue) => void;
		/** Something here changed the relative (a file): the family list reloads. */
		onchanged: () => void;
	} = $props();

	const word = (k: string, v?: Record<string, string | number>) => (v ? tf(k, v) : t(k));
	const locale = $derived(intlLocale(i18n.lang));
	const view = new Loader<SharedAncestor>();
	let older = $state<SharedHistoryEntry[]>([]);
	let next = $state<number | null>(null);
	function load() {
		const p = profile;
		const id = member;
		void revision;
		older = [];
		next = null;
		view.run(() => getSharedAncestor(p, id), `${p}/${id}`);
	}
	$effect(load);
	$effect(() => {
		next = view.data?.history.next ?? null;
	});
	const d = $derived(view.data);
	const history = $derived([...(d?.history.items ?? []), ...older]);

	let busy = $state(false);
	let error = $state<{ where: string; text: string; raw: string } | null>(null);
	/** Run one action; `reload` reads the relative again after it (a page of older history only adds to the list). */
	async function act(where: string, fn: () => Promise<unknown>, changed = false, reload = true) {
		busy = true;
		error = null;
		try {
			await fn();
			if (reload) load();
			if (changed) onchanged();
			return true;
		} catch (e) {
			error = { where, text: errText(e), raw: errRaw(e) };
			return false;
		} finally {
			busy = false;
		}
	}

	// ---- linking another profile ----
	let link = $state({ profile: '', relationship: '', editor: false });
	const rels = $derived(catalog.relationships);
	const lang = $derived(i18n.lang);
	async function doLink() {
		const l = link;
		if (!l.profile || !l.relationship) return;
		// only the creator grants editing; anyone else's link leaves the login's right as it is
		const editor = linkEditor(!!d?.creator, l.editor);
		if (await act('link', () => linkDescendant(profile, member, l.profile, l.relationship, editor))) link = { profile: '', relationship: '', editor: false };
	}

	// ---- claims ----
	let claimFor = $state<string | null>(null);
	let claim = $state<{ assertion: Assertion; document_id: string; note: string }>({ assertion: 'reported', document_id: '', note: '' });
	function openClaim(field: string) {
		claimFor = claimFor === field ? null : field;
		claim = { assertion: d?.documents.length ? 'documented' : 'reported', document_id: d?.documents[0]?.id ?? '', note: '' };
		error = null;
	}
	async function saveClaim(field: string) {
		const c = claim;
		const body = { field, assertion: c.assertion, document_id: c.assertion === 'documented' || c.document_id ? c.document_id || null : null, note: c.note.trim() || null };
		if (await act('claim:' + field, () => addClaim(profile, member, body))) claimFor = null;
	}

	// ---- files ----
	let fileInput = $state<HTMLInputElement | null>(null);
	let sensitiveFile = $state(false);
	async function upload() {
		const f = fileInput?.files?.[0];
		if (!f) return;
		if (await act('file', () => uploadAncestorFile(profile, member, f, sensitiveFile), true)) {
			if (fileInput) fileInput.value = '';
			sensitiveFile = false;
		}
	}

	async function more() {
		const before = next;
		if (before == null) return;
		await act(
			'history',
			async () => {
				const page = await getSharedHistory(profile, member, before);
				older = [...older, ...page.items];
				next = page.next;
			},
			false,
			false
		);
	}

	const relWord = (code: string) => {
		const r = rels.find((x) => x.code === code);
		return r ? r[lang] : code;
	};
	const when = (at: string) => new Intl.DateTimeFormat(locale, { dateStyle: 'medium' }).format(new Date(at));
	const fieldName = (f: string) => fieldLabel(f, word);
	const opText = (op: SharedHistoryEntry['ops'][number]) =>
		op.op === 'set'
			? tf('sa_op_set', { field: fieldName(op.field), value: op.field === 'sensitivity' ? t('sa_op_sensitive') : valueText(op.field, op.value, word, locale) })
			: tf(`sa_op_${op.op}`, { field: fieldName(op.field) });
	const standWord = (f: SharedField) => {
		const s = standing(f);
		return s ? t(`sa_stand_${s}`) : '';
	};
</script>

<section class="sa" aria-labelledby="sa-h-{member}" aria-busy={view.loading}>
	<h4 id="sa-h-{member}">{t('sa_title')}</h4>
	<p class="note">{t('sa_title_d')}</p>
	{#if view.error && !d}
		<div class="note">{t('sa_failed')}</div>
		<NotReady error={view.error} onretry={load} />
	{:else if !d}
		<div class="empty">{t('loading')}</div>
	{:else}
		{#if d.sensitive}<p class="note warn">{t('sa_sensitive')}</p>{/if}
		{#if !d.can_edit}<p class="note" role="note">{t('sa_readonly')}</p>{/if}

		<div class="block">
			<h5>{t('sa_editors')}</h5>
			{#if d.editors.length}
				<ul class="plain">
					{#each d.editors as e, i (i)}
						<li>{e.name}{#if e.you}<span class="dim"> · {t('sa_editor_you')}</span>{/if}{#if e.creator}<span class="dim"> · {t('sa_editor_creator')}</span>{/if}</li>
					{/each}
				</ul>
			{:else}
				<p class="note">{t('sa_editors_none')}</p>
			{/if}
		</div>

		<div class="block">
			<h5>{t('sa_shown_on')}</h5>
			<ul class="plain">
				{#each d.descendants as x (x.profile.slug)}
					<li class="row">
						<span>{x.profile.display_name} <span class="dim">· {relWord(x.relationship)}</span></span>
						{#if d.creator && x.has_login && !x.creator}
							<label class="check"><input type="checkbox" aria-label={tf('sa_can_edit_who', { name: x.profile.display_name })} checked={x.editor} disabled={busy} onchange={(e) => act('editor', () => setEditor(profile, member, x.profile.slug, e.currentTarget.checked))} /> {t('sa_can_edit')}</label>
						{:else if !x.has_login}
							<span class="dim">{t('sa_no_login')}</span>
						{/if}
					</li>
				{/each}
			</ul>
			{#if d.creator}<p class="note">{t('sa_can_edit_d')}</p>{/if}
			{#if error?.where === 'editor'}<div class="p2err" role="alert" title={error.raw}>{error.text}</div>{/if}
			{#if d.can_edit}
				{#if d.link_choices.length}
					<fieldset class="sub" disabled={busy}>
						<legend>{t('sa_link')}</legend>
						<div class="p2row">
							<label>{t('sa_link_profile')}
								<select class="p2in" bind:value={link.profile}>
									<option value="">—</option>
									{#each d.link_choices as c (c.slug)}<option value={c.slug}>{c.display_name}</option>{/each}
								</select>
							</label>
							<label>{t('sa_link_rel')}
								<select class="p2in" bind:value={link.relationship}>
									<option value="">—</option>
									{#each rels as r (r.code)}<option value={r.code}>{cap(r[lang])}</option>{/each}
								</select>
							</label>
							{#if d.creator}<label class="check"><input type="checkbox" bind:checked={link.editor} /> {t('sa_link_editor')}</label>{/if}
							<button class="btn" type="button" disabled={busy || !link.profile || !link.relationship} onclick={doLink}>{t('sa_link_go')}</button>
						</div>
						<div class="note">{t('sa_link_d')}</div>
						{#if error?.where === 'link'}<div class="p2err" role="alert" title={error.raw}>{error.text}</div>{/if}
					</fieldset>
				{:else}
					<p class="note">{t('sa_link_none')}</p>
				{/if}
			{/if}
		</div>

		<div class="block">
			<h5>{t('sa_facts')}</h5>
			<p class="note">{t('sa_facts_d')}</p>
			{#if !d.fields.length}<p class="note">{t('sa_facts_none')}</p>{/if}
			<ul class="facts">
				{#each d.fields as f (f.field)}
					{@const stand = standing(f)}
					<li class:disputed={stand === 'disputed' || stand === 'conflict'}>
						<div class="fact">
							<span class="lbl">{fieldName(f.field)}</span>
							<span class="val">{f.value === null ? t('i2_mc_empty') : valueText(f.field, f.value, word, locale)}</span>
							{#if stand}<span class="chip {stand}">{standWord(f)}</span>{/if}
						</div>
						<div class="dim src">{sourceText(f, word)}</div>
						{#if f.conflict && f.conflict.values.length > 1}
							<div class="conflict" role="group" aria-label={t('sa_conflict')}>
								<span class="dim">{t('sa_conflict')}:</span>
								{#each f.conflict.values as v, i (i)}
									<span class="cand">
										{valueText(f.field, v.value, word, locale)} <span class="dim">({tf(v.files === 1 ? 'sa_one_file' : 'sa_n_files', { n: v.files })}{v.shown ? ' · ' + t('sa_shown') : ''})</span>
										{#if d.can_edit && !v.shown}<button class="btn sm" type="button" title={t('sa_use_d')} onclick={() => onusevalue(f.field, v.value)}>{t('sa_use')}</button>{/if}
									</span>
								{/each}
								{#if f.conflict.withheld_by}<div class="dim">{tf('i2_fs_withheld_by', { field: fieldName(f.conflict.withheld_by.field), value: valueText(f.conflict.withheld_by.field, f.conflict.withheld_by.value, word, locale) })}</div>{/if}
							</div>
						{:else if f.withheld}
							<div class="dim">{t('sa_withheld')}</div>
						{/if}
						{#if f.claims.length}
							<ul class="claims">
								{#each f.claims as c (c.id)}
									<li>
										<span class="chip {c.assertion}">{claimText(c, word)}</span>
										<span class="dim">{tf('sa_claim_by', { name: c.added_by_name ?? t('sa_history_someone'), date: when(c.added_at) })}</span>
										{#if d.can_edit}<button class="btn sm" type="button" disabled={busy} onclick={() => act('claim:' + f.field, () => withdrawClaim(profile, member, c.id))}>{t('sa_claim_withdraw')}</button>{/if}
									</li>
								{/each}
							</ul>
						{/if}
						{#if d.can_edit && f.value !== null}
							<button class="linkish" type="button" aria-expanded={claimFor === f.field} onclick={() => openClaim(f.field)}>{t('sa_claim_add')}</button>
							{#if claimFor === f.field}
								<fieldset class="sub" disabled={busy}>
									<legend>{fieldName(f.field)}</legend>
									<div class="p2row">
										<label>{t('sa_assertion')}
											<select class="p2in" bind:value={claim.assertion}>
												{#each assertionChoices(d.documents.length > 0) as a (a)}<option value={a}>{t('sa_as_' + a)}</option>{/each}
											</select>
										</label>
										{#if d.documents.length}
											<label>{t('sa_claim_file')}
												<select class="p2in" bind:value={claim.document_id} required={claim.assertion === 'documented'}>
													{#if claim.assertion !== 'documented'}<option value="">—</option>{/if}
													{#each d.documents as doc (doc.id)}<option value={doc.id}>{doc.filename ?? t('sa_file_unnamed')}</option>{/each}
												</select>
											</label>
										{/if}
										<label class="wide">{t('sa_claim_note')}<input class="p2in" bind:value={claim.note} maxlength="500" /></label>
									</div>
									<div class="p2row">
										<button class="btn pri" type="button" disabled={busy || (claim.assertion === 'documented' && !claim.document_id)} onclick={() => saveClaim(f.field)}>{t('sa_claim_save')}</button>
										<button class="btn" type="button" onclick={() => (claimFor = null)}>{t('i2_cancel')}</button>
									</div>
								</fieldset>
							{/if}
						{/if}
						{#if error?.where === 'claim:' + f.field}<div class="p2err" role="alert" title={error.raw}>{error.text}</div>{/if}
					</li>
				{/each}
			</ul>
		</div>

		<div class="block">
			<h5>{t('sa_files')}</h5>
			{#if d.documents.length}
				<ul class="plain">
					{#each d.documents as doc (doc.id)}<li><a href={ancestorFileUrl(profile, member, doc.id)} download>{doc.filename ?? t('sa_file_unnamed')}</a></li>{/each}
				</ul>
			{:else}
				<p class="note">{t('sa_files_none')}</p>
			{/if}
			{#if d.can_edit}
				<div class="p2row">
					<label class="wide">{t('sa_upload')}<input class="p2in" type="file" bind:this={fileInput} disabled={busy} /></label>
					<label class="check"><input type="checkbox" bind:checked={sensitiveFile} disabled={busy} /> {t('sa_upload_sensitive')}</label>
					<button class="btn" type="button" disabled={busy} onclick={upload}>{t('sa_upload_go')}</button>
				</div>
				<div class="note">{t('sa_upload_d')}</div>
				{#if error?.where === 'file'}<div class="p2err" role="alert" title={error.raw}>{error.text}</div>{/if}
			{/if}
		</div>

		<div class="block">
			<h5>{t('sa_history')}</h5>
			{#if history.length}
				<ol class="hist">
					{#each history as h (h.change_set)}
						<li>
							<div>{tf('sa_history_by', { who: h.you ? t('sa_history_you') : (h.by ?? t('sa_history_someone')), date: when(h.at) })}{#if h.reviewed}<span class="dim"> · {t('sa_history_reviewed')}</span>{/if}</div>
							<ul class="plain dim">{#each h.ops as op, i (i)}<li>{opText(op)}</li>{/each}</ul>
						</li>
					{/each}
				</ol>
				{#if next != null}<button class="btn" type="button" disabled={busy} onclick={more}>{t('sa_history_more')}</button>{/if}
				{#if error?.where === 'history'}<div class="p2err" role="alert" title={error.raw}>{error.text}</div>{/if}
			{:else}
				<p class="note">{t('sa_history_none')}</p>
			{/if}
		</div>
	{/if}
</section>

<style>
	.sa {
		border-top: 1px solid var(--line);
		margin-top: 10px;
		padding-top: 10px;
		display: grid;
		gap: 8px;
	}
	h4 {
		margin: 0;
	}
	h5 {
		margin: 0 0 4px;
		font-size: 12px;
		color: var(--muted);
		text-transform: uppercase;
		letter-spacing: 0.04em;
	}
	.block {
		display: grid;
		gap: 4px;
	}
	.warn {
		color: var(--watch);
	}
	.plain {
		list-style: none;
		margin: 0;
		padding: 0;
		display: grid;
		gap: 2px;
		font-size: 12.5px;
	}
	.row {
		display: flex;
		flex-wrap: wrap;
		gap: 8px;
		justify-content: space-between;
		align-items: center;
	}
	.facts {
		list-style: none;
		margin: 0;
		padding: 0;
		display: grid;
		gap: 8px;
	}
	.facts > li {
		border-left: 3px solid var(--line);
		padding-left: 8px;
	}
	.facts > li.disputed {
		border-left-color: var(--watch);
	}
	.fact {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
		align-items: baseline;
	}
	.lbl {
		font-weight: 600;
		font-size: 12.5px;
	}
	.val {
		overflow-wrap: anywhere;
	}
	.src {
		font-size: 11.5px;
	}
	.conflict {
		display: flex;
		flex-wrap: wrap;
		gap: 4px 10px;
		font-size: 12px;
		align-items: center;
	}
	.cand {
		display: inline-flex;
		gap: 6px;
		align-items: center;
	}
	.claims {
		list-style: none;
		margin: 4px 0;
		padding: 0;
		display: grid;
		gap: 3px;
		font-size: 12px;
	}
	.claims li {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
		align-items: center;
	}
	.chip {
		border: 1px solid var(--line2);
		border-radius: 10px;
		padding: 0 7px;
		font-size: 11.5px;
	}
	.chip.documented {
		border-color: var(--ok);
		color: var(--ok);
	}
	.chip.disputed,
	.chip.conflict {
		border-color: var(--watch);
		color: var(--watch);
	}
	.btn.sm {
		padding: 1px 7px;
		font-size: 11.5px;
	}
	.linkish {
		background: none;
		border: 0;
		padding: 2px 0;
		color: var(--accent);
		cursor: pointer;
		font: inherit;
		font-size: 12px;
	}
	.sub {
		border: 1px solid var(--line);
		border-radius: 8px;
		padding: 6px 10px 10px;
		display: grid;
		gap: 6px;
		margin: 4px 0 0;
		min-inline-size: 0;
	}
	.sub legend {
		font-size: 11.5px;
		color: var(--muted);
		padding: 0 4px;
	}
	.wide {
		flex: 1;
		min-width: 160px;
	}
	label.check {
		display: inline-flex;
		align-items: center;
		gap: 6px;
	}
	.hist {
		margin: 0;
		padding-left: 18px;
		display: grid;
		gap: 4px;
		font-size: 12.5px;
	}
	@media (max-width: 760px) {
		.sub .p2row > label:not(.check) {
			flex: 1 1 100%;
		}
		.sub select.p2in {
			width: 100%;
		}
	}
</style>
