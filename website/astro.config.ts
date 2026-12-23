import path from 'node:path';

import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import catppuccin from '@catppuccin/starlight';
import mermaid from 'astro-mermaid';
import { defineConfig } from 'astro/config';

import { rehypeTableScroll } from './src/lib/rehype-table-scroll';
import { remarkRepoLinks } from './src/lib/remark-repo-links';

const REPO_URL = 'https://github.com/hakulab/oxide-code';
const DOCS_DIR = '../docs';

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
        light: './src/assets/logo-light.svg',
        dark: './src/assets/logo-dark.svg',
        alt: 'oxide-code',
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
          dark: { flavor: 'mocha', accent: 'blue' },
          light: { flavor: 'latte', accent: 'blue' },
        }),
      ],

      // Starlight resolves `autogenerate.directory` against `entry.filePath`, which `glob({ base: '../docs' })`
      // records under `../docs/`.
      sidebar: [
        {
          label: 'Guides',
          items: [
            { slug: 'guides/getting-started' },
            { slug: 'guides/building-plugins' },
            { slug: 'guides/nix' },
            {
              label: 'Comparison & Migration',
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
          items: [{ autogenerate: { directory: `${DOCS_DIR}/reference/extensions` } }],
        },
        {
          label: 'Plugins',
          items: [{ autogenerate: { directory: `${DOCS_DIR}/reference/plugins` } }],
        },
        {
          label: 'Architecture',
          items: [{ autogenerate: { directory: `${DOCS_DIR}/architecture` } }],
        },
        {
          label: 'Contributing',
          items: [{ slug: 'conventions' }, { slug: 'testing' }],
        },
      ],
    }),
  ],

  markdown: {
    processor: unified({
      remarkPlugins: [
        [remarkRepoLinks, { docsDir: DOCS_DIR, repoDir: '..', repoUrl: REPO_URL, repoRef: 'main' }],
      ],
      rehypePlugins: [rehypeTableScroll],
    }),
  },

  vite: {
    server: {
      fs: {
        allow: [path.resolve('..')],
      },
    },
  },
});
