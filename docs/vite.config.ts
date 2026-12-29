import { globSync } from 'node:fs';
import tailwindcss from '@tailwindcss/vite';
import { tanstackStart } from '@tanstack/react-start/plugin/vite';
import react from '@vitejs/plugin-react';
import { fumadocsMdx } from 'fumadocs-mdx/vite';
import { defineConfig } from 'vite';
import { siteUrl } from './src/lib/shared.ts';

const docs = globSync('**/*.mdx', { cwd: 'content/docs' }).map((file) =>
  `/${file}`.replace(/(\/index)?\.mdx$/, ''),
);

/** Files that no page links to, so the build has to be told about them. It finds pages by following links. */
const files = [
  '/docs.json',
  '/search.json',
  '/llms.txt',
  '/llms-full.txt',
  ...docs.flatMap((page) => [`/docs${page}.md`, `/og/docs${page}/image.webp`]),
];

export default defineConfig({
  base: new URL(siteUrl).pathname.replace(/\/?$/, '/'),
  server: {
    port: 3000,
  },
  plugins: [
    fumadocsMdx(),
    tailwindcss(),
    tanstackStart({
      prerender: {
        enabled: true,
      },
      pages: [{ path: '/404', prerender: { outputPath: '/404.html' } }, ...files.map((path) => ({ path }))],
    }),
    react(),
  ],
  resolve: {
    tsconfigPaths: true,
    alias: {
      tslib: 'tslib/tslib.es6.js',
    },
  },
});
