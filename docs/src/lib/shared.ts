import { createGetUrl } from 'fumadocs-core/source';

export const appName = 'Kite';
export const tagline = 'Fly messy. Land clean.';
export const summary =
  'Kite is a command line tool for Git. Save constantly while you work, then land those saves as commits someone can review.';
/** The public address. Its path is the base path of the whole site, so moving the site only means changing this. */
export const siteUrl = 'https://binbandit.github.io/kite';
export const docsRoute = '/docs';
export const docsImageRoute = '/og/docs';
export const repoUrl = 'https://github.com/binbandit/kite';

const getImageUrl = createGetUrl(docsImageRoute);

export function getPageImageUrl(page: { slugs: string[]; locale?: string }) {
  const segments = [...page.slugs, 'image.webp'];

  return { segments, url: getImageUrl(segments, page.locale) };
}
