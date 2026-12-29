import type { BaseLayoutProps } from 'fumadocs-ui/layouts/shared';
import { NavTitle } from '@/components/docs/nav';
import { repoUrl } from './shared';

export const baseOptions = (): BaseLayoutProps => ({
  nav: { title: <NavTitle /> },
  githubUrl: repoUrl,
});
