import { useSyncExternalStore } from 'react';

/** Below this the landing page is one column. `home.css` uses the same width. */
const query = '(max-width: 52rem)';

export const isNarrow = () => window.matchMedia(query).matches;

function subscribe(onChange: () => void) {
  const media = window.matchMedia(query);
  media.addEventListener('change', onChange);
  return () => media.removeEventListener('change', onChange);
}

export const useNarrow = () => useSyncExternalStore(subscribe, isNarrow, () => false);
