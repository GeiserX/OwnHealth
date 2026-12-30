<script lang="ts">
	// Health at a glance (mockup screen #dashboard). Everything shown comes from GET /profiles/{p}/dashboard
	// (lane E): status words, markers, sparklines, changes, due items. The page never computes a status.
	import { untrack } from 'svelte';
	import { getDashboard, getStatus, listDocuments, listJobs, listProfileJobs, listReview } from '#lib/api';
	import type { Dashboard, DocumentSummary, JobInfo, ReviewItem, Status, SystemCard } from '#lib/api/types';
	import { C } from '#lib/components/colors';
	import FirstRunCard from '#lib/components/FirstRun.svelte';
	import HouseholdRow from '#lib/components/HouseholdRow.svelte';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import SourcePanel from '#lib/components/pages1/SourcePanel.svelte';
	import { openSource } from '#lib/components/pages1/source.svelte';
	import { Loader, shortHash, tf, tp, unitLabel } from '#lib/components/pages1/util.svelte';
	import SourceChip from '#lib/components/SourceChip.svelte';
	import Sparkline from '#lib/components/Sparkline.svelte';
	import StatusChip from '#lib/components/StatusChip.svelte';
	import AssumedNote from '#lib/components/AssumedNote.svelte';
	import { statusLabelKey } from '#lib/logic/health';
	import { fmtNum, i18n, t } from '#lib/i18n/index.svelte';
	import { dateParts, dueCard, dueCardView, dueScreenOpen, gapShortKey, lockedScopes, partialScopes } from '#lib/logic/due';
	import { firstRun, hiddenMark, markKey, needsImports, nextMark, readMark, withFailed, type FirstRunAnswers, type Mark } from '#lib/logic/first_run';
	import { memberCounts, showHousehold, type DashboardCounts, type MemberCounts, type StatusCounts } from '#lib/logic/household';
	import { jobSettled, poller } from '#lib/logic/poll';
	import { accessKey, sharedCalls } from '#lib/logic/share';
	import { AVATAR_COLORS, app, currentProfile, setProfile } from '#lib/state/app.svelte';
	import { saved } from '#lib/storage';

	// The household row and the page itself both read the dashboard of the profile on screen: one request
	// serves both while it runs. A profile switch, a new answer of GET /me or a reload asks again.
	const shareDashboard = sharedCalls<Dashboard>();
	let reloads = 0;
	const dashboardOf = (slug: string, lang: string) =>
		untrack(() => shareDashboard([app.me, currentProfile()?.slug, reloads], `${slug}|${lang}`, () => getDashboard(slug, lang)));

	// Household overview: one row per profile the person can see (GET /me lists only those), counted
	// from each profile's own status and dashboard, which answer within the person's grant.
	const members = $derived(app.me?.profiles ?? []);
	let hhRows = $state<Record<string, { counts: MemberCounts | null; error: unknown }>>({});
	let hhRun = 0;
	function loadMember(slug: string, run: number, lang: string) {
		Promise.all([getStatus(slug), dashboardOf(slug, lang)]).then(
			([s, d]) => run === hhRun && (hhRows[slug] = { counts: memberCounts(s as StatusCounts, d as DashboardCounts), error: null }),
			(e) => run === hhRun && (hhRows[slug] = { counts: null, error: e })
		);
	}
	function loadHousehold() {
		const list = members;
		if (!showHousehold(list)) {
			hhRun++; // an answer still on its way has no row to fill
			hhRows = {};
			return;
		}
		// the counts do not depend on the language, so a language switch does not fetch them again
		const lang = untrack(() => i18n.lang);
		const run = ++hhRun;
		hhRows = {};
		for (const p of list) loadMember(p.slug, run, lang);
	}
	/** A retry reloads that member's row only; the others keep what they show. */
	function retryMember(slug: string) {
		reloads++;
		delete hhRows[slug];
		loadMember(slug, hhRun, i18n.lang);
	}
	$effect(loadHousehold);

	// The rule pack ships inside the package. The link names only the system's pack file, never the rule that fired.
	const RULES_URL = 'https://github.com/GeiserX/OwnHealth/blob/main/data/rules/pack/';
	const dash = new Loader<Dashboard>();
	const queue = new Loader<{ items: ReviewItem[]; open: number; open_by_kind?: Record<string, number> }>();
	const profile = $derived(currentProfile());

	// The access the two answers above were asked for: until load() has run for a new profile, they are the
	// earlier profile's and the first steps wait.
	let loadedFor = $state('');
	const access = $derived(profile ? accessKey(app.me?.user.id ?? '', profile) : '');

	function load() {
		const slug = profile?.slug;
		const lang = i18n.lang;
		const key = access;
		if (!slug) {
			dash.clear();
			queue.clear();
			return;
		}
		loadedFor = key;
		dash.run(() => dashboardOf(slug, lang), key);
		queue.run(() => listReview({ status: 'open', profile: slug }), key);
	}
	$effect(load);
	/** Asked for by a click, or after an import ended: always new requests, never one that already runs. */
	function reload() {
		reloads++;
		load();
	}

	const reviewOpen = $derived(queue.data?.open ?? dash.data?.review_open ?? 0);
	// "rows from 3 documents, 1 proposed by an agent", counted from the open queue itself. Each part has its
	// singular, and the agent part only shows when an agent proposed something.
	const queueLine = $derived.by(() => {
		const items = queue.data?.items ?? [];
		const docs = new Set(items.map((i) => i.document_id).filter(Boolean)).size;
		const agent = items.filter((i) => i.kind === 'agent_proposal').length;
		const line = `${tp('h1_q_rows', reviewOpen)} ${docs ? tp('h1_q_docs', docs) : t('h1_q_nodoc')}`;
		return agent ? `${line}, ${tp('h1_q_agent', agent)}` : line;
	});
	// The top bar counts the whole household; this card counts the profile on screen. Say so when it is more:
	// the two numbers come from two requests, and the household's can be the older one.
	const household = $derived(app.me?.review_open ?? null);

	// ---- the first steps of a new record (logic/first_run.ts) ----
	const canAdd = $derived(!!profile && profile.role !== 'viewer' && !profile.break_glass);
	// The import jobs and the documents, asked for only while nothing on the page decides the step.
	const imports = new Loader<{ jobs: JobInfo[] | null; docs: DocumentSummary[] | null }>();
	const answers = $derived.by((): FirstRunAnswers | null => {
		if (!profile || loadedFor !== access || !dash.data || (!queue.data && !queue.error)) return null;
		return { profileId: profile.id, canAdd, dash: dash.data, queue: queue.data };
	});
	// The person's choice per profile, kept in this browser as the language is.
	const choiceKey = $derived(app.me && profile ? markKey(app.me.user.id, profile.id) : '');
	let choices = $state<Record<string, Mark>>({});
	const choice = $derived<Mark>(choiceKey ? (choices[choiceKey] ?? readMark(saved.getItem(choiceKey))) : null);
	function choose(m: Mark) {
		if (!choiceKey || !m) return;
		choices[choiceKey] = m;
		saved.setItem(choiceKey, m);
	}
	const askImports = $derived(!!answers && choice !== 'off' && needsImports(answers));
	$effect(() => {
		const slug = profile?.slug;
		void dash.data; // a new dashboard is a new look at the record
		if (!slug || !askImports) return untrack(() => imports.clear());
		imports.run(async () => {
			const [jobs, docs] = await Promise.all([
				listProfileJobs(slug).then((r) => r.jobs, () => null),
				listDocuments(slug).then((r) => r.items, () => null)
			]);
			return { jobs, docs };
		}, access);
	});
	// the jobs of this list that a later question found failed, before their end is recorded
	let failing = $state.raw<{ list: unknown; ids: number[] } | null>(null);
	const list = $derived(imports.data && { ...imports.data, jobs: withFailed(imports.data.jobs, failing?.list === imports.data ? failing.ids : []) });
	const first = $derived(answers && firstRun({ ...answers, ...(askImports && list ? list : {}) }));
	const shownChoice = $derived(nextMark(choice, first));
	// saved only from settled answers, never from a mix of an old and a new one
	$effect(() => {
		if (!dash.loading && !queue.loading && !imports.loading && shownChoice !== choice) choose(shownChoice);
	});
	// A file being read: ask about its job until the answer is final, then read the page again. A job that says
	// `failed` shows as failed meanwhile. When the asking itself keeps failing it stops, and only a click on Retry
	// starts it again.
	const POLL_MS = 5000;
	const running = $derived(first && shownChoice === 'on' ? first.running.join(',') : '');
	let pollFailed = $state<{ jobs: string; error: unknown } | null>(null);
	const pollError = $derived(pollFailed?.jobs === running ? pollFailed.error : null);
	$effect(() => {
		const data = imports.data; // a new list that still names the same jobs asks again
		// a profile with nothing under way: the next import, also the same one again, starts without the old error
		if (!running) pollFailed = null;
		if (!running || pollError) return;
		const asked = running;
		const ids = asked.split(',').map(Number);
		const tick = async () => {
			const now = (await listJobs(ids)).jobs;
			const failed = now.filter((j) => j.state === 'failed').map((j) => j.id);
			// an answer for a list that was read again since says nothing about the new one
			if (failed.length && imports.data === data) failing = { list: data, ids: failed };
			return now.every(jobSettled);
		};
		const jobs = poller({ tick, ondone: reload, onfail: (error) => (pollFailed = { jobs: asked, error }), every: POLL_MS });
		// the list just said that they run: the first question waits one interval too
		const wait = setTimeout(jobs.start, POLL_MS);
		return () => {
			clearTimeout(wait);
			jobs.stop();
		};
	});
	function retryPoll() {
		pollFailed = null;
		reload();
	}
	function hideFirstRun() {
		// the card goes away with the button in it: the keyboard stays on the page
		document.getElementById('main')?.focus({ preventScroll: true });
		if (first) choose(hiddenMark(first));
	}
	// One source chip on the right when every medication comes from the same record, as in the mockup.
	const medSrc = $derived.by(() => {
		const meds = dash.data?.medications ?? [];
		return meds.length && meds.every((m) => m.src === meds[0].src) ? meds[0].src : null;
	});
	// The scope a withheld card needs: the backend's `needs` when sent, else by the card's source.
	const needs = (s: SystemCard) => s.needs ?? (s.key === 'sleep' || s.key === 'fitness' ? 'read:wearables' : 'read:labs');
	const statusColor = (s: Status) => (s === 'ok' ? 'inherit' : C[s]);
	// Screenings, vaccines and lab gaps, each once (the prevention list, then older lab rows it lacks).
	const DUE_MAX = 6;
	const dueRows = $derived(dash.data ? dueCard(dash.data.due, dash.data.prevention_due, dash.data.prevention_withheld) : []);
	const dueLocked = $derived(dash.data ? lockedScopes(dueRows, dash.data.prevention_withheld) : null);
	const dueLinked = $derived(dueScreenOpen(dash.data?.prevention_withheld));
	// without the Due screen the card itself reveals the rows past the first six
	let dueAll = $state(false);
	const dueView = $derived(dueCardView(dueRows, DUE_MAX, dueLinked, dueAll));
	// Due rows whose rule id the Technical details list as text
	const ruled = $derived(dueView.rows.filter((x) => x.rule && x.area !== 'document'));
	const duePartial = $derived(dash.data ? partialScopes(dueRows, dash.data.prevention_withheld) : null);
	const DUE_ICON: Record<string, string> = {
		lab: '<path d="M9 3h6M10 3v6l-5 9a2 2 0 0 0 2 3h10a2 2 0 0 0 2-3l-5-9V3"/>',
		vaccine: '<path d="m18 2 4 4M17 7l-9 9M14 4l6 6M5 19l-3 3M7 13l4 4"/>',
		screening: '<circle cx="11" cy="11" r="7"/><path d="m20 20-3.5-3.5"/>',
		document: '<path d="M7 3h7l4 4v14H7z"/><path d="M14 3v4h4"/>'
	};
	// A number the server sent as text ('5.6') in the reader's language; other text stays as it is.
	const numText = (v: string | number) => (typeof v === 'number' || /^-?\d+(\.\d+)?$/.test(v) ? fmtNum(Number(v)) : v);
	const fmtTime = (iso: string) => iso.slice(0, 16).replace('T', ' ') + ' UTC';
