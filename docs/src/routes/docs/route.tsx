import { createFileRoute, Outlet } from '@tanstack/react-router';
import { useFumadocsLoader } from 'fumadocs-core/source/client';
import { DocsLayout } from 'fumadocs-ui/layouts/docs';
import { NavItem, NavSeparator } from '@/components/docs/nav';
import { loadDocs } from '@/lib/docs-data';
import { baseOptions } from '@/lib/layout.shared';

export const Route = createFileRoute('/docs')({
  component: Layout,
  loader: () => loadDocs(),
  // the same for every page, load it once
  staleTime: Infinity,
});

function Layout() {
  const { pageTree } = useFumadocsLoader(Route.useLoaderData());

  return (
    <DocsLayout
      {...baseOptions()}
      tree={pageTree}
      sidebar={{ collapsible: false, components: { Item: NavItem, Separator: NavSeparator } }}
    >
      <Outlet />
    </DocsLayout>
  );
}
