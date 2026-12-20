// A lab's own flag (HL7 interpretation code: H, L, HH, LL, A, AA, N) in words, for a result the rules do
// not judge. A bare letter means nothing to most people, and "H" beside "Out of range" reads milder than it is.

export type LabFlag = { status: 'ok' | 'out'; key: string };

const WORDS: Record<string, LabFlag> = {
	H: { status: 'out', key: 'flag_lab_high' },
	HH: { status: 'out', key: 'flag_lab_high' },
	HU: { status: 'out', key: 'flag_lab_high' },
	'>': { status: 'out', key: 'flag_lab_high' },
	L: { status: 'out', key: 'flag_lab_low' },
	LL: { status: 'out', key: 'flag_lab_low' },
	LU: { status: 'out', key: 'flag_lab_low' },
	'<': { status: 'out', key: 'flag_lab_low' },
	A: { status: 'out', key: 'flag_lab_abn' },
	AA: { status: 'out', key: 'flag_lab_abn' },
	N: { status: 'ok', key: 'flag_lab_normal' }
};

/** The words for a lab flag, or null for a code with none (it then shows as printed). */
export function labFlag(code: string | null | undefined): LabFlag | null {
	return WORDS[(code ?? '').trim().toUpperCase()] ?? null;
}
