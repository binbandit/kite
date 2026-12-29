import { createFileRoute } from '@tanstack/react-router';
import { readDocs } from '@/lib/docs-data';

export const Route = createFileRoute('/docs.json')({
  server: { handlers: { GET: async () => Response.json(await readDocs()) } },
});
