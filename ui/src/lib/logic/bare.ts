// The pages with no app around them: signing in, an invite link, a household link, the OAuth consent.
export const BARE = ['/login', '/enroll', '/join', '/oauth/consent'];
// The pages a link opens before its person has a login: they never turn into the login screen.
export const LINKED = ['/enroll', '/join'];

/** Whether `path` shows without the app around it. */
export const isBare = (path: string, unauthenticated: boolean) => unauthenticated || BARE.includes(path);

/** Whether a signed-out visit to `path` shows the login screen instead of the page. */
export const showsLogin = (path: string, unauthenticated: boolean) => unauthenticated && !LINKED.includes(path);
