import { Fragment, useRef, useState } from 'react';
import { ArrowRight, ChevronDown, ChevronRight, RefreshCw } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { getUpstreamUsage, type TokenStats, type UsageKey } from '../../services/platformService';
import type { Platform } from '../../types/platform';
import { UsagePayload } from '../accounts/UpstreamUsage';

type Query = { state: 'loading' | 'error' } | { state: 'ready'; value: unknown; at: number };

export function ProviderUsage({ platforms, keys, selected, select, showCalls, stats, count, copyAddress }: {
  platforms: Platform[];
  keys: UsageKey[];
  selected: string;
  select: (id: string) => void;
  showCalls: (key: UsageKey) => void;
  stats: Record<string, TokenStats>;
  count: (value: number | null) => string;
  copyAddress?: (prefix: string) => void;
}) {
  const { t, i18n } = useTranslation();
  const [queries, setQueries] = useState<Record<string, Query>>({});
  const pending = useRef(new Set<string>());
  const format = new Intl.DateTimeFormat(i18n.resolvedLanguage, { hour: '2-digit', minute: '2-digit', second: '2-digit' });
  const refresh = async (key: UsageKey) => {
    if (pending.current.has(key.id)) return;
    pending.current.add(key.id);
    setQueries(previous => ({ ...previous, [key.id]: { state: 'loading' } }));
    try {
      const value = await getUpstreamUsage(key.platform_id, key.id);
      setQueries(previous => ({ ...previous, [key.id]: { state: 'ready', value, at: Date.now() } }));
    } catch {
      setQueries(previous => ({ ...previous, [key.id]: { state: 'error' } }));
    } finally {
      pending.current.delete(key.id);
    }
  };

  return <div className="hub-provider-list">
    {platforms.map(platform => {
      const usage = stats[platform.id];
      const platformKeys = keys.filter(key => key.platform_id === platform.id);
      return <section key={platform.id} className="hub-provider" aria-label={platform.name}>
        <header className="hub-provider-header">
          <div className="min-w-0"><h2>{platform.name}</h2>
            {copyAddress && <button type="button" className="hub-text-action font-mono" title={t('common.copy')} aria-label={`${t('common.copy')} /${platform.path_prefix}/v1`} onClick={() => copyAddress(platform.path_prefix)}>/{platform.path_prefix}/v1</button>}
          </div>
          <dl><div><dt>{t('mini.requests')}</dt><dd>{count(usage?.request_count ?? 0)}</dd></div><div><dt>{t('dashboard.total_tokens')}</dt><dd>{count(usage?.total_tokens ?? 0)}</dd></div></dl>
        </header>
        {platformKeys.length === 0 && <p className="hub-provider-empty">{t('accounts.no_keys')}</p>}
        {platformKeys.map(key => {
          const open = key.id === selected;
          const result = queries[key.id];
          return <Fragment key={key.id}>
            <div className="hub-key-row">
              <button type="button" className="hub-key-button" aria-expanded={open} onClick={() => select(open ? '' : key.id)}>
                {open ? <ChevronDown size={15} /> : <ChevronRight size={15} />} <strong>{key.name}</strong>
              </button>
              <span className="hub-key-state" role="status">{result?.state === 'ready' ? format.format(result.at) : result?.state === 'error' ? t('dashboard.provider_error') : result?.state === 'loading' ? t('common.loading') : key.active ? t('dashboard.not_queried') : t('accounts.disabled')}</span>
              <button type="button" className="hub-icon" disabled={!key.active || result?.state === 'loading'} aria-label={`${t('common.refresh')} · ${key.name}`} title={t('accounts.upstream_usage')} onClick={() => { select(key.id); void refresh(key); }}><RefreshCw /></button>
            </div>
            {open && <div className="hub-key-detail">
              {result?.state === 'ready' && <UsagePayload value={result.value} />}
              {result?.state === 'error' && <p role="alert" className="hub-error">{t('dashboard.provider_error')}</p>}
              <button type="button" className="hub-text-action mt-2" onClick={() => showCalls(key)}>{t('dashboard.key_calls')} <ArrowRight size={15} /></button>
            </div>}
          </Fragment>;
        })}
      </section>;
    })}
  </div>;
}
