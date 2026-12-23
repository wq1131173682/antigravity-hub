import type { RequestRecord } from '../../services/platformService';

export type Period = 'today' | 'hour' | 'minutes' | 'recent';
export type Rates = { input: number; cached: number; output: number };
export type Prices = Record<string, Rates>;
export const priceStorage = 'hub.model-prices.cny.v1';

export function loadPrices(): Prices {
  try {
    const parsed = JSON.parse(localStorage.getItem(priceStorage) || '{}');
    if (!parsed || typeof parsed !== 'object') return {};
    return Object.fromEntries(Object.entries(parsed).filter((entry): entry is [string, Rates] => {
      const [, rate] = entry;
      const r = rate as Rates;
      return r && [r.input, r.cached, r.output].every(n => Number.isFinite(n) && n >= 0);
    }));
  } catch {
    return {};
  }
}

export const modelId = (r: RequestRecord) => JSON.stringify([r.platform_id, r.model]);
export const succeeded = (r: RequestRecord) => r.status >= 200 && r.status < 300 && !r.interrupted;
export const duration = (ms: number | null) => ms == null ? '—' : ms < 100 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(1)}s`;
export const ratio = (n: number, d: number) => d ? `${Math.round(n * 100 / d)}%` : '—';
export const money = (n: number | null, digits = 5) => n == null ? '—' : n > 0 && n < 10 ** -digits ? `<¥${(10 ** -digits).toFixed(digits)}` : `¥${n.toFixed(digits)}`;

export function estimate(r: RequestRecord, rates?: Rates) {
  if (!rates || r.input_tokens == null || r.output_tokens == null) return null;
  const cached = Math.min(r.input_tokens, r.cached_tokens ?? 0);
  return ((r.input_tokens - cached) * rates.input + cached * rates.cached + r.output_tokens * rates.output) / 1e6;
}

export function startTime(period: Period, now: number) {
  if (period === 'recent') return 0;
  if (period === 'today') return new Date(now).setHours(0, 0, 0, 0);
  return now - (period === 'hour' ? 60 : 15) * 60000;
}

export function summarize(records: RequestRecord[], prices: Prices) {
  let success = 0, elapsed = 0, cache = 0, cacheBase = 0, priced = 0, cost = 0;
  let output = 0, outputTime = 0, tokens: number | null = null;
  const first: number[] = [];
  for (const r of records) {
    if (r.total_tokens != null) tokens = (tokens ?? 0) + r.total_tokens;
    if (r.input_tokens != null && r.cached_tokens != null) {
      cache += r.cached_tokens;
      cacheBase += r.input_tokens;
    }
    const amount = estimate(r, prices[modelId(r)]);
    if (amount != null) {
      cost += amount;
      priced++;
    }
    if (!succeeded(r)) continue;
    success++;
    elapsed += r.duration_ms;
    if (r.first_ms != null) first.push(r.first_ms);
    if (r.output_tokens != null && r.duration_ms > 0) {
      output += r.output_tokens;
      outputTime += r.duration_ms;
    }
  }
  first.sort((a, b) => a - b);
  return {
    count: records.length, success: ratio(success, records.length), tokens, cached: ratio(cache, cacheBase),
    first: first.length ? first.reduce((n, v) => n + v, 0) / first.length : null,
    p95: first[Math.ceil(first.length * .95) - 1] ?? null,
    elapsed: success ? elapsed / success : null, speed: outputTime ? output * 1000 / outputTime : null,
    cost: priced ? cost : null, priced,
  };
}

export function groupModels(rows: RequestRecord[]) {
  const groups = new Map<string, RequestRecord[]>();
  for (const row of rows) {
    const id = modelId(row);
    const group = groups.get(id);
    if (group) group.push(row);
    else groups.set(id, [row]);
  }
  return [...groups.values()].sort((a, b) => b.length - a.length);
}
