import { createFileRoute, notFound, rootRouteId } from '@tanstack/react-router';
import { createMiddleware } from '@tanstack/react-start';

/** The build only saves pages that answer with success. */
const answerOk = createMiddleware().server(async ({ next }) => {
  const result = await next();
  if (result.response.status !== 404) return result;
  return new Response(result.response.body, { headers: result.response.headers });
});

/**
 * Built to `404.html`, which GitHub Pages sends for any address it does not have. It has to be a real
 * "not found" page, so that the browser can take it over whatever the address is.
 */
export const Route = createFileRoute('/404')({
  beforeLoad: () => {
    throw notFound({ routeId: rootRouteId });
  },
  component: () => null,
  server: { middleware: [answerOk] },
});
