import { createFileRoute, notFound } from '@tanstack/react-router';
import { DocsBody, DocsPage, MarkdownCopyButton, ViewOptionsPopover } from 'fumadocs-ui/layouts/docs/page';
import { TOCPopover, TOCProvider } from 'fumadocs-ui/layouts/docs/page/slots/toc';
import { Suspense, use } from 'react';
import { PageTurn } from '@/components/docs/page-turn';
import { Sail } from '@/components/docs/sail';
import { StringToc } from '@/components/docs/string-toc';
import { useMDXComponents } from '@/components/mdx';
import { sectionOf } from '@/lib/sections';
import { appName, docsRoute, repoUrl, siteUrl } from '@/lib/shared';
import { docsClient } from '@/lib/source';

const slots = { toc: { provider: TOCProvider, main: StringToc, popover: TOCPopover }, footer: PageTurn };

export const Route = createFileRoute('/docs/$')({
  component: Page,
  loader: async ({ params, parentMatchPromise }) => {
    const { loaderData: docs } = await parentMatchPromise;
    const page = docs?.pages[`${docsRoute}/${params._splat ?? ''}`.replace(/\/$/, '')];
    if (!page) throw notFound();
    await docsClient.getPage(page.path)?.preload();
    return page;
  },
  head: ({ loaderData }) => ({
    meta: loaderData
      ? [
          { title: `${loaderData.title} | ${appName}` },
          { name: 'description', content: loaderData.description },
          { property: 'og:title', content: loaderData.title },
          { property: 'og:description', content: loaderData.description },
          { property: 'og:image', content: siteUrl + loaderData.imageUrl },
        ]
      : [],
    links: loaderData
      ? [{ rel: 'alternate', type: 'text/markdown', href: `${siteUrl}${loaderData.url}.md` }]
      : [],
  }),
});

function Content() {
  const { url, path, title, description } = Route.useLoaderData();
  const page = docsClient.getPage(path);
  if (!page) throw new Error(`unknown page: ${path}`);

  const { toc } = use(page.load());
  const MDX = page.body;

  return (
    <DocsPage toc={toc} slots={slots} breadcrumb={{ enabled: false }}>
      <Sail section={sectionOf(url)} title={title}>
        {description}
      </Sail>
      <div className="page-actions">
        <MarkdownCopyButton markdownUrl={`${url}.md`} />
        <ViewOptionsPopover
          markdownUrl={`${url}.md`}
          githubUrl={`${repoUrl}/blob/main/docs/content/docs/${encodeURI(path)}`}
        />
      </div>
      <DocsBody>
        <MDX components={useMDXComponents()} />
      </DocsBody>
    </DocsPage>
  );
}

function Page() {
  return (
    <Suspense>
      <Content />
    </Suspense>
  );
}
