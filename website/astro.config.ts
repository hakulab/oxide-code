import path from 'node:path';

import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import catppuccin from '@catppuccin/starlight';
import mermaid from 'astro-mermaid';
import { defineConfig } from 'astro/config';

import { rehypeKbd } from './src/lib/rehype-kbd';
import { rehypeTableScroll } from './src/lib/rehype-table-scroll';
import { remarkRepoLinks } from './src/lib/remark-repo-links';

const REPO_URL = 'https://github.com/hakulab/oxide-code';
const DOCS_DIR = '../docs';
const REPO_DIR = path.resolve(import.meta.dirname, '..');
const DOCS_ROOT = path.resolve(import.meta.dirname, DOCS_DIR);

export default defineConfig({
  site: 'https://ox.hakula.xyz',

  integrations: [
    mermaid({
      autoTheme: true,
      enableLog: false,
    }),

    starlight({
      title: 'oxide-code',
      description: 'Minimal Rust core AI coding agent harness with external extension protocols.',
      favicon: '/assets/icon.svg',

      logo: {
        dark: './src/assets/logo-dark.svg',
        light: './src/assets/logo-light.svg',
      },

      editLink: {
        baseUrl: `${REPO_URL}/edit/main/website/`,
      },

      social: [
        {
          icon: 'github',
          label: 'GitHub',
          href: REPO_URL,
        },
      ],

      customCss: ['./src/styles/global.css'],

      expressiveCode: {
        themes: ['catppuccin-mocha', 'catppuccin-latte'],
      },

      plugins: [
        catppuccin({
          dark: {
            flavor: 'mocha',
            accent: 'blue',
          },
          light: {
            flavor: 'latte',
            accent: 'blue',
          },
        }),
      ],

      // Starlight resolves `autogenerate.directory` against `entry.filePath`, which
      // `glob({ base: '../docs' })` records under `../docs/`.
      sidebar: [
        {
          label: 'Guides',
          items: [
            { slug: 'guides/getting-started' },
            { slug: 'guides/building-plugins' },
            { slug: 'guides/nix' },
            {
              label: 'Comparison & Migration',
              collapsed: true,
              items: [{ autogenerate: { directory: `${DOCS_DIR}/guides/migrating` } }],
            },
          ],
        },
        {
          label: 'Core Reference',
          items: [{ autogenerate: { directory: `${DOCS_DIR}/reference/core` } }],
        },
        {
          label: 'TUI Reference',
          items: [{ autogenerate: { directory: `${DOCS_DIR}/reference/tui` } }],
        },
        {
          label: 'Extensions',
          collapsed: true,
          items: [{ autogenerate: { directory: `${DOCS_DIR}/reference/extensions` } }],
        },
        {
          label: 'Plugins',
          collapsed: true,
          items: [{ autogenerate: { directory: `${DOCS_DIR}/reference/plugins` } }],
        },
        {
          label: 'Architecture',
          collapsed: true,
          items: [{ autogenerate: { directory: `${DOCS_DIR}/architecture` } }],
        },
        {
          label: 'Contributing',
          collapsed: true,
          items: [{ slug: 'conventions' }, { slug: 'testing' }],
        },
      ],
    }),
  ],

  markdown: {
    processor: unified({
      remarkPlugins: [
        [
          remarkRepoLinks,
          {
            docsDir: DOCS_ROOT,
            repoDir: REPO_DIR,
            repoUrl: REPO_URL,
            repoRef: 'main',
          },
        ],
      ],
      rehypePlugins: [rehypeKbd, rehypeTableScroll],
    }),
  },

  vite: {
    server: {
      fs: {
        allow: [REPO_DIR],
      },
    },
  },
});
