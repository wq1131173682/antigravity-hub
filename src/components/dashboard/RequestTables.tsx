import { Fragment, useState } from 'react';
import { ArrowDown, ArrowRight, ArrowUp, ChevronDown, ChevronRight, Coins, Cpu, Wallet } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import type { RequestRecord, UsageKey } from '../../services/platformService';
import { ClaudeIcon, GeminiIcon } from '../common/ModelBrandIcon';
import Dialog from '../common/Dialog';
import { duration, estimate, modelId, money, ratio, succeeded, summarize, type Prices, type Rates } from './metrics';

type Props = {
  prices: Prices;
  platformName: (id: string) => string;
  count: (n: number | null) => string;
  showModel: (row: RequestRecord) => void;
};

function Identity({ model, platform }: { model: string; platform: string }) {
  const Icon = model.startsWith('gemini') ? GeminiIcon : model.startsWith('claude') ? ClaudeIcon : Cpu;
  return <div className="hub-ident">
    <span className="hub-model-icon" aria-hidden="true"><Icon size={16} /></span>
    <div className="min-w-0"><strong>{model}</strong><small>{platform}</small></div>
  </div>;
}

export function RequestTable({ rows, prices, keys, platformName, count, showModel, showKey, expanded, setExpanded }: Props & {
  rows: RequestRecord[]; keys: Map<string, UsageKey>; showKey: (key: UsageKey) => void;
  expanded: string; setExpanded: (id: string) => void;
}) {
  const { t, i18n } = useTranslation();
  const timestamp = new Intl.DateTimeFormat(i18n.resolvedLanguage, { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false });
  return <table className="hub-table hub-records" aria-label={t('dashboard.calls')}>
    <colgroup><col /><col /><col /><col /><col /><col /><col className="hub-actions-col" /></colgroup>
    <thead><tr><th>{t('dashboard.when_status')}</th><th>{t('dashboard.model_platform')}</th><th>{t('dashboard.mode')}</th>
      <th>{t('upstream_usage.usage')} · Token</th><th className="hub-num">{t('dashboard.estimate')}</th>
      <th><span className="hub-times"><span>{t('dashboard.first')}</span><span>{t('dashboard.elapsed')}</span></span></th><th><span className="sr-only">{t('dashboard.details')}</span></th></tr></thead>
    <tbody>{rows.map(row => {
      const key = row.key_id ? keys.get(row.key_id) : undefined;
      const open = expanded === row.id;
      const success = succeeded(row);
      const rateLimited = row.status === 429 || row.upstream_status === 429;
      const rawWait = row.first_ms == null || !row.duration_ms ? 0 : row.first_ms / row.duration_ms * 100;
      const wait = Math.max(0, Math.min(100, rawWait));
      const status = row.interrupted ? t('dashboard.interrupted') : rateLimited && !success ? t('dashboard.rate_limited') : success ? t('common.success') : t('common.error');
      const kind = t(row.streaming ? 'dashboard.streaming' : 'dashboard.non_streaming');
      return <Fragment key={row.id}>
        <tr className={`hub-row ${open ? 'hub-row-open' : ''}`}>
          <td className="hub-when"><time dateTime={new Date(row.started_at).toISOString()}>{timestamp.format(row.started_at)}</time><small className={`hub-status ${success ? 'hub-ok' : rateLimited ? 'hub-warn' : 'hub-error'}`}>{status}{!success && ` · ${rateLimited ? 429 : row.status}`}</small></td>
          <td className="hub-identity"><Identity model={row.model} platform={[platformName(row.platform_id), key?.name].filter(Boolean).join(' · ')} /></td>
          <td className="hub-mode">{kind}{row.output_tokens != null && row.duration_ms > 0 && success && <small>{(1000 * row.output_tokens / row.duration_ms).toFixed(1)} t/s</small>}</td>
          <td className="hub-token-cell">
            <span className="hub-token"><span title={t('upstream_usage.input_tokens')}><ArrowDown size={13} />{count(row.input_tokens)}</span><span title={t('upstream_usage.output_tokens')}><ArrowUp size={13} />{count(row.output_tokens)}</span></span>
            {row.cached_tokens != null && <small>{t('dashboard.cache_hit')} {ratio(row.cached_tokens, row.input_tokens ?? 0)}</small>}
          </td>
          <td className="hub-num hub-charge"><span className="hub-mobile-label">{t('dashboard.estimate')}</span>{money(estimate(row, prices[modelId(row)]))}</td>
          <td className="hub-latency"><div className="hub-times"><span><span className="hub-mobile-label">{t('dashboard.first')}</span>{duration(row.first_ms)}</span><span><span className="hub-mobile-label">{t('dashboard.elapsed')}</span>{duration(row.duration_ms)}</span></div>
            <div className="hub-trace" aria-hidden="true">{row.first_ms != null ? <><i style={{ width: `${wait}%` }} /><i style={{ width: `${100 - wait}%` }} /></> : <i className={success ? 'hub-neutral-segment' : 'hub-error-segment'} />}</div></td>
          <td className="hub-row-actions"><button type="button" className="hub-icon" title={t('dashboard.details')} aria-label={`${t('dashboard.details')} · ${row.model}`} aria-expanded={open} aria-controls={open ? `request-${row.id}` : undefined} onClick={() => setExpanded(open ? '' : row.id)}>{open ? <ChevronDown /> : <ChevronRight />}</button></td>
        </tr>
        {open && <tr className="hub-detail-row" id={`request-${row.id}`}><td colSpan={7}>
          <div className="hub-detail">
            <dl><dt>{t('dashboard.response_time')}</dt><dd>{t('dashboard.first')}: {duration(row.first_ms)}{row.first_ms != null && ` (${Math.round(wait)}%)`}</dd>
              <dd>{t(row.first_ms == null ? 'dashboard.elapsed' : 'dashboard.after_first')}: {duration(row.first_ms == null ? row.duration_ms : Math.max(0, row.duration_ms - row.first_ms))}</dd></dl>
            <dl><dt>{t('dashboard.token_breakdown')}</dt><dd>{t('dashboard.cached_tokens')}: {count(row.cached_tokens)}</dd><dd>{t('dashboard.total_tokens')}: {count(row.total_tokens)}</dd></dl>
            <dl><dt>{t('dashboard.request_info')}</dt><dd>HTTP {row.status}{row.upstream_status != null && row.upstream_status !== row.status && ` · ${t('dashboard.upstream_status')} ${row.upstream_status}`}</dd><dd>{row.endpoint} · {t('dashboard.attempts')}: {count(row.attempts)}</dd></dl>
            <div className="hub-detail-actions"><button type="button" className="hub-text-action" onClick={() => showModel(row)}>{t('dashboard.model_calls')} <ArrowRight size={15} /></button>
              {key && <button type="button" className="hub-text-action" onClick={() => showKey(key)}><Wallet size={15} /> {t('dashboard.provider_usage')}</button>}</div>
          </div>
        </td></tr>}
      </Fragment>;
    })}</tbody>
  </table>;
}

