/**
 * A failed OIDC sign-in, link or step-up comes back to the app as `?auth_error=<code>` (server
 * routes/auth.rs `back`). The dict key that says it: the code's own `err_<code>` when the dict has one,
 * else the general OIDC failure, which names the code.
 */
export function authErrorKey(code: string, has: (k: string) => boolean): string {
	return has('err_' + code) ? 'err_' + code : 'err_oidc_failed';
}

/** The same address without `auth_error`, so a reload or a shared link does not show the failure again. */
export function withoutAuthError(url: { href: string }): string {
	const u = new URL(url.href);
	u.searchParams.delete('auth_error');
	return u.pathname + u.search + u.hash;
}
