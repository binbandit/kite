import defaultMdxComponents from 'fumadocs-ui/mdx';
import type { MDXComponents } from 'mdx/types';
import { GranularityDiagram, LandDiagram } from './docs/diagrams';
import { Note } from './docs/note';
import { Practice } from './docs/practice';
import { Terminal } from './terminal';

export function getMDXComponents(components?: MDXComponents) {
  return {
    ...defaultMdxComponents,
    GranularityDiagram,
    LandDiagram,
    Note,
    Practice,
    Terminal,
    ...components,
  } satisfies MDXComponents;
}

export const useMDXComponents = getMDXComponents;

declare global {
  type MDXProvidedComponents = ReturnType<typeof getMDXComponents>;
}
