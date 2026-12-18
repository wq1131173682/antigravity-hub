import { useId } from 'react';

interface BrandIconProps {
  size?: number;
  className?: string;
}

/**
 * Provider marks for the model cards.
 *
 * These used to come from `@lobehub/icons` (Gemini.Color / Claude.Color). That
 * package drags in antd + @lobehub/ui + antd-style + es-toolkit as peers at
 * module level; two small inline SVGs let us drop the whole chain.
 */

export function GeminiIcon({ size = 18, className }: BrandIconProps) {
  const id = useId();
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      className={className}
      aria-hidden="true"
      focusable="false"
    >
      <defs>
        <linearGradient id={id} x1="0" y1="24" x2="24" y2="0" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="#4285F4" />
          <stop offset="45%" stopColor="#9B72CB" />
          <stop offset="100%" stopColor="#D96570" />
        </linearGradient>
      </defs>
      <path
        d="M12 1.6c.62 5.83 4.57 9.78 10.4 10.4-5.83.62-9.78 4.57-10.4 10.4C11.38 16.57 7.43 12.62 1.6 12 7.43 11.38 11.38 7.43 12 1.6Z"
        fill={`url(#${id})`}
      />
    </svg>
  );
}

export function ClaudeIcon({ size = 18, className }: BrandIconProps) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      className={className}
      aria-hidden="true"
      focusable="false"
    >
      <g stroke="#D97757" strokeWidth="2.1" strokeLinecap="round">
        <path d="M12 2.2v19.6" />
        <path d="M2.2 12h19.6" />
        <path d="M5.1 5.1l13.8 13.8" />
        <path d="M18.9 5.1L5.1 18.9" />
        <path d="M12 6.2l4.1-3.7M12 6.2L7.9 2.5" strokeWidth="1.6" />
        <path d="M12 17.8l4.1 3.7M12 17.8l-4.1 3.7" strokeWidth="1.6" />
      </g>
    </svg>
  );
}
