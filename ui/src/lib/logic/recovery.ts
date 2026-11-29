// The recovery codes as a file a person keeps: a plain text file, one code per line under a one-line
// header that says what they are.

/** A name in plain lowercase letters and hyphens, at most 40 characters. */
function slug(name: string): string {
	return name
		.normalize('NFKD')
		.replace(/[\u0300-\u036f]/g, '')
		.toLowerCase()
		.replace(/[^a-z0-9]+/g, '-')
		.replace(/^-+|-+$/g, '')
		.slice(0, 40)
		.replace(/-+$/, '');
}

/** `ownhealth-recovery-codes-<household>-<person>-<YYYY-MM-DD>.txt`. The codes are the person's, so
 *  their name is in it; the household tells installs apart, and a household named after the person
 *  (the default for its owner) is not said twice. */
export function recoveryFileName(household: string, person: string, day: string): string {
	const h = slug(household);
	const p = slug(person);
	return ['ownhealth-recovery-codes', h, p === h ? '' : p, day].filter(Boolean).join('-') + '.txt';
}

/** The file's text: the header line, then one code per line. */
export function recoveryFileText(codes: string[], header: string): string {
	return [header, ...codes].join('\n') + '\n';
}
