import type { APIRoute } from 'astro';
import { getCollection } from 'astro:content';
import type { CollectionEntry } from 'astro:content';

import { SIDEBAR_SECTIONS, SITE_DESCRIPTION, SITE_TITLE, SITE_URL } from '../lib/site';
import type { DirectorySection, SidebarSection } from '../lib/site';

interface LlmsSection {
  readonly title: string;
  readonly slugs?: readonly string[];
  readonly match: (id: string) => boolean;
}

const SECTIONS: readonly LlmsSection[] = SIDEBAR_SECTIONS.flatMap(toLlmsSections);

export const GET: APIRoute = async ({ site }) => {
  const origin = (site?.toString() ?? SITE_URL).replace(/\/+$/, '');
  const docs = await getCollection(
    'docs',
    ({ data }) => import.meta.env.MODE !== 'production' || !data.draft,
  );

  const grouped = new Map<string, CollectionEntry<'docs'>[]>();
  for (const section of SECTIONS) {
    grouped.set(section.title, []);
  }
  const other: CollectionEntry<'docs'>[] = [];

  for (const entry of docs) {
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
    appendSection(lines, section.title, entries, origin, section.slugs);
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

function toLlmsSections(section: SidebarSection): LlmsSection[] {
  if (section.kind === 'directory') {
    return [directoryToLlmsSection(section)];
  }

  const slugSet = new Set(section.slugs);
  return [
    {
      title: section.label,
      slugs: section.slugs,
      match: (id) => slugSet.has(id),
    },
    ...(section.nested ?? []).map(directoryToLlmsSection),
  ];
}

function directoryToLlmsSection(section: DirectorySection): LlmsSection {
  const prefix = `${section.directory}/`;
  return {
    title: section.label,
    match: (id) => id === section.directory || id.startsWith(prefix),
  };
}

function appendSection(
  lines: string[],
  title: string,
  entries: readonly CollectionEntry<'docs'>[],
  origin: string,
  slugs?: readonly string[],
): void {
  const sorted = [...entries].sort((a, b) => compareDocs(a, b, slugs));
  lines.push('', `## ${title}`, '');
  for (const entry of sorted) {
    const url = `${origin}/${entry.id}/`;
    const description = entry.data.description?.trim();
    lines.push(
      description
        ? `- [${entry.data.title}](${url}): ${description}`
        : `- [${entry.data.title}](${url})`,
    );
  }
}

function compareDocs(
  a: CollectionEntry<'docs'>,
  b: CollectionEntry<'docs'>,
  slugs?: readonly string[],
): number {
  if (slugs) {
    const indexA = slugs.indexOf(a.id);
    const indexB = slugs.indexOf(b.id);
    if (indexA !== -1 && indexB !== -1 && indexA !== indexB) {
      return indexA - indexB;
    }
  }

  const orderA = a.data.sidebar.order ?? Number.MAX_SAFE_INTEGER;
  const orderB = b.data.sidebar.order ?? Number.MAX_SAFE_INTEGER;
  if (orderA !== orderB) {
    return orderA - orderB;
  }
  return a.data.title.localeCompare(b.data.title);
}
