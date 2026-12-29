import textFont from '@fontsource-variable/special-gothic/files/special-gothic-latin-wght-normal.woff2?inline';
import displayFont from '@fontsource/special-gothic-expanded-one/files/special-gothic-expanded-one-latin-400-normal.woff2?inline';
import { createFileRoute } from '@tanstack/react-router';
import { ImageResponse } from 'takumi-js/response';
import { palette } from '@/lib/palette';
import { panels, seams } from '@/lib/sail-art';
import { sectionOf, sections } from '@/lib/sections';
import { appName } from '@/lib/shared';
import { source } from '@/lib/source';

const decode = (dataUrl: string) => Buffer.from(dataUrl.slice(dataUrl.indexOf(',') + 1), 'base64');

const fonts = [
  { name: 'Display', data: decode(displayFont) },
  { name: 'Text', data: decode(textFont) },
];

export const Route = createFileRoute('/og/docs/$')({
  server: {
    handlers: {
      GET: ({ params }) => {
        const slugs = (params._splat?.split('/') ?? []).filter(Boolean).slice(0, -1);
        const page = source.getPage(slugs);
        if (!page) return new Response(undefined, { status: 404 });

        const { cloth, patches } = sections[sectionOf(page.url)];
        return new ImageResponse(
          <div
            style={{
              display: 'flex',
              width: '100%',
              height: '100%',
              color: palette.ink,
              backgroundColor: palette[cloth],
            }}
          >
            <svg
              width="440"
              height="630"
              viewBox="0 0 209.5 300"
              style={{ position: 'absolute', top: 0, right: 0 }}
              role="presentation"
            >
              {patches.map((patch, i) => (
                <path key={patch} fill={palette[patch]} d={panels[i]} />
              ))}
              {seams.map(({ line, stitches }) => (
                <g key={line} fill="none">
                  <path d={line} stroke={palette.ink} strokeWidth="14" />
                  <polyline points={stitches} stroke="#fff" strokeWidth="2.4" />
                </g>
              ))}
            </svg>
            <div
              style={{
                display: 'flex',
                flexDirection: 'column',
                justifyContent: 'space-between',
                width: 760,
                padding: '64px 0 60px 72px',
              }}
            >
              <div style={{ fontFamily: 'Display', fontSize: 40 }}>{appName}</div>
              <div style={{ display: 'flex', flexDirection: 'column', gap: 24 }}>
                <div style={{ fontFamily: 'Display', fontSize: 92, lineHeight: 0.98, letterSpacing: -3 }}>
                  {page.data.title}
                </div>
                <div style={{ fontFamily: 'Text', fontWeight: 500, fontSize: 36, lineHeight: 1.3 }}>
                  {page.data.description}
                </div>
              </div>
            </div>
          </div>,
          { width: 1200, height: 630, format: 'webp', fonts },
        );
      },
    },
  },
});
