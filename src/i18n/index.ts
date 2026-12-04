// Arayüz dili: tr ve en. Anahtar kümesi tr.ts'ten türer; en.ts eksik ya da fazla anahtarda derlenmez,
// iki dilin {yer tutucuları} da aşağıda derleme zamanında karşılaştırılır.
import { tr } from './tr';
import { en } from './en';

export type Locale = 'tr' | 'en';
type TR = typeof tr;
type EN = typeof en;
export type Key = keyof TR;

type Holes<S extends string> = S extends `${string}{${infer P}}${infer R}` ? P | Holes<R> : never;
type MissingIn<S extends string, H extends string> = H extends string ? (S extends `${string}{${H}}${string}` ? never : H) : never;
type PlaceholderGap = { [K in Key]: [MissingIn<EN[K], Holes<TR[K]>> | MissingIn<TR[K], Holes<EN[K]>>] extends [never] ? never : K }[Key];
// Yer tutucusu tutmayan anahtar varsa bu satır o anahtarın adıyla derleme hatası verir.
const placeholdersMatch: [PlaceholderGap] extends [never] ? true : PlaceholderGap = true;
void placeholdersMatch;

type Params<K extends Key> = [Holes<TR[K]>] extends [never] ? [] : [Record<Holes<TR[K]>, string | number>];

const tables: Record<Locale, Record<Key, string>> = { tr, en };
const STORAGE_KEY = 'slipway.locale';

export function isLocale(value: unknown): value is Locale { return value === 'tr' || value === 'en'; }
/** Sistem dili "tr" ile başlıyorsa Türkçe, değilse İngilizce. */
export function systemLocale(): Locale {
  const language = typeof navigator === 'undefined' ? '' : navigator.language ?? '';
  return language.toLowerCase().startsWith('tr') ? 'tr' : 'en';
}
/** Bu tarayıcıda daha önce seçilen dil (yoksa null). Depolama kapalıysa sessizce null. */
export function storedLocale(): Locale | null {
  try {
    const value = localStorage.getItem(STORAGE_KEY);
    return isLocale(value) ? value : null;
  } catch { return null; }
}

let current: Locale = storedLocale() ?? systemLocale();

export function locale(): Locale { return current; }
export function setLocale(next: Locale, remember = true): void {
  current = next;
  if (typeof document !== 'undefined') document.documentElement.lang = next;
  if (remember) { try { localStorage.setItem(STORAGE_KEY, next); } catch { /* yalnız kolaylık */ } }
}
/** Tarih ve saat biçimi için BCP 47 etiketi. */
export function dateLocale(): string { return current === 'tr' ? 'tr-TR' : 'en-US'; }

function fill(text: string, values?: Record<string, string | number>): string {
  return values ? text.replace(/\{(\w+)\}/g, (match, name: string) => (name in values ? String(values[name]) : match)) : text;
}
export function t<K extends Key>(key: K, ...params: Params<K>): string {
  return fill(tables[current][key] ?? tr[key], params[0] as Record<string, string | number> | undefined);
}
export function hasKey(key: string): key is Key { return Object.prototype.hasOwnProperty.call(tr, key); }
/** Çalışma anında kurulan anahtar (ör. `status.${kod}`); yoksa yedek metin döner. Parametresiz anahtarlar içindir. */
export function tKey(key: string, fallback: string): string {
  return hasKey(key) ? tables[current][key] ?? tr[key] : fallback;
}
/** Türkçe metni (Rust'tan gelen) bilinen anahtarın güncel dildeki karşılığına çevirir; tanınmazsa olduğu gibi. */
export function fromTurkish(text: string, prefix: string): string {
  for (const key of Object.keys(tr) as Key[]) {
    if (key.startsWith(prefix) && tr[key] === text) return tables[current][key];
  }
  return text;
}
