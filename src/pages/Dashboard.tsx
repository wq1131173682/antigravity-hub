import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router-dom';
import { listen } from '@tauri-apps/api/event';
import { Copy, Power, RefreshCw, RotateCcw } from 'lucide-react';
import ModalDialog from '../components/common/ModalDialog';
import { showToast } from '../components/common/ToastContainer';
import { usePlatformStore } from '../stores/usePlatformStore';
import { useConfigStore } from '../stores/useConfigStore';
import { getLanIp, getTokenStats, getTokenStatsByPlatform, resetTokenStats, type TokenStats } from '../services/platformService';
import { isTauri } from '../utils/env';

function Dashboard() {
  const { t, i18n } = useTranslation();
  const { platforms, proxyRunning, proxyPort, fetchPlatforms, fetchProxyStatus, startProxy, stopProxy } = usePlatformStore();
  const proxyHost = useConfigStore(state => state.config?.proxy_host || '127.0.0.1');
  const [toggling, setToggling] = useState(false);
  const [resetting, setResetting] = useState(false);
  const [confirmReset, setConfirmReset] = useState(false);
  const [lanIp, setLanIp] = useState('');
  const [stats, setStats] = useState<TokenStats | null>(null);
  const [usageError, setUsageError] = useState(false);
  const [platformStats, setPlatformStats] = useState<Record<string, TokenStats>>({});
  const format = new Intl.NumberFormat(i18n.resolvedLanguage);

  useEffect(() => {
    if (!isTauri()) return;
    void fetchPlatforms();
    void fetchProxyStatus();
    const interval = setInterval(fetchProxyStatus, 5000);
    return () => clearInterval(interval);
  }, [fetchPlatforms, fetchProxyStatus]);

  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    const subscription = listen<{ platformName: string; modelName: string }>('key-switched', ({ payload }) => {
      if (!disposed) showToast(`${payload.platformName} · ${payload.modelName} · ${t('dashboard.key_switched')}`, 'warning');
    });
    void subscription.catch(e => console.error('Failed to subscribe to key rotation:', e));
    return () => {
      disposed = true;
      void subscription.then(unlisten => unlisten(), () => {});
    };
  }, [t]);

  useEffect(() => {
    if (!isTauri() || resetting) return;
    let active = true;
    let pending = false;
    const refresh = async () => {
      if (pending) return;
      pending = true;
      try {
        const [total, byPlatform] = await Promise.all([getTokenStats(), getTokenStatsByPlatform()]);
        if (active) {
          setStats(total);
          setPlatformStats(byPlatform);
          setUsageError(false);
        }
      } catch {
        if (active) setUsageError(true);
      } finally {
        pending = false;
      }
    };
    void refresh();
    const interval = setInterval(refresh, 5000);
    return () => {
      active = false;
      clearInterval(interval);
    };
  }, [resetting]);

  useEffect(() => {
    if (proxyHost !== '0.0.0.0') return;
    let active = true;
    getLanIp().then(ip => { if (active) setLanIp(ip); }).catch(() => {});
    return () => { active = false; };
  }, [proxyHost]);

  const host = proxyHost === '0.0.0.0' ? (lanIp || '127.0.0.1') : proxyHost;
  const urlHost = host.includes(':') && !host.startsWith('[') ? `[${host}]` : host;
  const proxyUrl = `http://${urlHost}:${proxyPort}`;
  const unifiedUrl = `${proxyUrl}/v1`;

  const toggleProxy = async () => {
    setToggling(true);
    let timeout: ReturnType<typeof setTimeout> | undefined;
    try {
      if (proxyRunning) {
        await stopProxy();
      } else {
        await Promise.race([startProxy(), new Promise<never>((_, reject) => {
          timeout = setTimeout(() => reject(new Error(t('dashboard.start_timeout'))), 10000);
        })]);
      }
    } catch (e) {
      showToast(`${t('common.error')}: ${e}`, 'error');
    } finally {
      clearTimeout(timeout);
      setToggling(false);
      void fetchProxyStatus();
    }
  };

  const resetUsage = async () => {
    setConfirmReset(false);
    setResetting(true);
    try {
      await resetTokenStats();
      setStats(null);
      setPlatformStats({});
    } catch (e) {
      showToast(`${t('common.error')}: ${e}`, 'error');
    } finally {
      setResetting(false);
    }
  };

  const copy = async (url: string) => {
    try {
      await navigator.clipboard.writeText(url);
      showToast(t('common.copied'), 'success');
    } catch (e) {
      showToast(`${t('common.error')}: ${e}`, 'error');
    }
  };

  return (
    <div className="h-full overflow-y-auto">
      <div className="mx-auto max-w-5xl space-y-5 p-5 sm:p-8">
        <h1 className="text-xl font-semibold text-gray-900 dark:text-base-content">{t('nav.dashboard')}</h1>

        <section aria-label={t('dashboard.proxy_status')} className="rounded-xl border border-gray-200 bg-white p-4 dark:border-base-300 dark:bg-base-100 sm:p-5">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <h2 aria-live="polite" className="flex items-center gap-2 text-sm font-semibold text-gray-900 dark:text-base-content">
              <span aria-hidden="true" className={`h-2 w-2 rounded-full ${proxyRunning ? 'bg-green-500' : 'bg-gray-400'}`} />
              {proxyRunning ? t('dashboard.proxy_running').replace('{port}', String(proxyPort)) : t('dashboard.proxy_stopped')}
            </h2>
            <button className={`btn btn-sm ${proxyRunning ? 'btn-outline' : 'btn-primary'}`} onClick={toggleProxy} disabled={toggling}>
              {toggling ? <RefreshCw className="size-4 animate-spin" /> : <Power className="size-4" />}
              {proxyRunning ? t('dashboard.stop_proxy') : t('dashboard.start_proxy')}
            </button>
          </div>
          {proxyRunning && (
            <div className="mt-4 flex flex-wrap items-center gap-x-3 gap-y-2 text-sm">
              <span className="text-gray-500 dark:text-gray-400">{t('dashboard.unified_entry')}</span>
              <code className="select-all break-all rounded bg-gray-100 px-2 py-1 dark:bg-base-200">{unifiedUrl}</code>
              <button className="btn btn-ghost btn-square btn-xs" onClick={() => copy(unifiedUrl)} aria-label={t('common.copy')} title={t('common.copy')}>
                <Copy className="size-3.5" />
              </button>
            </div>
          )}
        </section>

        <section aria-labelledby="dashboard-local-usage" className="rounded-xl border border-gray-200 bg-white dark:border-base-300 dark:bg-base-100">
          <div className="flex flex-wrap items-center justify-between gap-3 px-4 pt-4 sm:px-5 sm:pt-5">
            <h2 id="dashboard-local-usage" className="text-sm font-semibold text-gray-900 dark:text-base-content">{t('dashboard.local_usage')}</h2>
            <button className="btn btn-ghost btn-xs" onClick={() => setConfirmReset(true)} disabled={resetting || !stats?.request_count}>
              <RotateCcw className="size-3.5" /> {t('dashboard.reset_usage')}
            </button>
          </div>
          {usageError && <p role="status" className="px-4 pt-2 text-xs text-gray-500 dark:text-gray-400 sm:px-5">{t('dashboard.usage_unavailable')}</p>}
          <dl className="grid grid-cols-2 gap-4 px-4 py-5 sm:px-5">
            {[
              [t('mini.requests'), stats?.request_count],
              [t('dashboard.total_tokens'), stats?.total_tokens],
            ].map(([label, count]) => (
              <div key={label}>
                <dt className="text-xs text-gray-500 dark:text-gray-400">{label}</dt>
                <dd className="mt-1 text-xl font-semibold tabular-nums text-gray-900 dark:text-base-content">{typeof count === 'number' ? format.format(count) : '—'}</dd>
              </div>
            ))}
          </dl>
          <div className="overflow-x-auto border-t border-gray-200 dark:border-base-300">
            {platforms.length ? (
              <table className="table table-sm">
                <thead>
                  <tr>
                    <th scope="col">{t('accounts.platforms')}</th>
                    <th scope="col" className="text-end">{t('mini.requests')}</th>
                    <th scope="col" className="text-end">{t('dashboard.total_tokens')}</th>
                  </tr>
                </thead>
                <tbody>
                  {platforms.map(platform => {
                    const usage = platformStats[platform.id];
                    const url = `${proxyUrl}/${platform.path_prefix}/v1`;
                    return (
                      <tr key={platform.id}>
                        <th scope="row" className="max-w-64 break-words font-medium">
                          <span>{platform.name}</span>
                          {proxyRunning && (
                            <button className="btn btn-ghost btn-square btn-xs ms-1" onClick={() => copy(url)} aria-label={`${t('common.copy')} ${url}`} title={url}>
                              <Copy className="size-3.5" />
                            </button>
                          )}
                        </th>
                        <td className="text-end tabular-nums">{stats ? format.format(usage?.request_count ?? 0) : '—'}</td>
                        <td className="text-end tabular-nums">{stats ? format.format(usage?.total_tokens ?? 0) : '—'}</td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            ) : <p className="px-4 py-3 text-sm text-gray-500 sm:px-5">{t('dashboard.no_platforms_title')}</p>}
          </div>
          <div className="border-t border-gray-200 px-4 py-3 text-sm dark:border-base-300 sm:px-5">
            <Link to="/accounts" className="font-medium text-blue-600 hover:underline dark:text-blue-400">{t('nav.accounts')}</Link>
          </div>
        </section>
        <ModalDialog
          isOpen={confirmReset}
          title={t('dashboard.reset_usage')}
          message={t('dashboard.confirm_reset_usage')}
          isDestructive
          onConfirm={resetUsage}
          onCancel={() => setConfirmReset(false)}
        />
      </div>
    </div>
  );
}

export default Dashboard;
