import { parseTranscript } from '@/lib/transcripts';

/** Shows a session with the symbols and colours `kt` prints. */
export function Terminal({ children }: { children: string }) {
  return (
    <div className="terminal not-prose">
      {parseTranscript(children).map(({ tone, text }, i) => (
        <div
          // biome-ignore lint/suspicious/noArrayIndexKey: a transcript never reorders
          key={i}
          className={`tone-${tone}`}
          style={{ animationDelay: `${i * 70}ms` }}
        >
          {text || '\u00a0'}
        </div>
      ))}
    </div>
  );
}
