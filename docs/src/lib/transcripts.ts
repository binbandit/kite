import type { Tone } from '@/stores/flight';

export interface TranscriptLine {
  tone: Tone | 'warn' | 'fail';
  text: string;
}

/** The symbols `kt` starts its lines with. */
const tones: Record<string, TranscriptLine['tone']> = {
  $: 'prompt',
  '✓': 'ok',
  '·': 'info',
  '!': 'warn',
  '✗': 'fail',
};

/** Read a transcript as it appears in a terminal. */
export const parseTranscript = (transcript: string) =>
  transcript
    .replace(/^\n+|\s+$/g, '')
    .split('\n')
    .map((line): TranscriptLine => {
      const tone = line[1] === ' ' ? tones[line[0]] : undefined;
      return tone ? { tone, text: line.slice(2) } : { tone: 'plain', text: line };
    });

export interface Mishap {
  id: string;
  title: string;
  outcome: string;
  transcript: string;
}

/** Copied from real runs of `kt` in a scratch repository, with the plan shortened. */
export const mishaps: Mishap[] = [
  {
    id: 'hook',
    title: 'A commit hook says no',
    outcome:
      'Kite puts every save back. Changes your formatter made stay in your files, ready for the next save.',
    transcript: `
$ kt land
· Plan: 7 saves → 3 commits
· …
· Rewrite history? [y/N]: y
✗ Git hook blocked the commit for \`feat(webhooks): verify and store Stripe events\`.

  eslint: src/webhooks/verify.ts 12:7 unused variable

The rewrite was undone. You are back on \`stripe-webhooks\` with every save intact.
Fix the problem above, then run \`kt land\` again.`,
  },
  {
    id: 'crash',
    title: 'The battery dies mid-land',
    outcome:
      'Kite writes down where it started before it touches history, so it can always find its way back.',
    transcript: `
$ kt
✗ A \`kt land\` was interrupted in this worktree. Run \`kt undo\` to recover its saves before doing anything else.
$ kt undo
✓ Recovered interrupted land - back on \`stripe-webhooks\` with every save intact`,
  },
  {
    id: 'colleague',
    title: 'Someone pushed to your branch',
    outcome:
      'Kite replaces its own old saves without asking. Anyone else’s work, it lists first and leaves alone unless you say so.',
    transcript: `
$ kt publish
! \`origin/stripe-webhooks\` has 1 commit that your branch does not:
     - fix: handle duplicate event ids
· Publishing will discard them from the remote. Continue? [y/N]: n
✗ Publish cancelled - \`origin/stripe-webhooks\` untouched. Run \`git fetch origin stripe-webhooks\` and reconcile if you want to keep those commits.`,
  },
  {
    id: 'offline',
    title: 'The AI is unreachable',
    outcome: 'Write one message yourself and land anyway, or leave it blank and nothing changes.',
    transcript: `
$ kt land
· AI unavailable
  Could not reach https://api.openai.com/v1/responses: error sending request: operation timed out
· One commit message (blank to abort): feat: accept Stripe webhooks
✓ Landed - review, then kt publish or kt pr`,
  },
  {
    id: 'regret',
    title: 'You change your mind',
    outcome:
      'Your saves come back, even on the remote if you had already published. Newer work there is never overwritten.',
    transcript: `
$ kt land -yp
· Plan: 7 saves → 3 commits
· …
✓ Landed
✓ Published stripe-webhooks
$ kt undo
✓ Restored pre-land saves
✓ Restored the saves on \`origin/stripe-webhooks\``,
  },
];
