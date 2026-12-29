import type { ReactNode } from 'react';
import { Bow } from '@/components/brand/bow';

export function Note({ careful = false, children }: { careful?: boolean; children: ReactNode }) {
  return (
    <aside className="note" data-careful={careful}>
      <Bow lot={careful ? 'flare' : 'marigold'} />
      <div>{children}</div>
    </aside>
  );
}