</script>

<div class="ph">
	<div>
		<h1>{t('dash_t')}{profile ? ' · ' + profile.display_name : ''}</h1>
		{#if dash.data?.subtitle}<div class="sub">{dash.data.subtitle}</div>{/if}
	</div>
	<div class="right">
		<!-- The emergency card is made on the summary page, by the profile's owner. -->
		{#if profile?.role === 'owner' && !profile.break_glass}<a class="btn" href="/summary#ice-title">{t('ice')}</a>{/if}
		<a class="btn" href="/notes">{t('notes_current_state')}</a>
		<a class="btn" href="/summary">{t('prep')}</a>
	</div>
</div>

{#if showHousehold(members)}
	<section class="card hh" aria-labelledby="hh-t">
		<h3><span id="hh-t">{t('hh_t')}</span><span class="r">{t('hh_sub')}</span></h3>
		<table aria-labelledby="hh-t">
			<thead>
				<tr>
					<th scope="col">{t('hh_member')}</th>
					<th scope="col" class="num">{t('hh_flags')}</th>
					<th scope="col" class="num">{t('hh_overdue')}</th>
					<th scope="col" class="num">{t('hh_stale')}</th>
				</tr>
			</thead>
			<tbody>
				{#each members as p, i (p.slug)}
					<HouseholdRow
						profile={p}
						color={AVATAR_COLORS[i % AVATAR_COLORS.length]}
						current={p.slug === profile?.slug}
						counts={hhRows[p.slug]?.counts ?? null}
						error={hhRows[p.slug]?.error ?? null}
						onopen={setProfile}
						onretry={retryMember}
					/>
				{/each}
			</tbody>
		</table>
	</section>
{/if}

{#if !profile}
	<div class="card">
		<div class="empty">{t('h1_noprofile')} <a href="/family">{t('h1_noprofile_link')}</a></div>
	</div>
{:else if dash.loading && !dash.data}
	<div class="card"><div class="empty">{t('loading')}</div></div>
{:else if dash.error}
	<div class="card"><NotReady error={dash.error} onretry={reload} /></div>
	<div class="card" style="margin-top:12px"><div class="empty">{t('h1_nodash')}</div></div>
{:else if dash.data}
	{@const d = dash.data}
	{#if first && shownChoice === 'on'}
		<FirstRunCard run={first} {canAdd} canManage={profile.can_manage} {pollError} onretry={retryPoll} onhide={hideFirstRun} onsource={(src) => { hideFirstRun(); openSource(src); }} />
	{/if}
	<div class="meds">
		<b style="font-size:12px;color:var(--muted);white-space:nowrap">{t('meds')}</b>
		{#each d.medications as m (m.src + m.name)}
			<span class="med" title={m.since ? `${m.name} · ${m.since}` : m.name}>
				<b>{m.name}</b>{#if m.strength}&nbsp;{unitLabel(m.strength)}{/if}
				{#if m.pgx}
					<span class="pgx" style="color:var(--watch);border-color:rgba(224,168,74,.5)" title={m.pgx.text}>{m.pgx.label}</span>
				{/if}
				{#if !medSrc}<SourceChip label="" name={m.name} src={m.src} onopen={openSource} />{/if}
			</span>
		{:else}
			<span class="dim">{t('h1_nomeds')}</span>
		{/each}
		<!-- The tail stays together and moves to its own line when the chips need the room. -->
		<span class="tail">
			{#if medSrc}<SourceChip label={d.medications[0].since ? `Rx · ${d.medications[0].since}` : 'Rx'} src={medSrc} onopen={openSource} />{/if}
			<a class="btn sm" href="/drug-check">{t('chk')}</a>
		</span>
	</div>

	<div class="dash">
		<div class="sys">
			{#each d.systems as s (s.key)}
				<div class="sc">
					<div class="hd">
						<b>{s.name}</b>
						<!-- A card the access does not cover is hidden, not empty: no status word. -->
						{#if s.withheld}<span class="chip" title={tf('h1_withheld_sys', { scope: needs(s) })}>🔒 {t('h1_locked')}</span>{:else}<StatusChip status={s.status} hasData={s.markers.length > 0} />{/if}
					</div>
					{#if s.withheld}
						<div class="dim" style="font-size:12px;padding:8px 0">{tf('h1_withheld_sys', { scope: needs(s) })}</div>
					{:else}
					{#each s.markers as m (m.alias_group)}
						<div class="mk">
							<div class="n">
								<a href="/biomarkers?code={encodeURIComponent(m.alias_group)}" style="color:inherit">{m.name}</a>{#if m.stale}<span class="stale-b">{t('staleb')}</span>{/if}<AssumedNote compact list={m.assumptions} />
							</div>
							<div class="v num" style="color:{statusColor(m.status)}">
								{m.value}<small>{unitLabel(m.unit)}</small><span class="sr-only"> · {t(statusLabelKey(m.status, true))}</span>
							</div>
							<div class="s"><SourceChip label={m.src_label ?? m.src ?? ''} src={m.src} onopen={openSource} /></div>
							<div class="g">{#if m.spark.length}<Sparkline values={m.spark} status={m.status} band={m.band} w={64} h={18} />{/if}</div>
						</div>
					{:else}
						<div class="empty" style="padding:8px 0">{t('h1_nomark')}</div>
					{/each}
					{/if}
					<div class="ft">
						<span>{t('newest')} {s.newest ?? '—'}</span>
						<!-- the rule behind the card's status, on the project site: only when there is a status to explain -->
						{#if s.markers.length}<a style="font-size:10.5px;color:inherit" href="{RULES_URL}{s.rule_file ?? s.rule}" target="_blank" rel="noopener" title="{t('h1_rule_t')}: {s.rule}" aria-label="{t('h1_src')}: {s.name}">{t('h1_src')}</a>{/if}
					</div>
				</div>
			{/each}
		</div>

		<div class="grid" style="align-content:start">
			<div class="card">
				<h3>{t('needs')}</h3>
				<div class="review">
					<div class="big num">{reviewOpen}</div>
					<div class="muted" style="font-size:12px">
						{reviewOpen ? queueLine : t('h1_needs_none')}
						{#if household != null && household > reviewOpen}<div class="dim">{tf('h1_needs_of', { n: reviewOpen, total: household })}</div>{/if}
					</div>
					<a class="btn sm" style="margin-left:auto" href="/import-review">{t('open')}</a>
				</div>
			</div>

			<div class="card">
				<h3>{t('changed')}{#if d.changes_vs}<span class="r">{tf('h1_vs', { d: d.changes_vs })}</span>{/if}</h3>
				{#if d.changes.length}
					<div class="chg">
						{#each d.changes as c (c.name)}
							<span>{c.name}</span>
							<span class="num" style="color:{C[c.status]};white-space:nowrap">{numText(c.from)} → {numText(c.to)} <small class="muted">{unitLabel(c.unit)}</small></span>
							<span style="color:{C[c.status]}" title={t(c.status)}>{c.direction === 'down' ? '▼' : '▲'}<span class="sr-only">{t(c.status)}</span></span>
						{/each}
					</div>
				{:else}
					<div class="dim" style="font-size:12px">{t('h1_nochg')}</div>
				{/if}
				{#if d.not_measured_this_time.length}
					<div class="note" style="margin-top:8px">{t('h1_notm')} {d.not_measured_this_time.join(', ')}.</div>
				{/if}
			</div>

			<div class="card">
				<h3>{t('due')}<span class="r">{#if dueLocked}<span class="chip" title={tf('h1_withheld_sys', { scope: dueLocked })}>🔒 {t('h1_locked')}</span>{:else if dueLinked}<a href="/due">{t('due_all')}</a>{/if}</span></h3>
				{#each dueView.rows as x (x.key)}
					<div class="due">
						<div class="ic"><svg viewBox="0 0 24 24" aria-hidden="true">{@html DUE_ICON[x.area] ?? DUE_ICON.lab}</svg></div>
						<div class="w"><div>{#each dateParts(x.title) as part, k (k)}{#if k % 2}<span style="white-space:nowrap">{part}</span>{:else}{part}{/if}{/each}</div><div title={x.rule && x.area !== 'document' ? tf('h1_src_rule', { rule: x.rule }) : undefined}>{x.area === 'document' ? t(gapShortKey(x.key)) : x.why}</div></div>
						<i style="width:8px;height:8px;border-radius:50%;background:{C[x.color as Status]};flex:none" title={t(x.word)}></i><span class="sr-only">{t(x.word)}</span>
					</div>
				{:else}
					<div class="dim" style="font-size:12px">{dueLocked ? tf('h1_withheld_sys', { scope: dueLocked }) : t('h1_nodue')}</div>
				{/each}
				{#if dueView.action}<div class="dim" style="font-size:11.5px;margin-top:4px">{#if dueView.action === 'link'}<a href="/due">{tf('due_more', { n: dueView.more })}</a>{:else}<button class="btn sm" type="button" aria-expanded={dueAll} onclick={() => (dueAll = !dueAll)}>{dueView.action === 'expand' ? tf('due_more_show', { n: dueView.more }) : t('due_fewer')}</button>{/if}</div>{/if}
				{#if duePartial}<div class="dim" style="font-size:11.5px;margin-top:4px">🔒 {tf('due_partial', { scope: duePartial })}</div>{/if}
			</div>

			<div class="card">
				<h3>
					{t('gen_h')}
					{#if d.genome?.source}<span class="r"><a href="https://github.com/GeiserX/OwnGenome" target="_blank" rel="noopener">{d.genome.source}</a></span>{/if}
				</h3>
				{#if d.genome}
					<div class="muted" style="font-size:12px">{d.genome.summary}</div>
					<div style="display:flex;gap:6px;margin-top:7px;flex-wrap:wrap">
						{#each d.genome.chips as c (c)}<span class="chip">{c}</span>{/each}
						{#if d.genome.hidden}<span class="chip">🔒 {tp('h1_hidden', d.genome.hidden)}</span>{/if}
					</div>
					<!-- The snapshot is the agents' one, so it holds sensitive findings back even after the owner shows them in the app. -->
					{#if d.genome.hidden}<div class="dim" style="font-size:11.5px;margin-top:6px">{t('h1_hidden_why')} {#if profile?.is_minor}{t('i2_minor_d')}{:else}<a href="/genome">{t('h1_hidden_where')}</a>{/if}</div>{/if}
				{:else}
					<div class="dim" style="font-size:12px">{t('h1_nogen')}</div>
				{/if}
			</div>
		</div>
	</div>

	<!-- What the agents read and which rule pack made it: kept for whoever checks, folded away for everyone else. -->
	<details class="foot-hash tech">
		<summary>{t('h1_tech')}</summary>
		<div class="tech-row">
			<span>state_hash <span class="mono" title={d.state_hash}>{shortHash(d.state_hash)}</span></span>
			<span>{t('footer')} <span class="mono">{d.rules_version}</span></span>
			<span>{fmtTime(d.generated_at)}</span>
			<span>{t('h1_snapshot')} <span class="mono">get_health_status(profile="{d.profile}")</span></span>
		</div>
		<!-- the rule behind each card and Due row, readable by keyboard, touch and screen reader, not only on
		     hover; folded away like the hashes, because the dashboard words themselves carry no rule ids -->
		{#if d.systems.some((s) => s.rule)}
			<div class="tech-row">
				{#each d.systems as s (s.key)}{#if s.rule}<span>{s.name}: <span class="mono">{tf('h1_src_rule', { rule: s.rule })}</span></span>{/if}{/each}
			</div>
		{/if}
		{#if ruled.length}
			<div class="tech-row">
				{#each ruled as x (x.key)}<span>{x.title}: <span class="mono">{tf('h1_src_rule', { rule: x.rule ?? '' })}</span></span>{/each}
			</div>
		{/if}
	</details>
{/if}

<SourcePanel />

<style>
	.hh {
		margin-bottom: 12px;
	}
	.hh table {
		width: 100%;
		border-collapse: collapse;
	}
	.hh th {
		text-align: left;
		font-size: 11px;
		font-weight: 500;
		color: var(--muted);
		padding: 0 8px 4px;
	}
	.hh th.num {
		text-align: right;
		white-space: nowrap;
	}
	@media (max-width: 600px) {
		.hh th {
			padding: 0 5px 4px;
		}
	}
</style>
