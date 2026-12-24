<script lang="ts">
	// What the genome file itself says about the markers of one HLA row (#606). Its text shows as written: plain
	// text, never HTML, and with no conclusion of ours.
	import type { HlaFileNote } from '#lib/logic/genome';

	let { conditions, notes, title, none, unread }: { conditions: string[]; notes: HlaFileNote[]; title: string; none: string; unread: string } = $props();
</script>

{#each conditions as c (c)}<div class="cond">{c}</div>{/each}
<details class="hlafile">
	<summary>{title}</summary>
	{#each notes as n (n.id)}
		<div class="hlasays">
			<b>{n.result}</b>
			{#if n.text}<p>{n.text}</p>{:else}<p class="dim">{n.read ? none : unread}</p>{/if}
			{#each n.limits as l, i (i)}<p class="muted">{l}</p>{/each}
		</div>
	{/each}
</details>

<style>
	.cond,
	details {
		margin-top: 4px;
		font-size: 12px;
	}
	.cond,
	p {
		overflow-wrap: anywhere;
	}
	summary {
		cursor: pointer;
		color: var(--accent);
	}
	/* Wide enough to read on a phone, where the result column is a few words wide: the table scrolls sideways. */
	.hlasays {
		margin-top: 6px;
		width: min(52ch, 66vw);
	}
	:global(tr:has(details.hlafile[open]) > td) {
		vertical-align: top;
	}
	p {
		margin: 2px 0 0;
		white-space: pre-wrap;
	}
</style>
