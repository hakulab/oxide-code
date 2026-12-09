import path from 'node:path';

import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import catppuccin from '@catppuccin/starlight';
import tailwindcss from '@tailwindcss/vite';
import mermaid from 'astro-mermaid';
import { defineConfig } from 'astro/config';
import starlightLinksValidator from 'starlight-links-validator';

import { remarkRepoLinks } from './src/lib/remark-repo-links';

const REPO_URL = 'https://github.com/hakulab/oxide-code';
const BRANCH = 'main';
const DOCS_DIR = '../docs';
const REPO_ROOT = '..';

export default defineConfig({
  site: 'https://ox.hakula.xyz',
  output: 'static',

  integrations: [
    mermaid({
      autoTheme: true,
      enableLog: false,
    }),

    starlight({
      title: 'oxide-code',
      description: 'Minimal Rust core AI coding agent harness with external extension protocols.',

      editLink: {
        baseUrl: `${REPO_URL}/edit/${BRANCH}/website/`,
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
        starlightLinksValidator({
          exclude: ['/assets/**'],
        }),
      ],

      sidebar: [
        {
          label: 'Guides',
          items: [
            { slug: 'guides/getting-started' },
            { slug: 'guides/building-plugins' },
            { slug: 'guides/nix' },
          ],
        },

        {
          label: 'Core Reference',
          items: [
            { slug: 'reference/core/cli' },
            { slug: 'reference/core/configuration' },
            { slug: 'reference/core/models' },
            { slug: 'reference/core/sessions' },
            { slug: 'reference/core/compaction' },
            { slug: 'reference/core/steering' },
            { slug: 'reference/core/system-prompt' },
            { slug: 'reference/core/trust' },
            { slug: 'reference/core/performance' },
          ],
        },

        {
          label: 'TUI Reference',
          items: [
            { slug: 'reference/tui/tui' },
            { slug: 'reference/tui/commands' },
            { slug: 'reference/tui/keybindings' },
            { slug: 'reference/tui/themes' },
            { slug: 'reference/tui/statusline' },
          ],
        },

        {
          label: 'Extensions',
          items: [
            { slug: 'reference/extensions/plugin-protocol' },
            { slug: 'reference/extensions/hooks' },
            { slug: 'reference/extensions/skills' },
            { slug: 'reference/extensions/subagents' },
            { slug: 'reference/extensions/memory' },
            { slug: 'reference/extensions/acp' },
          ],
        },

        {
          label: 'Official Plugins',
          items: [
            { slug: 'reference/plugins' },
            { slug: 'reference/plugins/compaction' },
            { slug: 'reference/plugins/mcp' },
            { slug: 'reference/plugins/stats' },
            { slug: 'reference/plugins/statusline' },
          ],
        },

        {
          label: 'Architecture',
          items: [{ slug: 'architecture/overview' }],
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
        [
          remarkRepoLinks,
          {
            docsDir: DOCS_DIR,
            repoRoot: REPO_ROOT,
            repoUrl: REPO_URL,
            branch: BRANCH,
          },
        ],
      ],
    }),
  },

  vite: {
    plugins: [tailwindcss()],
    server: {
      fs: {
        allow: [path.resolve(REPO_ROOT)],
      },
    },
  },
});
