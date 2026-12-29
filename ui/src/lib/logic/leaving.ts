// What a page does with the answers on their way once the server said that another account is signed in: nothing.
// No import here, so that the unit tests can load it.

let left = false;
/** Settles never: its caller neither goes on nor shows an error. */
export const never = new Promise<never>(() => {});
export const leaving = () => left;
/** From now on no answer reaches this page. Only a new load ends it. */
export function leave(): void {
	left = true;
}
/** What `work` gives, or its error, as long as the page is not leaving. */
export async function unlessLeaving<T>(work: Promise<T>): Promise<T> {
	try {
		const got = await work;
		if (!left) return got;
	} catch (e) {
		if (!left) throw e;
	}
	return never;
}
// `fetch` gives an answer when its headers are there. The body can end, or break off, much later.
/** The body of an answer as JSON. Read every answer with this or `bodyBlob`. */
export const bodyJson = (res: Response) => unlessLeaving(res.json());
/** The body of an answer as a file. */
export const bodyBlob = (res: Response) => unlessLeaving(res.blob());
