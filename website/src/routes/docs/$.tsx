import { createFileRoute, notFound } from '@tanstack/react-router';
import { createServerFn } from '@tanstack/react-start';
import { DocsBody, DocsPage, MarkdownCopyButton, ViewOptionsPopover } from 'fumadocs-ui/layouts/docs/page';
import { TOCPopover, TOCProvider } from 'fumadocs-ui/layouts/docs/page/slots/toc';
import { Suspense, use } from 'react';
import { PageTurn } from '@/components/docs/page-turn';
import { Sail } from '@/components/docs/sail';
import { StringToc } from '@/components/docs/string-toc';
import { useMDXComponents } from '@/components/mdx';
import { sectionOf } from '@/lib/sections';
import { appName, getPageImageUrl, repoUrl, siteUrl } from '@/lib/shared';
import { docsClient, source } from '@/lib/source';

const slots = { toc: { provider: TOCProvider, main: StringToc, popover: TOCPopover }, footer: PageTurn };

export const Route = createFileRoute('/docs/$')({
  component: Page,
  loader: async ({ params }) => {
    const slugs = params._splat?.split('/') ?? [];
    const data = await serverLoader({ data: slugs });
    await docsClient.getPage(data.path)?.preload();
    return data;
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
  }),
});

const serverLoader = createServerFn({
  method: 'GET',
})
  .validator((slugs: string[]) => slugs)
  .handler(async ({ data: slugs }) => {
    const page = source.getPage(slugs);
    if (!page) throw notFound();

    return {
      path: page.path,
      section: sectionOf(page.url),
      title: page.data.title,
      description: page.data.description,
      markdownUrl: `${page.url}.md`,
      imageUrl: getPageImageUrl(page).url,
    };
  });

function Content() {
  const { path, section, title, description, markdownUrl } = Route.useLoaderData();
  const page = docsClient.getPage(path);
  if (!page) throw new Error(`unknown page: ${path}`);

  const { toc } = use(page.load());
  const MDX = page.body;

  return (
    <DocsPage toc={toc} slots={slots} breadcrumb={{ enabled: false }}>
      <Sail section={section} title={title}>
        {description}
      </Sail>
      <div className="page-actions">
        <MarkdownCopyButton markdownUrl={markdownUrl} />
        <ViewOptionsPopover
          markdownUrl={markdownUrl}
          githubUrl={`${repoUrl}/blob/main/website/content/docs/${encodeURI(path)}`}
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
