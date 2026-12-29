import { createFileRoute } from '@tanstack/react-router';
import { serveMarkdown } from '@/lib/source';

export const Route = createFileRoute('/{$}.md')({
  server: { handlers: { GET: serveMarkdown } },
});
