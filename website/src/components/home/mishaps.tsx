import { type KeyboardEvent, useState } from 'react';
import { Terminal } from '@/components/terminal';
import { mishaps } from '@/lib/transcripts';

/** Ways a land can go wrong, each with what Kite really prints. */
export function Mishaps() {
  const [current, setCurrent] = useState(mishaps[0]);

  const onKeyDown = (event: KeyboardEvent) => {
    const step = { ArrowDown: 1, ArrowRight: 1, ArrowUp: -1, ArrowLeft: -1 }[event.key];
    if (!step) return;
    event.preventDefault();
    const next = mishaps[(mishaps.indexOf(current) + step + mishaps.length) % mishaps.length];
    setCurrent(next);
    document.getElementById(`tab-${next.id}`)?.focus();
  };

  return (
    <section className="mishaps" data-flight="break" aria-labelledby="mishaps-title">
      <div className="mishaps-intro">
        <h2 id="mishaps-title">Go on, crash it.</h2>
        <p>A tool that rewrites history has to survive a bad day. Pick one.</p>
      </div>
      <div
        className="mishaps-list"
        role="tablist"
        aria-label="What goes wrong"
        aria-orientation="vertical"
        onKeyDown={onKeyDown}
      >
        {mishaps.map((mishap) => (
          <button
            key={mishap.id}
            id={`tab-${mishap.id}`}
            type="button"
            role="tab"
            aria-selected={mishap === current}
            tabIndex={mishap === current ? 0 : -1}
            aria-controls="mishap"
            onClick={() => setCurrent(mishap)}
          >
            {mishap.title}
          </button>
        ))}
      </div>
      <div id="mishap" role="tabpanel" aria-labelledby={`tab-${current.id}`} className="mishap">
        <Terminal key={current.id}>{current.transcript}</Terminal>
        <p>{current.outcome}</p>
      </div>
    </section>
  );
}
