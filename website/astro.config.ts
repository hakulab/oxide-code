import path from 'node:path';

import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import catppuccin from '@catppuccin/starlight';
import mermaid from 'astro-mermaid';
import { defineConfig } from 'astro/config';

import { rehypeKbd } from './src/lib/rehype-kbd';
import { rehypeTableScroll } from './src/lib/rehype-table-scroll';
import { remarkRepoLinks } from './src/lib/remark-repo-links';
import {
  buildStarlightSidebar,
  DOCS_DIR,
  SITE_DESCRIPTION,
  SITE_TITLE,
  SITE_URL,
} from './src/lib/site';

const REPO_URL = 'https://github.com/hakulab/oxide-code';
const REPO_DIR = path.resolve(import.meta.dirname, '..');
const DOCS_ROOT = path.resolve(import.meta.dirname, DOCS_DIR);

export default defineConfig({
  site: SITE_URL,

  integrations: [
    mermaid({
      autoTheme: true,
      enableLog: false,
    }),

    starlight({
      title: SITE_TITLE,
      description: SITE_DESCRIPTION,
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
      sidebar: buildStarlightSidebar(DOCS_DIR),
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
