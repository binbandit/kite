import { Link } from '@tanstack/react-router';
import { ThemeSwitch } from 'fumadocs-ui/layouts/shared/slots/theme-switch';
import { Mark } from '@/components/brand/mark';
import { appName, repoUrl } from '@/lib/shared';

export function HomeNav() {
  return (
    <header className="home-nav">
      <Link to="/" className="me-auto flex items-center gap-2.5 text-xl font-semibold no-underline!">
        <Mark className="h-9 rotate-[14deg]" />
        {appName}
      </Link>
      <Link to="/docs/$" params={{ _splat: '' }}>
        Docs
      </Link>
      <a href={repoUrl}>GitHub</a>
      <ThemeSwitch />
    </header>
  );
}
