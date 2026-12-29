import { TOCScrollArea, useActiveAnchor, useTOCItems } from 'fumadocs-ui/components/toc';
import { useLayoutEffect, useRef, useState } from 'react';
import { Mark } from '@/components/brand/mark';

/** The headings of a page along a string. A small kite rides to the one being read. */
export function StringToc() {
  const items = useTOCItems();
  const active = useActiveAnchor();
  const list = useRef<HTMLUListElement>(null);
  const [height, setHeight] = useState<number>();

  useLayoutEffect(() => {
    const link =
      list.current?.querySelector<HTMLElement>('[data-active="true"]') ?? list.current?.querySelector('a');
    setHeight(link ? link.offsetTop + link.offsetHeight / 2 : undefined);
    // oxlint-disable-next-line react/exhaustive-effect-dependencies -- measure again when the headings change
  }, [active, items]);

  if (items.length === 0)
    return <div id="nd-toc-placeholder" className="hidden xl:layout:[--fd-toc-width:268px]" />;

  return (
    <nav id="nd-toc" className="string-toc xl:layout:[--fd-toc-width:268px]" aria-labelledby="toc-title">
      <h2 id="toc-title">On this page</h2>
      <TOCScrollArea>
        <ul ref={list}>
          {height !== undefined && (
            <Mark className="string-kite" style={{ transform: `translateY(${height}px)` }} />
          )}
          {items.map(({ url, title, depth }) => (
            <li key={url} data-depth={depth}>
              <a href={url} data-active={url === `#${active}`}>
                {title}
              </a>
            </li>
          ))}
        </ul>
      </TOCScrollArea>
    </nav>
  );
}
