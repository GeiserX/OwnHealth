import type { BrowserContext, Page } from '@playwright/test';

/** Seed the same scoped preference the profile switcher writes, even before the first page. */
export async function selectForSession(client: Page | BrowserContext, slug: string) {
	const me = await (await client.request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === slug);
	if (!profile) throw new Error('Missing test profile ' + slug);
	const key = 'oh.profile.' + JSON.stringify([me.household.id, me.user.id]);
	await client.addInitScript(([key, id]) => localStorage.setItem(key, id), [key, profile.id as string]);
}
