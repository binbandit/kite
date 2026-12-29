import { createGetUrl } from 'fumadocs-core/source';

export const appName = 'Kite';
export const tagline = 'Fly messy. Land clean.';
export const summary =
  'Kite is a command line tool for Git. Save constantly while you work, then land those saves as commits someone can review.';
/** Social images need a full address. Set VITE_SITE_URL when building for a real domain. */
export const siteUrl: string = import.meta.env.VITE_SITE_URL ?? '';
export const docsRoute = '/docs';
export const docsImageRoute = '/og/docs';
export const repoUrl = 'https://github.com/binbandit/kite';

const getImageUrl = createGetUrl(docsImageRoute);

export function getPageImageUrl(page: { slugs: string[]; locale?: string }) {
  const segments = [...page.slugs, 'image.webp'];

  return { segments, url: getImageUrl(segments, page.locale) };
}
