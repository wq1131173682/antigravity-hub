import { useTranslation } from 'react-i18next';

const labels: Record<string, string> = {
  data: 'data',
  usage: 'usage',
  daily: 'daily',
  monthly: 'monthly',
  used: 'used',
  used_quota: 'used',
  remaining: 'remaining',
  remaining_quota: 'remaining',
  remain_quota: 'remaining',
  limit: 'limit',
  quota: 'quota',
  total_quota: 'quota',
  balance: 'balance',
  currency: 'currency',
  request_count: 'requests',
  total_requests: 'requests',
  requests: 'requests',
  input_tokens: 'input_tokens',
  prompt_tokens: 'input_tokens',
  output_tokens: 'output_tokens',
  completion_tokens: 'output_tokens',
  total_tokens: 'total_tokens',
  reset_at: 'reset_at',
  expires_at: 'expires_at',
};

function UsageFields({ value }: { value: unknown }) {
  const { t, i18n } = useTranslation();
  const number = new Intl.NumberFormat(i18n.resolvedLanguage, { maximumSignificantDigits: 17 });

  const isGroup = (entry: unknown): entry is object => entry !== null && typeof entry === 'object';
  const render = (entry: unknown): React.ReactNode => {
    if (!isGroup(entry)) {
      return entry == null || entry === ''
        ? '—'
        : typeof entry === 'number' ? number.format(entry) : String(entry);
    }
    const fields: [string, unknown][] = Object.entries(entry);
    if (!fields.length) return <p className="text-gray-500">{t('upstream_usage.empty')}</p>;

    // Provider schemas vary. Preserve nested scopes so counters with the
    // same name (e.g. daily and monthly remaining) don't get merged.
    const rows = fields.filter(([, item]) => !isGroup(item));
    const groups = fields.filter(([, item]) => isGroup(item));
    const label = (key: string) => {
      if (Array.isArray(entry)) return `#${Number(key) + 1}`;
      const name = key.replace(/([a-z])([A-Z])/g, '$1_$2').toLowerCase();
      return Object.prototype.hasOwnProperty.call(labels, name)
        ? t(`upstream_usage.${labels[name]}`)
        : key.replace(/([a-z])([A-Z])/g, '$1 $2').replace(/_/g, ' ');
    };
    return (
      <div className="space-y-2">
        {rows.length > 0 && (
          <dl className="grid grid-cols-[minmax(0,1fr)_minmax(0,1fr)] gap-x-4 gap-y-2 rounded-lg bg-gray-50 p-3 dark:bg-base-200">
            {rows.map(([key, item]) => (
              <div key={key} className="contents">
                <dt className="break-words text-gray-600 dark:text-gray-400" title={key}>{label(key)}</dt>
                <dd className="select-text break-words text-end font-medium tabular-nums">{render(item)}</dd>
              </div>
            ))}
          </dl>
        )}
        {groups.map(([key, item]) => (
          <div key={key} className="space-y-1 border-s border-gray-200 ps-3 dark:border-base-300">
            <p className="break-words font-medium" title={key}>{label(key)}</p>
            {render(item)}
          </div>
        ))}
      </div>
    );
  };

  return <div className="max-h-72 overflow-auto">{value == null || value === '' ? t('upstream_usage.empty') : render(value)}</div>;
}

export function UsagePayload({ value }: { value: unknown }) {
  const { t } = useTranslation();
  return <>
    <UsageFields value={value} />
    <details className="mt-2">
      <summary className="cursor-pointer text-gray-600 dark:text-gray-400">{t('upstream_usage.raw_json')}</summary>
      <pre className="mt-1 max-h-48 select-text overflow-auto rounded bg-base-200 p-2">{JSON.stringify(value, null, 2)}</pre>
    </details>
  </>;
}
