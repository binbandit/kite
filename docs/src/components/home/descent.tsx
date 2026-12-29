import { useRef } from 'react';
import { Bow } from '@/components/brand/bow';
import { useProgress } from '@/lib/use-progress';

const stops = [
  { command: 'kt', title: 'Save', body: 'Anything you have not saved yet goes in first.', lot: 'flare' },
  {
    command: 'kt land',
    title: 'Land',
    body: 'Saves become commits, and your commit hooks run.',
    lot: 'marigold',
  },
  {
    command: 'kt publish',
    title: 'Publish',
    body: 'One push. It is only forced when it has to be.',
    lot: 'pink',
  },
  {
    command: 'kt pr',
    title: 'Open the pull request',
    body: 'Drafted from the diff and your own template.',
    lot: 'cloud',
  },
  {
    command: '--babysit',
    title: 'See it merged',
    body: 'An agent answers reviews until it is in, then closes.',
    lot: 'marigold',
  },
] as const;

/** `kt ship`, drawn as the approach to a landing. */
export function Descent() {
  const section = useRef<HTMLElement>(null);

  useProgress(section, (p) => section.current?.style.setProperty('--flown', String(p)));

  return (
    <section ref={section} className="descent" data-flight="ship" aria-labelledby="descent-title">
      <div className="descent-intro">
        <h2 id="descent-title">Or do it all at once.</h2>
        <p>
          <code>kt ship</code> runs the whole descent and stops at the first problem. Add{' '}
          <code>--babysit</code> and Claude Code or Codex stays with the pull request until it merges.
        </p>
      </div>
      <ol className="descent-path">
        {stops.map(({ command, title, body, lot }) => (
          <li key={command}>
            <Bow lot={lot} />
            {command === '--babysit' && <span data-line-anchor className="descent-end" />}
            <h3>{title}</h3>
            <code>{command}</code>
            <p>{body}</p>
          </li>
        ))}
      </ol>
    </section>
  );
}
