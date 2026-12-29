import type { CSSProperties, ReactNode } from 'react';
import { panels, seams } from '@/lib/sail-art';
import { type Section, sections } from '@/lib/sections';

/** The heading of a page: a close-up of the kite, where its panels meet. */
export function Sail({
  section,
  title,
  children,
}: {
  section: Section;
  title: string;
  children?: ReactNode;
}) {
  const { cloth, patches } = sections[section];

  return (
    <header className="sail" style={{ '--cloth': `var(--color-${cloth})` } as CSSProperties}>
      <div className="sail-text">
        <h1>{title}</h1>
        {children && <p>{children}</p>}
      </div>
      <svg viewBox="0 0 340 300" preserveAspectRatio="xMinYMid slice" aria-hidden>
        {patches.map((patch, i) => (
          <path key={patch} fill={`var(--color-${patch})`} d={panels[i]} />
        ))}
        <rect width="100%" height="100%" fill="url(#weave)" clipPath="url(#panels)" />
        <defs>
          <clipPath id="panels">
            <path d="M74-20H400v400H-9z" />
          </clipPath>
          <pattern id="weave" width="11" height="11" patternUnits="userSpaceOnUse">
            <path d="M0 .5h11M.5 0v11" stroke="var(--color-ink)" strokeOpacity=".09" />
          </pattern>
        </defs>
        {seams.map(({ line, stitches }) => (
          <g key={line} fill="none">
            <path d={line} stroke="var(--color-ink)" strokeWidth="14" />
            <polyline points={stitches} stroke="#fff" strokeWidth="2.4" />
          </g>
        ))}
      </svg>
    </header>
  );
}
