# Kite docs

The landing page and docs for Kite, built with [Fumadocs](https://fumadocs.dev) and TanStack Start.

```bash
bun install
bun run dev      # http://localhost:3000/kite/
bun run build    # writes the site to dist/client
bun run types:check && bun run lint
```

`bun run format` formats everything except the `.mdx` pages, where it would damage the terminal transcripts.

## Publishing

A push to `main` that touches this folder publishes it to <https://binbandit.github.io/kite/>, through
`.github/workflows/docs.yml`. Pull requests build it without publishing.

GitHub Pages only serves files, so everything has to exist when the build ends: pages, search index,
social images and Markdown copies. `vite.config.ts` lists the ones that no page links to. To move the site
to another address, change `siteUrl` in `src/lib/shared.ts`.

## Where things are

- `content/docs`: the documentation. `meta.json` in each folder sets the order.
- `src/components/home`: the landing page, one file per section.
- `src/components/docs`: the docs sidebar, page headings, diagrams and practice prompt.
- `src/scene`: the 3D sky, field and kite.
- `src/stores/flight.ts`: the working model of Kite behind the practice prompts.

## How the design works

The kite's tail is your Git history. Small bows are saves and large ones are commits. A bow's colour is
the commit it lands in, on the kite, in the flags and in the diagrams, so never use those colours for
anything else in a picture of history. Colours live in `src/lib/palette.ts` and are mirrored in
`src/styles/app.css`.

Each section of the page has a `data-flight` name with a matching pose in `src/scene/poses.ts`. The kite's
line is tied to that section's `[data-line-anchor]`.

Terminal output on the site is copied from real runs of `kt`. Run the command again when its output changes.
