// #452: a lab value judged on the general range because no pregnancy was recorded says so next to its
// status, with the way to change it. Pure helpers; tests/assumptions.test.ts runs them under node.

/** The codes the server writes to `assumptions` on an observation, a trend point and a dashboard marker row. */
export const ASSUMPTIONS = ['not_pregnant'] as const;
export type Assumption = (typeof ASSUMPTIONS)[number];

/** Where the person changes what was assumed: for `not_pregnant`, the Pregnancies card of the Health log. */
export const ASSUMPTION_FIX: Record<Assumption, string> = {
	not_pregnant: '/health-log#hl-pregnancy_episode'
};

/** The known assumptions of a reading, in a fixed order. A code from a newer server is left out: it has no words yet. */
export function assumed(list: readonly unknown[] | null | undefined): Assumption[] {
	return Array.isArray(list) ? ASSUMPTIONS.filter((a) => list.includes(a)) : [];
}
