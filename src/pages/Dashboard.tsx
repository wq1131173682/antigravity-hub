import { useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link, useSearchParams } from 'react-router-dom';
import { listen } from '@tauri-apps/api/event';
import { ChartNoAxesCombined, ChevronLeft, ChevronRight, Copy, History, Power, RotateCcw, Wallet } from 'lucide-react';
import ModalDialog from '../components/common/ModalDialog';
import { showToast } from '../components/common/ToastContainer';
import { ProviderUsage } from '../components/dashboard/ProviderUsage';
import { ModelTable, PriceDialog, RequestTable } from '../components/dashboard/RequestTables';
import { duration, groupModels, loadPrices, modelId, money, priceStorage, startTime, summarize, type Period, type Rates } from '../components/dashboard/metrics';
import { getLanIp, getRequestHistory, listUsageKeys, resetTokenStats, type RequestHistory, type RequestRecord, type UsageKey } from '../services/platformService';
import { useConfigStore } from '../stores/useConfigStore';
import { usePlatformStore } from '../stores/usePlatformStore';
import { isTauri } from '../utils/env';
import '../components/dashboard/dashboard.css';

const views = [['calls', History], ['model_stats', ChartNoAxesCombined], ['provider_usage', Wallet]] as const;
const periods: Period[] = ['today', 'hour', 'minutes', 'recent'];
const empty: RequestRecord[] = [];
const pageSize = 12;

