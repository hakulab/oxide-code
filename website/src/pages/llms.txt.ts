import type { APIRoute } from 'astro';
import { getCollection, type CollectionEntry } from 'astro:content';

const SITE_TITLE = 'oxide-code';
const SITE_DESCRIPTION =
  'Minimal Rust core AI coding agent harness with external extension protocols.';
const FALLBACK_ORIGIN = 'https://ox.hakula.xyz';

interface DocSection {
  readonly title: string;
  readonly match: (id: string) => boolean;
}

const SECTIONS: readonly DocSection[] = [
  {
    title: 'Guides',
    match: (id) =>
      id.startsWith('guides/') && id !== 'guides/migrating' && !id.startsWith('guides/migrating/'),
  },
  {
    title: 'Comparison & Migration',
    match: (id) => id === 'guides/migrating' || id.startsWith('guides/migrating/'),
  },
  {
    title: 'Core Reference',
    match: (id) => id.startsWith('reference/core/'),
  },
  {
    title: 'TUI Reference',
    match: (id) => id.startsWith('reference/tui/'),
  },
  {
    title: 'Extensions',
    match: (id) => id.startsWith('reference/extensions/'),
  },
  {
    title: 'Plugins',
    match: (id) => id === 'reference/plugins' || id.startsWith('reference/plugins/'),
  },
  {
    title: 'Architecture',
    match: (id) => id.startsWith('architecture/'),
  },
  {
    title: 'Contributing',
    match: (id) => id === 'conventions' || id === 'testing',
  },
];

export const GET: APIRoute = async ({ site }) => {
  const origin = (site?.toString() ?? FALLBACK_ORIGIN).replace(/\/+$/, '');
  const docs = await getCollection('docs');

  const grouped = new Map<string, CollectionEntry<'docs'>[]>();
  for (const section of SECTIONS) {
    grouped.set(section.title, []);
  }
  const other: CollectionEntry<'docs'>[] = [];

  for (const entry of docs) {
    if (entry.id === 'index') {
      continue;
    }
    const section = SECTIONS.find((candidate) => candidate.match(entry.id));
    if (section) {
      grouped.get(section.title)?.push(entry);
    } else {
      other.push(entry);
    }
  }

  const lines: string[] = [`# ${SITE_TITLE}`, '', `> ${SITE_DESCRIPTION}`];

  for (const section of SECTIONS) {
    const entries = grouped.get(section.title);
    if (!entries || entries.length === 0) {
      continue;
    }
    appendSection(lines, section.title, entries, origin);
  }

  if (other.length > 0) {
    appendSection(lines, 'Other', other, origin);
  }

  return new Response(`${lines.join('\n')}\n`, {
    headers: {
      'Content-Type': 'text/plain; charset=utf-8',
    },
  });
};

function appendSection(
  lines: string[],
  title: string,
  entries: CollectionEntry<'docs'>[],
  origin: string,
): void {
  const sorted = [...entries].sort(compareDocs);
  lines.push('', `## ${title}`, '');
  for (const entry of sorted) {
    const url = formatDocUrl(origin, entry.id);
    const description = entry.data.description?.trim();
    lines.push(
      description
        ? `- [${entry.data.title}](${url}): ${description}`
        : `- [${entry.data.title}](${url})`,
    );
  }
}

function compareDocs(a: CollectionEntry<'docs'>, b: CollectionEntry<'docs'>): number {
  const orderA = a.data.sidebar.order ?? Number.MAX_SAFE_INTEGER;
  const orderB = b.data.sidebar.order ?? Number.MAX_SAFE_INTEGER;
  if (orderA !== orderB) {
    return orderA - orderB;
  }
  return a.data.title.localeCompare(b.data.title);
}

function formatDocUrl(origin: string, id: string): string {
  if (id === 'index') {
    return `${origin}/`;
  }
  if (id.endsWith('/index')) {
    return `${origin}/${id.slice(0, -'/index'.length)}/`;
  }
  return `${origin}/${id}/`;
}