export function ModelTable({ groups, prices, count, platformName, showModel, editPrice }: Props & {
  groups: RequestRecord[][]; editPrice: (row: RequestRecord) => void;
}) {
  const { t } = useTranslation();
  return <table className="hub-table hub-models" aria-label={t('dashboard.model_stats')}>
    <colgroup><col /><col /><col /><col /><col /><col /><col className="hub-actions-col" /></colgroup>
    <thead><tr><th>{t('dashboard.model_platform')}</th><th className="hub-num">{t('mini.requests')}</th><th className="hub-num">{t('dashboard.total_tokens')}</th>
      <th className="hub-num">{t('dashboard.avg_first')}</th><th className="hub-num">{t('dashboard.avg_elapsed')}</th><th className="hub-num">{t('dashboard.estimate')}</th><th><span className="sr-only">{t('dashboard.details')}</span></th></tr></thead>
    <tbody>{groups.map(rows => {
      const row = rows[0];
      const stats = summarize(rows, prices);
      return <tr key={modelId(row)} className="hub-row">
        <td className="hub-identity"><Identity model={row.model} platform={platformName(row.platform_id)} /></td>
        <td className="hub-num"><span className="hub-mobile-label">{t('mini.requests')}</span>{count(stats.count)}<small>{t('dashboard.success_rate')} {stats.success}</small></td>
        <td className="hub-num"><span className="hub-mobile-label">{t('dashboard.total_tokens')}</span>{count(stats.tokens)}<small>{t('dashboard.cache_hit')} {stats.cached}</small></td>
        <td className="hub-num"><span className="hub-mobile-label">{t('dashboard.avg_first')}</span>{duration(stats.first)}<small>P95 {duration(stats.p95)}</small></td>
        <td className="hub-num"><span className="hub-mobile-label">{t('dashboard.avg_elapsed')}</span>{duration(stats.elapsed)}<small>{stats.speed == null ? '—' : `${stats.speed.toFixed(1)} t/s`}</small></td>
        <td className="hub-num"><span className="hub-mobile-label">{t('dashboard.estimate')}</span><span className="hub-price">{money(stats.cost, 3)}<button type="button" className="hub-icon" title={t('dashboard.set_prices')} aria-label={`${t('dashboard.set_prices')} · ${row.model}`} onClick={() => editPrice(row)}><Coins /></button></span></td>
        <td className="hub-row-actions"><button type="button" className="hub-icon" title={t('dashboard.model_calls')} aria-label={`${t('dashboard.model_calls')} · ${row.model}`} onClick={() => showModel(row)}><ArrowRight /></button></td>
      </tr>;
    })}</tbody>
  </table>;
}

