import { useCallback, useSyncExternalStore } from 'react';

/** Below this the landing page is one column. `home.css` uses the same width. */
export const narrow = '(max-width: 52rem)';
export const reducedMotion = '(prefers-reduced-motion: reduce)';

export const matches = (query: string) => window.matchMedia(query).matches;

/** False on the server, so the page starts out wide and moving. */
export function useMedia(query: string) {
  const subscribe = useCallback(
    (onChange: () => void) => {
      const media = window.matchMedia(query);
      media.addEventListener('change', onChange);
      return () => media.removeEventListener('change', onChange);
    },
    [query],
  );
  return useSyncExternalStore(
    subscribe,
    () => matches(query),
    () => false,
  );
}
