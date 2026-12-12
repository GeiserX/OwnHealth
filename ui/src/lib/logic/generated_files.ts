/** A result may own several object URLs. Retire the whole result before starting work,
 * when its inputs change, or on teardown. Late responses never own the next generation. */
export function generatedFiles(revoke = (url: string) => URL.revokeObjectURL(url)) {
	let generation = 0;
	const urls = new Set<string>();
	function clear() {
		generation++;
		for (const url of urls) revoke(url);
		urls.clear();
	}
	function begin() {
		clear();
		const mine = generation;
		const current = () => generation === mine;
		function keep(url: string) {
			if (current()) urls.add(url);
			else revoke(url);
			return url;
		}
		return { current, keep, pdf: (blob: Blob) => keep(URL.createObjectURL(new Blob([blob], { type: 'application/pdf' }))) };
	}
	return { begin, clear };
}
