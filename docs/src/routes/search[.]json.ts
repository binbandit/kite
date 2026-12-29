import { createFileRoute } from '@tanstack/react-router';
import { createFromSource } from 'fumadocs-core/search/server';
import { source } from '@/lib/source';

const server = createFromSource(source);

/** The whole search index. The browser downloads it when someone first searches. */
export const Route = createFileRoute('/search.json')({
  server: { handlers: { GET: () => server.staticGET() } },
});
