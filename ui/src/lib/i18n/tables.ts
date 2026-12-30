// Every language with its strings, for the tests. No screen imports this file: it would put all the
// languages back into the first download (tests/lang_load.test.ts checks that).
import { ca } from './ca.ts';
import { de } from './de.ts';
import { dict } from './dict.ts';
import { fr } from './fr.ts';
import { it } from './it.ts';
import { LANGS as REGISTRY, type Lang, type Table } from './langs.ts';
import { pt } from './pt.ts';

const TABLES: Readonly<Record<Lang, Table>> = { es: dict.es, en: dict.en, de, fr, ca, it, pt };

/** The registry, each language with its strings. */
export const LANGS = REGISTRY.map((l) => ({ ...l, table: TABLES[l.code] }));

/** The strings of a registry language. */
export const tableOf = (lang: Lang): Table => TABLES[lang];
