import { getAppVersion } from '../services/platformService';
import { useState, useEffect, useRef } from 'react';
import { Save, RefreshCw, Server, Globe, Shield, Download } from 'lucide-react';
import { request as invoke } from '../utils/request';
import { useConfigStore } from '../stores/useConfigStore';
import { showToast } from '../components/common/ToastContainer';
import { useTranslation } from 'react-i18next';
import { listen } from '@tauri-apps/api/event';
import { invoke as tauriInvoke } from '@tauri-apps/api/core';
import { checkForUpdates } from '../services/platformService';
import { LANGUAGES } from '../components/navbar/constants';

function Settings() {
  const { t, i18n } = useTranslation();
  const { config, loadConfig } = useConfigStore();

  // i18next may report a region-tagged tag ("zh-TW", "pt-BR"). Match it against
  // the shipped list by longest prefix so exactly one chip is ever highlighted.
  const currentLang = (() => {
    const tag = (i18n.resolvedLanguage || i18n.language || '').toLowerCase();
    const exact = LANGUAGES.find(l => l.code.toLowerCase() === tag);
    if (exact) return exact.code;
    const prefix = LANGUAGES
      .filter(l => tag.startsWith(l.code.toLowerCase()))
      .sort((a, b) => b.code.length - a.code.length)[0];
    if (prefix) return prefix.code;
    return LANGUAGES.find(l => tag.startsWith(l.code.split('-')[0].toLowerCase()))?.code;
  })();

  const [portInput, setPortInput] = useState('5343');
  const [hostInput, setHostInput] = useState('127.0.0.1');
  const [autoSwitch, setAutoSwitch] = useState(true);
  const [proxyUrlInput, setProxyUrlInput] = useState('');
  const [saving, setSaving] = useState(false);
  const [portError, setPortError] = useState('');
  const [checkingUpdate, setCheckingUpdate] = useState(false);
  const [updateStatus, setUpdateStatus] = useState<string | null>(null);
  const [appVersion, setAppVersion] = useState<string>('');
  const [installing, setInstalling] = useState(false);
  const [updateInfo, setUpdateInfo] = useState<{ version: string; current: string } | null>(null);
  const [updateRid, setUpdateRid] = useState<number | null>(null);
  const [downloadProgress, setDownloadProgress] = useState<{ chunk: number; total: number } | null>(null);
  const unlistenCheckRef = useRef<(() => void) | null>(null);
  const unlistenProgressRef = useRef<(() => void) | null>(null);

  useEffect(() => {
    if (config) {
      setPortInput(String(config.proxy_port ?? 5343));
      setHostInput(config.proxy_host ?? '127.0.0.1');
      setAutoSwitch(config.auto_switch ?? true);
      setProxyUrlInput(config.upstream_proxy_url ?? '');
    }
  }, [config]);

  useEffect(() => {
    loadConfig();
    getAppVersion().then(setAppVersion).catch(() => {});
  }, []);

  const handleCheckUpdate = async () => {
    setCheckingUpdate(true);
    setUpdateStatus(null);
    try {
      await checkForUpdates();
      setUpdateStatus(t('settings.update.checking'));
    } catch (e) {
      setCheckingUpdate(false);
      setUpdateStatus(`${t('settings.update.check_failed')}: ${e}`);
    }
  };

  useEffect(() => {
    let cancelled = false;
    const setupListener = async () => {
      const unlisten = await listen<{
        status: string;
        version?: string;
        current_version?: string;
        message?: string;
        rid?: number;
      }>('update:check_result', (event) => {
        if (cancelled) return;
        const data = event.payload;
        if (data.status === 'available') {
          const v = data.version ?? '?';
          const cv = data.current_version ?? '?';
          setUpdateInfo({ version: v, current: cv });
          if (data.rid !== undefined) setUpdateRid(data.rid);
          setUpdateStatus(`${t('settings.update.new_version')}: ${v} (${cv})`);
        } else if (data.status === 'up_to_date') {
          setUpdateRid(null);
          setUpdateStatus(t('settings.update.current'));
        } else if (data.status === 'error') {
          setUpdateRid(null);
          setUpdateStatus(`${t('settings.update.check_failed')}: ${data.message ?? ''}`);
        } else {
          setUpdateStatus(t('settings.update.check_completed'));
        }
        setCheckingUpdate(false);
      });
      // `listen` is async: if the page unmounted meanwhile, the cleanup already
      // ran against a null ref and the listener would leak.
      if (cancelled) { unlisten(); return; }
      unlistenCheckRef.current = unlisten;
    };
    setupListener();
    return () => {
      cancelled = true;
      if (unlistenCheckRef.current) {
        unlistenCheckRef.current();
        unlistenCheckRef.current = null;
      }
    };
  }, [t]);

  // Listen for download progress events
  useEffect(() => {
    let cancelled = false;
    const setupListeners = async () => {
      const unlistenProgress = await listen<{ chunk: number; total: number }>(
        'update:download_progress',
        (event) => {
          if (cancelled) return;
          setDownloadProgress({ chunk: event.payload.chunk, total: event.payload.total ?? 0 });
        },
      );
      const unlistenFinished = await listen('update:download_finished', () => {
        if (cancelled) return;
        setUpdateStatus(t('update_notification.downloading'));
      });
      const unlistenCompleted = await listen('update:install_completed', () => {
        if (cancelled) return;
        setInstalling(false);
        setUpdateStatus(t('update_notification.restarting'));
      });
      const unlistenFailed = await listen<{ message?: string }>('update:install_failed', (event) => {
        if (cancelled) return;
        setInstalling(false);
        setUpdateStatus(`${t('settings.update.install_failed')}: ${event.payload.message ?? ''}`);
      });
      if (cancelled) {
        // Unmounted while the listeners were being registered — drop them all.
        unlistenProgress();
        unlistenFinished();
        unlistenCompleted();
        unlistenFailed();
        return;
      }
      unlistenProgressRef.current = () => {
        unlistenProgress();
        unlistenFinished();
        unlistenCompleted();
        unlistenFailed();
      };
    };
    setupListeners();
    return () => {
      cancelled = true;
      if (unlistenProgressRef.current) {
        unlistenProgressRef.current();
        unlistenProgressRef.current = null;
      }
    };
  }, [t]);

  const handleInstallUpdate = async () => {
    if (updateRid === null) return;
    setInstalling(true);
    setUpdateStatus(null);
    try {
      await tauriInvoke('install_update', { rid: updateRid });
      setUpdateStatus(t('update_notification.downloading'));
    } catch (e) {
      setUpdateStatus(`${t('settings.update.install_failed')}: ${e}`);
      setInstalling(false);
    }
  };

  const handleSave = async () => {
    const portNum = parseInt(portInput);
    if (isNaN(portNum) || portNum < 1024 || portNum > 65535) {
      setPortError(t('settings.proxy.port_invalid'));
      return;
    }
    setPortError('');

    setSaving(true);
    try {
      // Save port
      const confirmedPort = await invoke<number>('set_proxy_port', { port: portNum });
      setPortInput(String(confirmedPort));

      // Save host
      await invoke('set_proxy_host', { host: hostInput });

      // Save upstream proxy URL
      await invoke('set_upstream_proxy_url', { proxyUrl: proxyUrlInput.trim() || null });

      // Save auto-switch (persisted to gui_config.json, what the proxy reads)
      await invoke('set_auto_switch_cmd', { enabled: autoSwitch });

      // Load updated config from backend
      loadConfig();
      showToast(t('common.success'), 'success');
    } catch (e) {
      showToast(`${t('common.error')}: ${e}`, 'error');
    } finally {
      setSaving(false);
    }
  };

  const handleLanguageChange = (lang: string) => {
    i18n.changeLanguage(lang);
  };

  // Locale-independent failure check: the status is composed from these two
  // localized labels, and the old `includes('失败') || includes('failed')`
  // matched only zh/en — every other language rendered failures green.
  const updateFailed = updateStatus !== null && (
    updateStatus.startsWith(t('settings.update.check_failed')) ||
    updateStatus.startsWith(t('settings.update.install_failed'))
  );

  return (
    <div className="h-full w-full overflow-y-auto">
      <div className="p-5 space-y-4 max-w-3xl mx-auto">
        <h1 className="text-2xl font-bold text-gray-900 dark:text-base-content">
          {t('settings.title')}
        </h1>

        {/* Proxy Settings */}
        <div className="bg-white dark:bg-base-100 rounded-xl p-5 shadow-sm border border-gray-200 dark:border-base-300">
          <div className="flex items-center gap-2 mb-4">
            <Server className="w-4 h-4 text-blue-500" />
            <h2 className="font-semibold text-gray-900 dark:text-base-content">
              {t('settings.proxy.title')}
            </h2>
          </div>
          <div className="space-y-4">
            {/* Proxy Host */}
            <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
              <div>
                <label className="text-sm text-gray-600 dark:text-gray-400">代理地址 / Host</label>
                <p className="text-xs text-gray-500 mt-0.5">监听地址，修改后重启代理生效</p>
              </div>
              <div className="flex flex-col items-end gap-1">
                <input
                  type="text"
                  className="w-full sm:w-36 px-3 py-1.5 text-sm border rounded-lg bg-white dark:bg-base-200 text-gray-900 dark:text-base-content focus:outline-none focus:ring-2 focus:ring-blue-500 border-gray-200 dark:border-base-300 font-mono"
                  value={hostInput}
                  onChange={(e) => { setHostInput(e.target.value); }}
                  placeholder="127.0.0.1"
                />
              </div>
            </div>

            {/* Proxy Port */}
            <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
              <div>
                <label className="text-sm text-gray-600 dark:text-gray-400">{t('settings.proxy.port')}</label>
                <p className="text-xs text-gray-500 mt-0.5">{t('settings.proxy.port_desc')}</p>
              </div>
              <div className="flex flex-col items-end gap-1">
                <input
                  type="number"
                  className={`w-full sm:w-28 px-3 py-1.5 text-sm border rounded-lg bg-white dark:bg-base-200 text-gray-900 dark:text-base-content focus:outline-none focus:ring-2 focus:ring-blue-500 ${
                    portError ? 'border-red-400 dark:border-red-500' : 'border-gray-200 dark:border-base-300'
                  }`}
                  value={portInput}
                  onChange={(e) => { setPortInput(e.target.value); setPortError(''); }}
                />
                {portError && <p className="text-xs text-red-500">{portError}</p>}
              </div>
            </div>

            {/* Auto Switch Keys */}
            <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
              <div>
                <label className="text-sm text-gray-600 dark:text-gray-400">{t('settings.proxy.auto_switch')}</label>
                <p className="text-xs text-gray-500 mt-0.5">{t('settings.proxy.auto_switch_desc')}</p>
              </div>
              <label className="relative inline-flex items-center cursor-pointer">
                <input
                  type="checkbox"
                  className="sr-only peer"
                  checked={autoSwitch}
                  onChange={(e) => setAutoSwitch(e.target.checked)}
                />
                <div className="w-9 h-5 bg-gray-200 dark:bg-base-300 peer-focus:outline-none peer-focus:ring-2 peer-focus:ring-blue-300 rounded-full peer peer-checked:after:translate-x-full rtl:peer-checked:after:-translate-x-full peer-checked:after:border-white after:content-[''] after:absolute after:top-[2px] after:start-[2px] after:bg-white after:border-gray-300 after:border after:rounded-full after:h-4 after:w-4 after:transition-transform peer-checked:bg-blue-500" />
              </label>
            </div>
          </div>
        </div>

        {/* Upstream Proxy Settings */}
        <div className="bg-white dark:bg-base-100 rounded-xl p-5 shadow-sm border border-gray-200 dark:border-base-300">
          <div className="flex items-center gap-2 mb-4">
            <Shield className="w-4 h-4 text-green-500" />
            <h2 className="font-semibold text-gray-900 dark:text-base-content">
              上游代理 / Upstream Proxy
            </h2>
          </div>
          <div className="space-y-4">
            {/* Upstream Proxy URL */}
            <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
              <div>
                <label className="text-sm text-gray-600 dark:text-gray-400">代理地址 / Proxy URL</label>
                <p className="text-xs text-gray-500 mt-0.5">
                  代理服务器发出的请求通过此地址转发。留空则直连，不需要重启代理，保存后立即生效
                </p>
              </div>
              <div className="flex flex-col items-end gap-1">
                <input
                  type="text"
                  className="w-full sm:w-52 px-3 py-1.5 text-sm border rounded-lg bg-white dark:bg-base-200 text-gray-900 dark:text-base-content focus:outline-none focus:ring-2 focus:ring-blue-500 border-gray-200 dark:border-base-300 font-mono"
                  value={proxyUrlInput}
                  onChange={(e) => { setProxyUrlInput(e.target.value); }}
                  placeholder="http://127.0.0.1:7890"
                />
              </div>
            </div>
          </div>
        </div>

        {/* Language Settings */}
        <div className="bg-white dark:bg-base-100 rounded-xl p-5 shadow-sm border border-gray-200 dark:border-base-300">
          <div className="flex items-center gap-2 mb-4">
            <Globe className="w-4 h-4 text-gray-500" />
            <h2 className="font-semibold text-gray-900 dark:text-base-content">
              {t('settings.general.language')}
            </h2>
          </div>
          {/* All 12 shipped locales. This used to offer only 中文/English even
              though the app ships 12 translations and LANGUAGES lists them. */}
          <div className="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-4 gap-2">
            {LANGUAGES.map(lang => {
              const active = currentLang === lang.code;
              return (
                <button
                  key={lang.code}
                  className={`flex items-center justify-between gap-2 px-3 py-2 text-sm rounded-lg border transition-colors ${
                    active
                      ? 'bg-blue-50 dark:bg-blue-900/20 border-blue-200 dark:border-blue-800 text-blue-700 dark:text-blue-300'
                      : 'bg-white dark:bg-base-200 border-gray-200 dark:border-base-300 text-gray-600 dark:text-gray-400 hover:border-gray-300 dark:hover:border-base-100'
                  }`}
                  onClick={() => handleLanguageChange(lang.code)}
                  aria-pressed={active}
                >
                  <span className="truncate">{lang.label}</span>
                  <span className="font-mono text-[11px] opacity-60 shrink-0">{lang.short}</span>
                </button>
              );
            })}
          </div>
        </div>

        {/* Reload Config */}
        <div className="bg-white dark:bg-base-100 rounded-xl p-5 shadow-sm border border-gray-200 dark:border-base-300">
          <div className="flex gap-2">
            <button
              className="px-4 py-2 bg-gray-100 dark:bg-base-300 text-gray-700 dark:text-gray-300 text-sm rounded-lg hover:bg-gray-200 dark:hover:bg-base-200 transition-colors flex items-center gap-1.5"
              onClick={loadConfig}
            >
              <RefreshCw className="w-3.5 h-3.5" />
              {t('common.refresh')}
            </button>
          </div>
        </div>

        {/* Check for Updates */}
        <div className="bg-white dark:bg-base-100 rounded-xl p-5 shadow-sm border border-gray-200 dark:border-base-300">
          <div className="flex items-center justify-between">
            <div>
              <h2 className="font-semibold text-gray-900 dark:text-base-content">
                {t('settings.update.title')}
              </h2>
              <p className="text-sm text-gray-500 dark:text-gray-400 mt-1">
                {t('settings.update.description')}
              </p>
            </div>
            <div className="flex gap-2">
              <button
                className="px-4 py-2 bg-blue-500 text-white text-sm font-medium rounded-lg hover:bg-blue-600 transition-colors flex items-center gap-1.5 shadow-sm disabled:opacity-50 disabled:cursor-not-allowed"
                onClick={handleCheckUpdate}
                disabled={checkingUpdate || installing}
              >
                {checkingUpdate ? (
                  <RefreshCw className="w-3.5 h-3.5 animate-spin" />
                ) : (
                  <Download className="w-3.5 h-3.5" />
                )}
                {checkingUpdate ? t('settings.update.checking') : t('settings.update.check')}
              </button>
              {updateInfo && !installing && (
                <button
                  className="px-4 py-2 bg-green-600 text-white text-sm font-medium rounded-lg hover:bg-green-700 transition-colors flex items-center gap-1.5 shadow-sm"
                  onClick={handleInstallUpdate}
                >
                  {t('settings.update.install')}
                </button>
              )}
              {installing && (
                <span className="px-4 py-2 text-sm text-green-600 dark:text-green-400">
                  {t('settings.update.installing')}
                </span>
              )}
            </div>
          </div>
          {updateStatus && (
            <p className={`text-sm mt-3 ${updateFailed ? 'text-red-500' : 'text-green-600 dark:text-green-400'}`}>
              {updateStatus}
            </p>
          )}
          {installing && downloadProgress && downloadProgress.total > 0 && (
            <div className="mt-3">
              <div className="flex justify-between text-xs text-gray-500 dark:text-gray-400 mb-1">
                <span>{t('update_notification.downloading')}</span>
                <span>{Math.round((downloadProgress.chunk / downloadProgress.total) * 100)}%</span>
              </div>
              <div className="w-full bg-gray-200 dark:bg-gray-700 rounded-full h-2 overflow-hidden">
                {/* DESIGN §3: scale a full-width fill with transform, never
                    transition `width` — that reflows on every progress tick. */}
                <div
                  className="bg-blue-500 h-2 rounded-full origin-left transition-transform duration-300"
                  style={{ transform: `scaleX(${downloadProgress.chunk / downloadProgress.total})` }}
                />
              </div>
            </div>
          )}
        </div>

        {/* App Info */}
        <div className="bg-white dark:bg-base-100 rounded-xl p-5 shadow-sm border border-gray-200 dark:border-base-300">
          <h2 className="font-semibold text-gray-900 dark:text-base-content mb-3">
            {t('settings.about.title')}
          </h2>
          <div className="text-sm text-gray-500 dark:text-gray-400 space-y-1">
            <p>{t('settings.about.version')}: {appVersion || '?'}</p>
            <p className="text-xs text-gray-500">{t('settings.update.auto_desc')}</p>
          </div>
        </div>

        {/* Save Button */}
        <div className="flex justify-end">
          <button
            className={`px-5 py-2 bg-blue-500 text-white text-sm font-medium rounded-lg hover:bg-blue-600 transition-colors flex items-center gap-1.5 shadow-sm ${
              saving ? 'opacity-70 cursor-not-allowed' : ''
            }`}
            onClick={handleSave}
            disabled={saving}
          >
            <Save className="w-3.5 h-3.5" />
            {saving ? t('common.saving') : t('common.save')}
          </button>
        </div>
      </div>
    </div>
  );
}

export default Settings;
