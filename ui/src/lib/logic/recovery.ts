// The recovery codes as a file a person keeps: a plain text file, one code per line under a one-line
// header that says what they are.

/** `ownhealth-recovery-codes-<name>-<YYYY-MM-DD>.txt`, the name in plain lowercase letters and hyphens. */
export function recoveryFileName(name: string, day: string): string {
	const part = name
		.normalize('NFKD')
		.replace(/[\u0300-\u036f]/g, '')
		.toLowerCase()
		.replace(/[^a-z0-9]+/g, '-')
		.replace(/^-+|-+$/g, '')
		.slice(0, 40)
		.replace(/-+$/, '');
	return ['ownhealth-recovery-codes', part, day].filter(Boolean).join('-') + '.txt';
}

/** The file's text: the header line, then one code per line. */
export function recoveryFileText(codes: string[], header: string): string {
	return [header, ...codes].join('\n') + '\n';
}