export default function Dashboard() {
  const { t, i18n } = useTranslation();
  const [params, setParams] = useSearchParams();
  const view = views.find(([id]) => id === params.get('view'))?.[0] ?? 'calls';
  const platform = params.get('platform') ?? '';
  const key = params.get('key') ?? '';
  const { platforms, proxyRunning, proxyPort, fetchPlatforms, fetchProxyStatus, startProxy, stopProxy } = usePlatformStore();
  const proxyHost = useConfigStore(state => state.config?.proxy_host || '127.0.0.1');
  const [history, setHistory] = useState<RequestHistory | null>(null);
  const [keys, setKeys] = useState<UsageKey[]>([]);
  const [keyError, setKeyError] = useState(false);
  const [keyLoading, setKeyLoading] = useState(true);
  const [historyError, setHistoryError] = useState(false);
  const [now, setNow] = useState(Date.now);
  const [period, setPeriod] = useState<Period>('today');
  const [model, setModel] = useState('');
  const [page, setPage] = useState(0);
  const [expanded, setExpanded] = useState('');
  const [lanIp, setLanIp] = useState('');
  const [toggling, setToggling] = useState(false);
  const [confirmReset, setConfirmReset] = useState(false);
  const [resetting, setResetting] = useState(false);
  const [prices, setPrices] = useState(loadPrices);
  const [editing, setEditing] = useState<RequestRecord | null>(null);
  const cursor = useRef<string | undefined>(undefined);
  const rows = history?.records ?? empty;
  const keyMap = useMemo(() => new Map(keys.map(entry => [entry.id, entry])), [keys]);
  const platformName = (id: string) => platforms.find(entry => entry.id === id)?.name ?? t('dashboard.unknown_platform');
  const format = new Intl.NumberFormat(i18n.resolvedLanguage);
  const count = (n: number | null) => n == null ? '—' : format.format(n);

  useEffect(() => {
    if (!isTauri()) return;
    void fetchPlatforms();
    void fetchProxyStatus();
    let timer: ReturnType<typeof setInterval> | undefined;
    const start = () => { if (!timer) timer = setInterval(fetchProxyStatus, 5000); };
    const stop = () => { clearInterval(timer); timer = undefined; };
    // No polling while hidden in the tray — it only burns IPC + re-renders.
    const onVisibility = () => {
      if (document.hidden) stop();
      else { void fetchProxyStatus(); start(); }
    };
    if (!document.hidden) start();
    document.addEventListener('visibilitychange', onVisibility);
    return () => { stop(); document.removeEventListener('visibilitychange', onVisibility); };
  }, [fetchPlatforms, fetchProxyStatus]);

  useEffect(() => {
    if (!isTauri()) return;
    let active = true;
    void listUsageKeys().then(value => { if (active) setKeys(value); })
      .catch(() => { if (active) setKeyError(true); })
      .finally(() => { if (active) setKeyLoading(false); });
    let off: (() => void) | undefined;
    void listen<{ platformName: string; modelName: string }>('key-switched', ({ payload }) => {
      if (active) showToast(`${payload.platformName} · ${payload.modelName} · ${t('dashboard.key_switched')}`, 'warning');
    }).then(unlisten => { if (active) off = unlisten; else unlisten(); }).catch(() => {});
    return () => { active = false; off?.(); };
  }, [t]);

  useEffect(() => {
    if (!isTauri() || resetting) return;
    let active = true;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      try {
        const snapshot = await getRequestHistory(cursor.current);
        if (!active) return;
        cursor.current = snapshot.records[0]?.id ?? (snapshot.replace ? undefined : cursor.current);
        setHistory(previous => ({ ...snapshot, records: snapshot.replace ? snapshot.records : snapshot.records.length
          ? [...snapshot.records, ...(previous?.records ?? [])].slice(0, snapshot.limit) : previous?.records ?? [] }));
        setHistoryError(false);
      } catch {
        if (active) setHistoryError(true);
      } finally {
        // Pause while hidden in the tray; visibilitychange restarts the loop.
        if (active && !document.hidden) { setNow(Date.now()); timer = setTimeout(refresh, 5000); }
      }
    };
    const onVisibility = () => {
      if (!document.hidden && active) { clearTimeout(timer); void refresh(); }
    };
    document.addEventListener('visibilitychange', onVisibility);
    if (!document.hidden) void refresh();
    return () => {
      active = false;
      clearTimeout(timer);
      document.removeEventListener('visibilitychange', onVisibility);
    };
  }, [resetting]);

  useEffect(() => {
    if (proxyHost !== '0.0.0.0') return;
    let active = true;
    void getLanIp().then(ip => { if (active) setLanIp(ip); }).catch(() => {});
    return () => { active = false; };
  }, [proxyHost]);

  const host = proxyHost === '0.0.0.0' ? lanIp || '127.0.0.1' : proxyHost;
  const base = `http://${host.includes(':') && !host.startsWith('[') ? `[${host}]` : host}:${proxyPort}`;
  const models = useMemo(() => groupModels(rows.filter(row => !platform || row.platform_id === platform)), [rows, platform]);
  const filtered = useMemo(() => rows.filter(row => row.started_at >= startTime(period, now)
    && (!platform || row.platform_id === platform) && (!model || modelId(row) === model) && (!key || row.key_id === key)), [rows, period, now, platform, model, key]);
  const summary = useMemo(() => summarize(filtered, prices), [filtered, prices]);
  const groups = useMemo(() => groupModels(filtered), [filtered]);
  const pages = Math.max(1, Math.ceil((view === 'model_stats' ? groups.length : filtered.length) / pageSize));
  const currentPage = Math.min(page, pages - 1);
  const offset = currentPage * pageSize;

  const change = (next: typeof view, platformId = '', keyId = '', modelKey = '') => {
    setParams({ view: next, ...(platformId && { platform: platformId }), ...(keyId && { key: keyId }) }, { replace: true });
    setModel(modelKey); setPage(0); setExpanded('');
  };
  const showModel = (row: RequestRecord) => change('calls', row.platform_id, '', modelId(row));
  const copy = async (address: string) => {
    try { await navigator.clipboard.writeText(address); showToast(t('common.copied'), 'success'); }
    catch { showToast(t('common.error'), 'error'); }
  };
  const toggleProxy = async () => {
    setToggling(true);
    try { await (proxyRunning ? stopProxy() : startProxy()); }
    catch (error) { showToast(`${t('common.error')}: ${error}`, 'error'); }
    finally { setToggling(false); void fetchProxyStatus(); }
  };
  const reset = async () => {
    setConfirmReset(false); setResetting(true);
    try { await resetTokenStats(); cursor.current = undefined; setHistory(null); change('calls'); }
    catch (error) { showToast(`${t('common.error')}: ${error}`, 'error'); }
    finally { setResetting(false); }
  };
  const savePrice = (value: Rates | null) => {
    if (!editing) return;
    const id = modelId(editing);
    const next = { ...prices };
    if (value) next[id] = value;
    else delete next[id];
    try { localStorage.setItem(priceStorage, JSON.stringify(next)); setPrices(next); setEditing(null); }
    catch { showToast(t('common.error'), 'error'); }
  };

  return <div className="hub-dashboard">
    <div className="hub-workspace">
      <header className="hub-toolbar">
        <h1>{t('nav.dashboard')}</h1>
        <div className="hub-toolbar-actions">
          {proxyRunning && <button className="hub-address" type="button" aria-label={t('dashboard.unified_entry')} title={t('common.copy')} onClick={() => void copy(`${base}/v1`)}><code>{base}/v1</code><Copy size={15} /></button>}
          <button className={`hub-proxy ${proxyRunning ? 'hub-ok' : ''}`} type="button" aria-pressed={proxyRunning} disabled={toggling} onClick={() => void toggleProxy()} title={t(proxyRunning ? 'dashboard.stop_proxy' : 'dashboard.start_proxy')}>
            <Power size={15} /> {t(toggling ? 'common.loading' : proxyRunning ? 'mini.running' : 'mini.stopped')}
          </button>
          <button className="hub-icon" type="button" aria-label={t('dashboard.reset_usage')} title={t('dashboard.reset_usage')} onClick={() => setConfirmReset(true)} disabled={resetting || !history?.aggregate.request_count}><RotateCcw /></button>
        </div>
      </header>
      {view !== 'provider_usage' && <dl className="hub-metrics">
        {[
          [t('mini.requests'), history ? count(summary.count) : '—', `${t('dashboard.success_rate')} ${summary.success}`],
          [t('dashboard.total_tokens'), count(summary.tokens), `${t('dashboard.cache_hit')} ${summary.cached}`],
          [t('dashboard.avg_first'), duration(summary.first), `${t('dashboard.avg_elapsed')} ${duration(summary.elapsed)}`],
          [t('dashboard.estimate'), money(summary.cost, 2), t('dashboard.priced_count', { count: summary.priced })],
        ].map(([label, value, foot]) => <div key={label}><dt>{label}</dt><dd>{value}</dd><small>{foot}</small></div>)}
      </dl>}
      <div className="hub-controls">
        <nav className="hub-tabs" aria-label={t('nav.dashboard')}>{views.map(([id, Icon]) => <button key={id} type="button" aria-pressed={view === id} onClick={() => change(id, platform)}><Icon size={16} /> {t(`dashboard.${id}`)}</button>)}</nav>
        <div className="hub-filters">
          {key && view === 'calls' && <button className="hub-text-action" type="button" onClick={() => change('calls', platform, '', model)}>{keyMap.get(key)?.name ?? t('accounts.key_name')} ×</button>}
          <select aria-label={t('accounts.platforms')} value={platform} onChange={e => change(view, e.target.value)}>
            <option value="">{t('dashboard.all_platforms')}</option>
            {platform && !platforms.some(p => p.id === platform) && <option value={platform}>{platformName(platform)}</option>}
            {platforms.map(p => <option key={p.id} value={p.id}>{p.name}</option>)}
          </select>
          {view === 'calls' && <select aria-label={t('accounts.models')} value={model} onChange={e => { setModel(e.target.value); setPage(0); setExpanded(''); }}>
            <option value="">{t('dashboard.all_models')}</option>
            {models.map(([row]) => <option key={modelId(row)} value={modelId(row)}>{row.model}{!platform && ` · ${platformName(row.platform_id)}`}</option>)}
          </select>}
          {view !== 'provider_usage' && <select aria-label={t('dashboard.period')} value={period} onChange={e => { setPeriod(e.target.value as Period); setPage(0); setExpanded(''); }}>
            {periods.map(value => <option key={value} value={value}>{t(`dashboard.range_${value}`)}</option>)}
          </select>}
        </div>
      </div>
      {historyError && <p role="status" className="hub-warning-banner">{t('dashboard.usage_unavailable')}</p>}
      <div hidden={view !== 'provider_usage'}>
        {keyError && <p role="status" className="hub-warning-banner">{t('dashboard.keys_unavailable')}</p>}
        {keyLoading && <p className="hub-empty">{t('common.loading')}</p>}
        {!keyLoading && !platforms.length && <div className="hub-empty">{t('dashboard.no_platforms_title')} <Link to="/accounts">{t('nav.accounts')}</Link></div>}
        <ProviderUsage platforms={platforms.filter(p => !platform || p.id === platform)} keys={keys} selected={key} select={id => change('provider_usage', platform, id)} showCalls={item => change('calls', item.platform_id, item.id)} stats={history?.per_platform ?? {}} count={count} copyAddress={proxyRunning ? prefix => void copy(`${base}/${prefix}/v1`) : undefined} />
      </div>
      {view !== 'provider_usage' && (filtered.length ? <>
        {view === 'calls' ? <RequestTable rows={filtered.slice(offset, offset + pageSize)} prices={prices} keys={keyMap} platformName={platformName} count={count} showModel={showModel} showKey={item => change('provider_usage', item.platform_id, item.id)} expanded={expanded} setExpanded={setExpanded} />
          : <ModelTable groups={groups.slice(offset, offset + pageSize)} prices={prices} platformName={platformName} count={count} showModel={showModel} editPrice={setEditing} />}
        <footer className="hub-footer">
          <span>{t('dashboard.results', { count: view === 'calls' ? filtered.length : groups.length })}</span>
          {view === 'calls' && <span className="hub-legend"><i />{t('dashboard.first')} <i />{t('dashboard.after_first')}</span>}
          {pages > 1 && <div className="hub-pages">
            <button className="hub-icon" type="button" aria-label={t('dashboard.previous')} disabled={currentPage === 0} onClick={() => { setPage(currentPage - 1); setExpanded(''); }}><ChevronLeft /></button>
            <span>{count(currentPage + 1)} / {count(pages)}</span>
            <button className="hub-icon" type="button" aria-label={t('dashboard.next')} disabled={currentPage + 1 >= pages} onClick={() => { setPage(currentPage + 1); setExpanded(''); }}><ChevronRight /></button>
          </div>}
        </footer>
      </> : <div className="hub-empty">
        <History size={21} />
        <span>{historyError ? t('dashboard.usage_unavailable') : history ? t('dashboard.no_calls') : isTauri() ? t('common.loading') : t('dashboard.no_calls')}</span>
        {(platform || model || key || period !== 'recent') && <button className="hub-text-action" type="button" onClick={() => { setPeriod('recent'); change(view); }}>{t('dashboard.clear_filters')}</button>}
      </div>)}
      <ModalDialog isOpen={confirmReset} onConfirm={reset} onCancel={() => setConfirmReset(false)} title={t('dashboard.reset_usage')} message={t('dashboard.confirm_reset_history')} isDestructive />
      {editing && <PriceDialog row={editing} platform={platformName(editing.platform_id)} rates={prices[modelId(editing)]} onClose={() => setEditing(null)} onSave={savePrice} />}
    </div>
  </div>;
}
