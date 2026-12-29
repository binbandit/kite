import { usePathname } from 'fumadocs-core/framework';
import { Link } from 'fumadocs-core/link';
import { useFooterItems } from 'fumadocs-ui/utils/use-footer-items';
import type { CSSProperties } from 'react';
import { sectionOf, sections } from '@/lib/sections';

/** Previous and next pages as pennants, each in the colour of where it leads. */
export function PageTurn() {
  const pages = useFooterItems();
  const pathname = usePathname().replace(/\/$/, '');
  const here = pages.findIndex((page) => page.url === pathname);
  if (here === -1) return null;

  return (
    <nav className="page-turn" aria-label="More pages">
      {(
        [
          ['previous', pages[here - 1]],
          ['next', pages[here + 1]],
        ] as const
      ).map(
        ([direction, page]) =>
          page && (
            <Link
              key={direction}
              href={page.url}
              className="ripstop"
              data-direction={direction}
              style={{ '--cloth': `var(--color-${sections[sectionOf(page.url)].cloth})` } as CSSProperties}
            >
              <span>{direction === 'next' ? 'Next' : 'Previous'}</span>
              {page.name}
            </Link>
          ),
      )}
    </nav>
  );
}
