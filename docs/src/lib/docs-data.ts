import { createIsomorphicFn } from '@tanstack/react-start';
import { getPageImageUrl } from './shared';
import { source } from './source';

/** The sidebar, and what each page needs besides its body. */
export const readDocs = async () => ({
  pageTree: await source.serializePageTree(source.getPageTree()),
  pages: Object.fromEntries(
    source.getPages().map((page) => [
      page.url,
      {
        url: page.url,
        path: page.path,
        title: page.data.title,
        description: page.data.description,
        imageUrl: getPageImageUrl(page).url,
      },
    ]),
  ),
});

type Docs = Awaited<ReturnType<typeof readDocs>>;

/** GitHub Pages has no server to ask, so the build writes the answer to `docs.json` for the browser. */
export const loadDocs = createIsomorphicFn()
  .server(readDocs)
  .client(async (): Promise<Docs> => {
    const response = await fetch(`${import.meta.env.BASE_URL}docs.json`);
    if (!response.ok) throw new Error(`Could not load the docs: ${response.status}`);
    return response.json();
  });
