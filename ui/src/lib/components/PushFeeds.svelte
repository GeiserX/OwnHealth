<script lang="ts">
	// The phone feeds on the Connections screen: apps that send readings by themselves. A feed can stop
	// without an error, so a person can set on each one how long may pass without new readings before a
	// notice opens in review. It reads its own rows, so the rest of the screen does not depend on it.
	import { listSourceHealth } from '#lib/api/connections';
	import { listInboxes, updateInbox, type InboxSource } from '#lib/api/inbox';
	import { Loader, errRaw, errText, tf, tp } from '#lib/components/pages1/util.svelte';
	import { ago } from '#lib/components/pages2/fmt';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { FEED_KINDS, SUGGESTED_HOURS, expectedHours, hourChoices, hoursText, withExpected } from '#lib/logic/push_feeds';
	import { app, setProfile } from '#lib/state/app.svelte';

	type Feed = InboxSource & { open_gaps: number };
	const feeds = new Loader<Feed[]>();
	const load = async () => {
		if (!app.me) return;
		await feeds.run(async () => {
			const [sources, health] = await Promise.all([listInboxes(), listSourceHealth()]);
			const gaps = new Map(health.map((h) => [h.id, h.open_gaps ?? 0] as const));
			return sources.items.filter((s) => FEED_KINDS.includes(s.kind)).map((s) => ({ ...s, open_gaps: gaps.get(s.id) ?? 0 }));
		});
	};
	$effect(() => {
		load();
	});

	let busy = $state<string | null>(null);
	let result = $state<{ id: string; error?: { text: string; raw: string } } | null>(null);
	const words = (hours: number) => hoursText(hours, intlLocale(i18n.lang));
	const profileOf = (f: Feed) => app.me?.profiles.find((p) => p.id === f.profile_id);

	async function save(f: Feed, select: HTMLSelectElement) {
		busy = f.id;
		result = null;
		try {
			const hours = select.value === '' ? null : Number(select.value);
			await updateInbox(f.id, { config: withExpected(f.config, hours) });
			result = { id: f.id };
		} catch (e) {
			result = { id: f.id, error: { text: errText(e), raw: errRaw(e) } };
			select.value = String(expectedHours(f.config) ?? '');
		} finally {
			busy = null;
		}
		await load();
	}

	const review = (f: Feed) => {
		const slug = profileOf(f)?.slug;
		if (slug) setProfile(slug);
	};
</script>

{#if feeds.error}
	<div class="p2err" role="alert" title={errRaw(feeds.error)}>{t('pf_h')}: {errText(feeds.error)}</div>
{:else if feeds.data?.length}
	<section class="card" aria-labelledby="pf-h">
		<h3 id="pf-h">{t('pf_h')}</h3>
		<div class="note">{t('pf_sub')}</div>
		{#each feeds.data as f (f.id)}
			{@const own = expectedHours(f.config)}
			<div class="feed">
				<div class="who">
					<b>{f.label}</b>
					<div class="dim small">{t('fu_k_' + f.kind)} · {profileOf(f)?.display_name ?? '—'} · {t('fu_last_ok')}: {f.last_success_at ? ago(f.last_success_at) : t('i2_never')}</div>
				</div>
				<label class="small"
					>{t('pf_expect')}
					<select class="p2in" value={String(own ?? '')} disabled={busy != null} onchange={(e) => save(f, e.currentTarget)}>
						<option value="">{t('pf_none')}</option>
						{#each hourChoices(own) as h (h)}<option value={String(h)}>{h === SUGGESTED_HOURS ? tf('pf_suggested', { time: words(h) }) : words(h)}</option>{/each}
					</select>
				</label>
				{#if !f.enabled}<div class="note full">{t('pf_off')}</div>{/if}
				{#if f.open_gaps}
					<div class="note full gap" role="status">{tp('con_gaps', f.open_gaps)} <a href="/import-review" onclick={() => review(f)}>{t('con_gaps_go')} →</a></div>
				{/if}
				{#if result?.id === f.id}
					{#if result.error}<div class="p2err full" role="alert" title={result.error.raw}>{result.error.text}</div>{:else}<div class="p2ok full small" role="status">{t('pf_saved')}</div>{/if}
				{/if}
			</div>
		{/each}
	</section>
{/if}

<style>
	.feed {
		display: flex;
		flex-wrap: wrap;
		gap: 6px 14px;
		align-items: center;
		padding: 8px 0;
		border-top: 1px solid var(--line2);
	}
	.feed:first-of-type {
		margin-top: 8px;
	}
	.who {
		flex: 1 1 220px;
		min-width: 0;
		overflow-wrap: anywhere;
	}
	.small {
		font-size: 12px;
	}
	.full {
		flex-basis: 100%;
	}
	.gap {
		color: var(--watch);
	}
</style>
