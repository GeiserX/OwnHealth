<script lang="ts">
	// What an HLA row adds to the file's own summary (#606): the condition beside the results, the limits the file
	// names, and why a marker has no summary. The file's text shows as plain text, with no conclusion of ours.
	import type { HlaFileNote } from '#lib/logic/genome';

	let { conditions, says, notes, title, none, unread }: { conditions: string[]; says: string; notes: HlaFileNote[]; title: string; none: string; unread: string } = $props();
</script>

{#each conditions as c (c)}<div class="cond">{says}: {c}</div>{/each}
{#if notes.length}
	<details class="hlafile">
		<summary>{title}</summary>
		{#each notes as n (n.id)}
			<div class="hlasays">
				<b>{n.result}</b>
				{#if n.missing}<p class="dim">{n.missing === 'unread' ? unread : none}</p>{/if}
				{#each n.limits as l, i (i)}<p class="muted">{l}</p>{/each}
			</div>
		{/each}
	</details>
{/if}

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
