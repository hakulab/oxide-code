import path from 'node:path';

import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import catppuccin from '@catppuccin/starlight';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'astro/config';
import starlightLinksValidator from 'starlight-links-validator';

import { docsAssetsIntegration } from './src/lib/docs-assets-integration';
import { remarkMermaid } from './src/lib/remark-mermaid';
import { remarkRepoLinks } from './src/lib/remark-repo-links';
import { SITE_CONFIG } from './src/site.config';

export default defineConfig({
  site: 'https://ox.hakula.xyz',
  output: 'static',

  integrations: [
    starlight({
      title: 'oxide-code',
      description: 'Minimal Rust core AI coding agent harness with external extension protocols.',

      social: [
        {
          icon: 'github',
          label: 'GitHub',
          href: SITE_CONFIG.repoUrl,
        },
      ],

      customCss: ['./src/styles/global.css'],

      components: {
        Head: './src/components/Head.astro',
        ThemeSelect: './src/components/ThemeToggle.astro',
      },

      expressiveCode: {
        themes: ['catppuccin-mocha', 'catppuccin-latte'],
        styleOverrides: {
          codeBackground: 'var(--sl-color-bg-nav)',
          borderColor: 'var(--sl-color-hairline)',
          borderRadius: '0.5rem',
        },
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
            { slug: 'reference/extensions/mcp-plugin' },
            { slug: 'reference/extensions/hooks' },
            { slug: 'reference/extensions/skills' },
            { slug: 'reference/extensions/subagents' },
            { slug: 'reference/extensions/memory' },
            { slug: 'reference/extensions/acp' },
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

    docsAssetsIntegration({
      assetsDir: SITE_CONFIG.assetsDir,
    }),
  ],

  markdown: {
    processor: unified({
      remarkPlugins: [
        [
          remarkRepoLinks,
          {
            docsDir: SITE_CONFIG.docsDir,
            repoRoot: SITE_CONFIG.repoRoot,
            repoUrl: SITE_CONFIG.repoUrl,
            branch: SITE_CONFIG.branch,
          },
        ],
        remarkMermaid,
      ],
    }),
  },

  vite: {
    plugins: [tailwindcss()],
    server: {
      fs: {
        allow: [path.resolve(SITE_CONFIG.repoRoot)],
      },
    },
  },
});
