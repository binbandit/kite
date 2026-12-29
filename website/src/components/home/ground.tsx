import { Link } from '@tanstack/react-router';
import { useCopyButton } from 'fumadocs-ui/utils/use-copy-button';
import { repoUrl } from '@/lib/shared';

const install = `cargo install --locked --git ${repoUrl}`;

/** Where the page lands. The kite's line ends at the install command. */
export function Ground() {
  const [copied, copy] = useCopyButton(() => navigator.clipboard.writeText(install));

  return (
    <section className="ground" data-flight="ground" aria-labelledby="ground-title">
      <h2 id="ground-title">Your turn to fly.</h2>
      <div className="reel">
        <span className="grommet" data-line-anchor />
        <div className="reel-card">
          <code>{install}</code>
          <button type="button" onClick={copy}>
            {copied ? 'Copied' : 'Copy'}
          </button>
        </div>
      </div>
      <p>
        No Rust? <a href={`${repoUrl}/releases/latest`}>Download a build</a> for macOS, Linux or Windows. New
        here?{' '}
        <Link to="/docs/$" params={{ _splat: 'first-flight' }}>
          Take the first flight
        </Link>
        .
      </p>
      <footer>
        <span>Kite is open source.</span>
        <Link to="/docs/$" params={{ _splat: '' }}>
          Docs
        </Link>
        <a href={repoUrl}>GitHub</a>
        <a href={`${repoUrl}/issues`}>Report a problem</a>
      </footer>
    </section>
  );
}
