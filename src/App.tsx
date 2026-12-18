import { createBrowserRouter, RouterProvider } from 'react-router-dom';
import Layout from './components/layout/Layout';
import Dashboard from './pages/Dashboard';
import Accounts from './pages/Accounts';
import Settings from './pages/Settings';
import ThemeManager from './components/common/ThemeManager';
import { useEffect } from 'react';
import { useTranslation } from 'react-i18next';

const router = createBrowserRouter([
  {
    path: '/',
    element: <Layout />,
    children: [
      { index: true, element: <Dashboard /> },
      { path: 'accounts', element: <Accounts /> },
      { path: 'settings', element: <Settings /> },
    ],
  },
]);

function App() {
  const { i18n } = useTranslation();

  // Config loading lives in ThemeManager (which also re-shows the window once
  // the config is in). Calling `loadConfig()` here too meant two `load_config`
  // IPC round-trips — and two gui_config.json reads — on every startup.

  // Keep <html dir> in sync with the active language. Arabic is the only RTL
  // locale, and App.css keys its RTL font / `rtl:` variants off [dir="rtl"].
  // This listens to i18next instead of reading config once: the previous
  // version read `config.language` on mount (before the async loadConfig had
  // returned, so it was always null) and never ran again — the Settings
  // language switch left `dir` at `ltr` for good.
  useEffect(() => {
    const applyDir = (lang: string) => {
      document.documentElement.dir = lang.toLowerCase().startsWith('ar') ? 'rtl' : 'ltr';
    };
    applyDir(i18n.resolvedLanguage || i18n.language || 'en');
    i18n.on('languageChanged', applyDir);
    return () => { i18n.off('languageChanged', applyDir); };
  }, [i18n]);

  return (
    <>
      <ThemeManager />
      <RouterProvider router={router} />
    </>
  );
}

export default App;