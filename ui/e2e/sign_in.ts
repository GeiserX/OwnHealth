// A session that ends while the page is open, and the sign-in after it. Synthetic answers only.
import type { Page } from '@playwright/test';

/** The answer to a request without a session. */
export const noSession = { status: 401, json: { detail: { code: 'unauthenticated', message: 'Log in first.' } } };

/** The sign-in screen with a password and a recovery code. Gives how often each was used. */
export async function signIn(page: Page) {
	const used = { password: 0, recovery: 0 };
	await page.route('**/api/auth/state', (route) =>
		route.fulfill({ json: { setup_needed: false, passkeys_possible: false, password_allowed: true, oidc: { enabled: false, label: null }, user: null, method: null, auth_kind: null } }));
	await page.route('**/api/auth/password/login', (route) => {
		used.password++;
		return route.fulfill({ json: { user_id: 'synthetic' } });
	});
	await page.route('**/api/auth/recovery', (route) => {
		used.recovery++;
		return route.fulfill({ json: { user_id: 'synthetic', recovery_codes_left: 7 } });
	});
	const form = page.locator('.login form');
	return {
		used, form,
		async submit() {
			await form.locator('input[autocomplete="username"]').fill('Synthetic person');
			await form.locator('input[type="password"]').fill('synthetic-password');
			await form.locator('button[type="submit"]').click();
		}
	};
}
/** A mark that a new page does not have. */
export const mark = (page: Page) => page.evaluate(() => void ((window as unknown as { samePage?: boolean }).samePage = true));
export const marked = (page: Page) => page.evaluate(() => (window as unknown as { samePage?: boolean }).samePage === true);
/**
 * The page notes how many elements it shows for each selector, now and at each change: `most` is the highest count so far,
 * so what was there for a moment stays in the note, and `last` is the count at the end. Playwright gets no answer from a
 * page while its next load is held, so a test reads the note after that load. Call it before the load is asked for.
 */
export async function noteShown(page: Page, css: Record<string, string>) {
	await page.evaluate((css) => {
		const most: Record<string, number> = {};
		const note = () => {
			const last = Object.fromEntries(Object.entries(css).map(([name, one]) => [name, document.querySelectorAll(one).length]));
			for (const [name, count] of Object.entries(last)) most[name] = Math.max(most[name] ?? 0, count);
			sessionStorage.setItem('shown', JSON.stringify({ most, last }));
		};
		note();
		new MutationObserver(note).observe(document, { attributes: true, childList: true, subtree: true });
	}, css);
	return () => page.evaluate(() => JSON.parse(sessionStorage.getItem('shown') ?? 'null') as { most: Record<string, number>; last: Record<string, number> } | null);
}
