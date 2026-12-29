import { type FormEvent, useRef, useState } from 'react';
import { useFlight } from '@/stores/flight';

const commands = ['kt', 'kt land', 'kt undo'];
const answers = ['y', 'n'];

/** A small working model of Kite. The kite's tail shows the history it builds. */
export function Prompt() {
  const { log, plan, run } = useFlight();
  const [typed, setTyped] = useState('');
  const input = useRef<HTMLInputElement>(null);

  const submit = (event: FormEvent) => {
    event.preventDefault();
    run(typed);
    setTyped('');
  };

  return (
    <div className="prompt-wrap">
      <span className="grommet" data-line-anchor />
      <div className="prompt" data-asking={plan !== null}>
        <div className="prompt-log" role="log" aria-label="Demo terminal output">
          {log.slice(plan ? -(plan.length + 2) : -8).map((line) => (
            <div key={line.id} className={`tone-${line.tone}`}>
              {line.text}
            </div>
          ))}
        </div>
        <form onSubmit={submit}>
          <label htmlFor="demo" className={plan ? 'text-[#7fd6ff]' : 'text-marigold'}>
            {plan ? '· Rewrite history? [y/N]:' : '$'}
          </label>
          <input
            ref={input}
            id="demo"
            value={typed}
            onChange={(event) => setTyped(event.target.value)}
            placeholder={plan ? '' : 'type kt, or use the buttons'}
            className="placeholder:text-white/55"
            autoComplete="off"
            autoCapitalize="none"
            spellCheck={false}
          />
        </form>
        <div className="prompt-keys">
          {/* Keyed by place, so the button you pressed keeps the focus when its label changes. */}
          {(plan ? answers : commands).map((command, i) => (
            <button key={i} type="button" onClick={() => run(command)}>
              {command}
            </button>
          ))}
        </div>
      </div>
    </div>
  );
}
