export const SITE_URL = 'https://ox.hakula.xyz';
export const SITE_TITLE = 'oxide-code';
export const SITE_DESCRIPTION =
  'Minimal Rust core AI coding agent harness with external extension protocols.';
export const DOCS_DIR = '../docs';

export interface DirectorySection {
  readonly kind: 'directory';
  readonly label: string;
  readonly collapsed?: boolean;
  readonly directory: string;
}

export interface SlugSection {
  readonly kind: 'slugs';
  readonly label: string;
  readonly collapsed?: boolean;
  readonly slugs: readonly string[];
  readonly nested?: readonly DirectorySection[];
}

export type SidebarSection = DirectorySection | SlugSection;

export const SIDEBAR_SECTIONS: readonly SidebarSection[] = [
  {
    kind: 'slugs',
    label: 'Guides',
    slugs: ['guides/getting-started', 'guides/building-plugins', 'guides/nix'],
    nested: [
      {
        kind: 'directory',
        label: 'Comparison & Migration',
        collapsed: true,
        directory: 'guides/migrating',
      },
    ],
  },
  {
    kind: 'directory',
    label: 'Core Reference',
    directory: 'reference/core',
  },
  {
    kind: 'directory',
    label: 'TUI Reference',
    directory: 'reference/tui',
  },
  {
    kind: 'directory',
    label: 'Extensions',
    collapsed: true,
    directory: 'reference/extensions',
  },
  {
    kind: 'directory',
    label: 'Plugins',
    collapsed: true,
    directory: 'reference/plugins',
  },
  {
    kind: 'directory',
    label: 'Architecture',
    collapsed: true,
    directory: 'architecture',
  },
  {
    kind: 'slugs',
    label: 'Contributing',
    collapsed: true,
    slugs: ['conventions', 'testing'],
  },
];

type StarlightSidebarItem =
  | { slug: string }
  | { autogenerate: { directory: string } }
  | {
      label: string;
      collapsed?: boolean;
      items: StarlightSidebarItem[];
    };

export function buildStarlightSidebar(docsDir: string = DOCS_DIR): StarlightSidebarItem[] {
  return SIDEBAR_SECTIONS.map((section) => toStarlightGroup(section, docsDir));
}

function toStarlightGroup(section: SidebarSection, docsDir: string): StarlightSidebarItem {
  if (section.kind === 'directory') {
    return {
      label: section.label,
      ...(section.collapsed !== undefined ? { collapsed: section.collapsed } : {}),
      items: [{ autogenerate: { directory: `${docsDir}/${section.directory}` } }],
    };
  }

  const items: StarlightSidebarItem[] = section.slugs.map((slug) => ({ slug }));
  for (const child of section.nested ?? []) {
    items.push(toStarlightGroup(child, docsDir));
  }

  return {
    label: section.label,
    ...(section.collapsed !== undefined ? { collapsed: section.collapsed } : {}),
    items,
  };
}
