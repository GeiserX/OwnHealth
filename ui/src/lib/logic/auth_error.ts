/**
 * A failed OIDC sign-in, link or step-up comes back to the app as `?auth_error=<code>` (server
 * routes/auth.rs `back`). The dict key that says it: the code's own `err_<code>` when the dict has one,
 * else the general OIDC failure, which names the code.
 */
export function authErrorKey(code: string, has: (k: string) => boolean): string {
	return has('err_' + code) ? 'err_' + code : 'err_oidc_failed';
}

/** The same address without `auth_error` or `step_up`, so a reload or a shared link does not say it again. */
export function withoutAuthError(url: { href: string }): string {
	const u = new URL(url.href);
	u.searchParams.delete('auth_error');
	u.searchParams.delete('step_up');
	return u.pathname + u.search + u.hash;
}

/**
 * Where an OIDC step-up starts: the provider URL from step-up/begin, told which page to come back to.
 * The server returns there with `?step_up=done`, or with `?auth_error=<code>` when it failed.
 */
export function stepUpUrl(url: string, here: { href: string }): string {
	return `${url}${url.includes('?') ? '&' : '?'}return=${encodeURIComponent(withoutAuthError(here).replace(/#.*$/, ''))}`;
}
