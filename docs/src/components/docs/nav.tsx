import { usePathname } from 'fumadocs-core/framework';
import type * as PageTree from 'fumadocs-core/page-tree';
import { SidebarItem } from 'fumadocs-ui/components/sidebar/base';
import type { CSSProperties } from 'react';
import { Bow } from '@/components/brand/bow';
import { Mark } from '@/components/brand/mark';
import { sectionOf, sections } from '@/lib/sections';
import { appName } from '@/lib/shared';

export function NavTitle() {
  return (
    <span className="nav-title">
      <Mark />
      {appName}
    </span>
  );
}

/** Passed on to TanStack's link, which otherwise marks the parents of the current page as current too. */
const linkOptions = { activeOptions: { exact: true } };

/** A page tied into the kite's tail. The page you are on flies as a flag. */
export function NavItem({ item }: { item: PageTree.Item }) {
  const { cloth } = sections[sectionOf(item.url)];
  const active = usePathname().replace(/\/$/, '') === item.url;

  return (
    <SidebarItem
      href={item.url}
      active={active}
      {...linkOptions}
      className="nav-item"
      style={{ '--lot': `var(--color-${cloth === 'sky' ? 'cloud' : cloth})` } as CSSProperties}
    >
      <Bow lot={cloth === 'sky' ? 'cloud' : cloth} />
      <span>{item.name}</span>
    </SidebarItem>
  );
}

export function NavSeparator({ item }: { item: PageTree.Separator }) {
  return <p className="nav-separator">{item.name}</p>;
}
