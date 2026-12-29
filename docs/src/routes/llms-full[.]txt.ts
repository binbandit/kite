import { createFileRoute } from '@tanstack/react-router';
import { serveMarkdown } from '@/lib/source';

export const Route = createFileRoute('/llms-full.txt')({
  server: { handlers: { GET: serveMarkdown } },
});