export function PriceDialog({ row, platform, rates, onClose, onSave }: {
  row: RequestRecord; platform: string; rates?: Rates; onClose: () => void; onSave: (value: Rates | null) => void;
}) {
  const { t } = useTranslation();
  const [input, setInput] = useState(rates?.input.toString() ?? '');
  const [cached, setCached] = useState(rates?.cached.toString() ?? '');
  const [output, setOutput] = useState(rates?.output.toString() ?? '');
  const fields = [['input', input, setInput], ['cached', cached, setCached], ['output', output, setOutput]] as const;
  return <Dialog open onClose={onClose} labelledBy="model-price-heading">
    <form className="space-y-4" onSubmit={e => {
      e.preventDefault();
      const value = { input: Number(input), cached: cached.trim() ? Number(cached) : Number(input), output: Number(output) };
      if (input.trim() && output.trim() && Object.values(value).every(n => Number.isFinite(n) && n >= 0 && n <= 1e9)) onSave(value);
    }}>
      <div><h2 id="model-price-heading" className="text-lg font-semibold">{t('dashboard.set_prices')}</h2>
        <p className="mt-1 break-all text-sm opacity-75">{platform} · {row.model}</p></div>
      <fieldset className="space-y-2"><legend className="mb-2 text-xs opacity-75">{t('dashboard.price_unit')}</legend>
        {fields.map(([id, value, set]) => <label key={id} className="grid grid-cols-2 items-center gap-2 text-sm">
          <span>{t(id === 'cached' ? 'dashboard.cached_tokens' : `upstream_usage.${id}_tokens`)}</span>
          <input className="input input-sm input-bordered w-full" type="number" min="0" max="1000000000" step="any" required={id !== 'cached'} value={value} onChange={e => set(e.target.value)} placeholder={id === 'cached' ? input || undefined : undefined} />
        </label>)}
      </fieldset>
      <div className="flex flex-wrap justify-end gap-2">
        {rates && <button type="button" className="btn btn-ghost btn-sm me-auto" onClick={() => onSave(null)}>{t('common.delete')}</button>}
        <button type="button" className="btn btn-ghost btn-sm" onClick={onClose}>{t('common.cancel')}</button>
        <button type="submit" className="btn btn-primary btn-sm">{t('common.save')}</button>
      </div>
    </form>
  </Dialog>;
}
