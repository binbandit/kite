import { createRootRoute, HeadContent, Outlet, Scripts } from '@tanstack/react-router';
import { RootProvider } from 'fumadocs-ui/provider/tanstack';
import { lazy } from 'react';
import { appName, siteUrl, summary, tagline } from '@/lib/shared';
import appCss from '@/styles/app.css?url';

const SearchDialog = lazy(() => import('@/components/search'));

export const Route = createRootRoute({
  head: () => ({
    meta: [
      {
        charSet: 'utf-8',
      },
      {
        name: 'viewport',
        content: 'width=device-width, initial-scale=1',
      },
      { title: `${appName}: ${tagline}` },
      { name: 'description', content: summary },
      { property: 'og:site_name', content: appName },
      { property: 'og:image', content: `${siteUrl}/og.jpg` },
      { name: 'twitter:card', content: 'summary_large_image' },
      { name: 'theme-color', content: '#0f50cc' },
    ],
    links: [
      { rel: 'stylesheet', href: appCss },
      { rel: 'icon', type: 'image/svg+xml', href: `${import.meta.env.BASE_URL}favicon.svg` },
    ],
  }),
  component: RootComponent,
});

function RootComponent() {
  return (
    <html lang="en" suppressHydrationWarning>
      <head>
        <HeadContent />
      </head>
      <body className="flex flex-col min-h-screen">
        <RootProvider search={{ SearchDialog }}>
          <Outlet />
        </RootProvider>
        <Scripts />
      </body>
    </html>
  );
}
