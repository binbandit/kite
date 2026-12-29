import { llms, loader } from 'fumadocs-core/source';
import { defineDocs } from 'fumadocs-mdx/macro';
import { docsRoute, siteUrl } from './shared';

const docs = defineDocs({
  dir: 'content/docs',
});

export const docsClient = docs.client();

export const source = loader(docs.toFumadocsSource(), {
  baseUrl: docsRoute,
});

// These files are read away from the site, so every link in them is a full address.
const docsLlms = llms(source, {
  renderUrl: (node) => siteUrl + node.url,
  renderPage: async (page) => `# ${page.data.title} (${siteUrl}${page.url})

${(await page.data.getText('processed')).replaceAll(`](${docsRoute}`, `](${siteUrl}${docsRoute}`)}`,
});

/** Answer a request for `llms.txt`, `llms-full.txt` or the Markdown copy of a page. */
export async function serveMarkdown({ request }: { request: Request }) {
  // The build asks for every address with a slash on the end.
  const path = new URL(request.url).pathname.slice(import.meta.env.BASE_URL.length - 1).replace(/\/$/, '');
  return (await docsLlms.serve(path)) ?? new Response(null, { status: 404 });
}
