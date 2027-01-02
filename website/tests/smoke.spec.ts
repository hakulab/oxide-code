import type { Page } from '@playwright/test';
import { expect, test } from '@playwright/test';

test.describe('oxide-code docs smoke tests', () => {
  test('landing page renders hero demo and toggles theme', async ({ page }) => {
    const errors = collectPageErrors(page);

    await page.goto('/');
    await expect(page).toHaveTitle(/oxide-code/);

    const heroVideo = page.locator('video.hero-demo');
    await expect(heroVideo).toBeVisible();
    await expect(heroVideo).not.toHaveAttribute('autoplay', /.*/);
    await expect(heroVideo).toHaveAttribute('poster', '/assets/demo/ox-demo-poster.webp');
    await expect(heroVideo.locator('source')).toHaveAttribute('src', '/assets/demo/ox-demo.mp4');

    await page.emulateMedia({ reducedMotion: 'reduce' });
    await page.reload();
    await expect(heroVideo).toBeVisible();
    expect(await heroVideo.evaluate((el: HTMLVideoElement) => el.paused)).toBe(true);
    await page.emulateMedia({ reducedMotion: 'no-preference' });

    const mp4Response = await page.request.get('/assets/demo/ox-demo.mp4');
    expect(mp4Response.status()).toBe(200);
    expect(mp4Response.headers()['content-type']).toContain('video/mp4');
    expect((await mp4Response.body()).byteLength).toBeGreaterThan(0);

    const posterResponse = await page.request.get('/assets/demo/ox-demo-poster.webp');
    expect(posterResponse.status()).toBe(200);
    expect(posterResponse.headers()['content-type']).toContain('image/webp');
    expect((await posterResponse.body()).byteLength).toBeGreaterThan(0);

    const darkLogo = page.locator('a.site-title img[src*="logo-dark"]');
    const lightLogo = page.locator('a.site-title img[src*="logo-light"]');

    const themeSelect = page.locator('starlight-theme-select select').first();
    await expect(themeSelect).toHaveValue('auto');

    await themeSelect.selectOption('dark');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
    await expect(darkLogo).toBeVisible();
    await expect
      .poll(() =>
        darkLogo.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0),
      )
      .toBe(true);
    await expect(lightLogo).toBeHidden();

    await themeSelect.selectOption('light');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
    await expect(lightLogo).toBeVisible();
    await expect
      .poll(() =>
        lightLogo.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0),
      )
      .toBe(true);
    await expect(darkLogo).toBeHidden();

    expect(errors).toEqual([]);
  });

  test('pagefind search finds configuration docs', async ({ page }) => {
    await page.goto('/');

    const searchButton = page.locator('site-search button[data-open-modal]').first();
    await searchButton.click();

    const searchInput = page.locator('site-search input').first();
    await searchInput.fill('configuration');

    await expect(
      page.locator('site-search a[href*="reference/core/configuration"]').first(),
    ).toBeVisible({
      timeout: 10_000,
    });
  });

  test('getting-started and themes pages load with WebP previews, source links, and editUrl', async ({
    page,
  }) => {
    const errors = collectPageErrors(page);

    await page.goto('/guides/getting-started/');
    await expect(page.locator('h1')).toContainText('Getting Started');

    const sidebar = page.locator('nav[aria-label="Main"]');
    for (const href of [
      '/guides/getting-started/',
      '/reference/core/cli/',
      '/reference/tui/tui/',
    ]) {
      await expect(sidebar.locator(`a[href="${href}"]`)).toBeVisible();
    }

    for (const groupLabel of [
      'Comparison & Migration',
      'Extensions',
      'Plugins',
      'Architecture',
      'Contributing',
    ]) {
      const details = sidebar.locator('details', {
        has: page.locator(`> summary:has-text("${groupLabel}")`),
      });
      await expect(details).not.toHaveAttribute('open', /.*/);
    }

    for (const [groupLabel, links] of [
      ['Extensions', ['/reference/extensions/hooks/']],
      ['Plugins', ['/reference/plugins/', '/reference/plugins/protocol/']],
      ['Architecture', ['/architecture/overview/']],
    ] as const) {
      const summary = sidebar.locator('summary', { hasText: groupLabel }).first();
      await summary.click();
      for (const href of links) {
        await expect(sidebar.locator(`a[href="${href}"]`)).toBeVisible();
      }
    }

    await page.goto('/reference/tui/themes/');
    await expect(page.locator('h1')).toContainText('Themes');

    const themePreviews = page.locator('img[src^="/assets/themes/"]');
    await expect(themePreviews).toHaveCount(4);

    for (let i = 0; i < 4; i++) {
      const img = themePreviews.nth(i);
      await expect
        .poll(() => img.evaluate((el: HTMLImageElement) => el.complete && el.naturalWidth > 0))
        .toBe(true);
    }

    await expect(
      page
        .locator(
          'a[href="https://github.com/hakulab/oxide-code/blob/main/crates/ox-tui/themes/catppuccin-mocha.toml"]',
        )
        .first(),
    ).toBeVisible();

    await expect(
      page.locator(
        'a[href="https://github.com/hakulab/oxide-code/edit/main/docs/reference/tui/themes.md"]',
      ),
    ).toBeVisible();

    expect(errors).toEqual([]);
  });

  test('architecture overview renders Mermaid SVG across dark and light theme toggles', async ({
    page,
  }) => {
    const errors = collectPageErrors(page);

    await page.goto('/architecture/overview/');
    await expect(page.locator('h1')).toContainText('Architecture Overview');

    const expectRenderedMermaid = async () => {
      const svg = page.locator('pre.mermaid[data-processed="true"] svg').first();
      await expect(svg).toBeVisible({ timeout: 15_000 });
      await expect
        .poll(async () => {
          const box = await svg.boundingBox();
          return box ? Math.min(box.width, box.height) : 0;
        })
        .toBeGreaterThan(0);
    };

    await expectRenderedMermaid();

    const themeSelect = page.locator('starlight-theme-select select').first();
    for (const nextTheme of ['dark', 'light'] as const) {
      await themeSelect.selectOption(nextTheme);
      await expect(page.locator('html')).toHaveAttribute('data-theme', nextTheme);
      await expectRenderedMermaid();
    }

    expect(errors).toEqual([]);
  });

  test('official plugins page links directly to every workspace plugin GitHub README', async ({
    page,
  }) => {
    const errors = collectPageErrors(page);

    await page.goto('/reference/plugins/');
    await expect(page.locator('h1')).toHaveText('Official Plugins');

    for (const plugin of [
      'auth-openai',
      'compaction',
      'goal',
      'guard',
      'mcp',
      'schedule',
      'stats',
      'statusline',
      'tools',
    ] as const) {
      await expect(
        page.locator(
          `a[href="https://github.com/hakulab/oxide-code/blob/main/plugins/ox-plugin-${plugin}/README.md"]`,
        ),
      ).toBeVisible();
    }

    await expect(
      page.locator(
        'a[href="https://github.com/hakulab/oxide-code/edit/main/docs/reference/plugins/index.md"]',
      ),
    ).toBeVisible();

    expect(errors).toEqual([]);
  });

  test('docs tables fit desktop and scroll inside .table-scroll on narrow viewports without page overflow', async ({
    page,
  }) => {
    const inspectTables = () =>
      page.evaluate(() => {
        const wrappers = Array.from(
          document.querySelectorAll('.sl-markdown-content .table-scroll'),
        );
        return {
          hasPageOverflow: document.documentElement.scrollWidth > window.innerWidth,
          tableCount: document.querySelectorAll('.sl-markdown-content table').length,
          wrapperCount: wrappers.length,
          hasScrollableWrapper: wrappers.some((el) => el.scrollWidth > el.clientWidth),
        };
      });

    const tablePages = ['/reference/core/performance/', '/reference/core/cli/'] as const;
    const viewports = [
      {
        width: 1440,
        height: 900,
        expectScrollable: false,
      },
      {
        width: 390,
        height: 844,
        expectScrollable: true,
      },
    ] as const;

    for (const { width, height, expectScrollable } of viewports) {
      await page.setViewportSize({
        width,
        height,
      });
      for (const path of tablePages) {
        await page.goto(path);
        const layout = await inspectTables();
        expect(layout.hasPageOverflow).toBe(false);
        expect(layout.tableCount).toBeGreaterThan(0);
        expect(layout.wrapperCount).toBe(layout.tableCount);
        expect(layout.hasScrollableWrapper).toBe(expectScrollable);
      }
    }
  });

  test('keybindings and commands render tactile kbd chords across dark and light themes', async ({
    page,
  }) => {
    const errors = collectPageErrors(page);

    await page.goto('/reference/tui/keybindings/');
    await expect(page.locator('h2', { hasText: 'Essential Shortcuts' })).toBeVisible();

    const firstChord = page.locator('.sl-markdown-content .kbd-chord').first();
    await expect(firstChord).toBeVisible();
    await expect(firstChord.locator('kbd').first()).toBeVisible();
    await expect(firstChord.locator('.kbd-sep[aria-hidden="true"]').first()).toHaveText('+');

    const singleKbdMarginTop = await page
      .locator('.sl-markdown-content kbd', { hasText: /^Esc$/ })
      .first()
      .evaluate((el) => getComputedStyle(el).marginTop);
    expect(singleKbdMarginTop).toBe('0px');

    const themeSelect = page.locator('starlight-theme-select select').first();
    const kbdBackgrounds: Record<'dark' | 'light', string> = {
      dark: '',
      light: '',
    };
    for (const nextTheme of ['dark', 'light'] as const) {
      await themeSelect.selectOption(nextTheme);
      await expect(page.locator('html')).toHaveAttribute('data-theme', nextTheme);
      await expect(firstChord).toBeVisible();
      kbdBackgrounds[nextTheme] = await firstChord
        .locator('kbd')
        .first()
        .evaluate((el) => getComputedStyle(el).backgroundColor);
    }
    expect(kbdBackgrounds.dark).not.toBe(kbdBackgrounds.light);

    await page.goto('/reference/tui/commands/');
    for (const heading of [
      'Session & History',
      'Context & Model',
      'Modes & Inspection',
      'Workspace & UI',
    ]) {
      await expect(page.locator('h3', { hasText: heading })).toBeVisible();
    }
    await expect(page.locator('.sl-markdown-content .kbd-chord').first()).toBeVisible();

    expect(errors).toEqual([]);
  });

  test('llms.txt serves a structured Markdown docs index', async ({ page }) => {
    const response = await page.request.get('/llms.txt');
    expect(response.status()).toBe(200);
    expect(response.headers()['content-type']).toContain('text/plain');

    const body = await response.text();
    expect(body).toMatch(/^# oxide-code\n/);
    expect(body).not.toContain('\n## Other\n');
    expect(body).not.toMatch(/\/index\/?\)/);
    expect(body).toContain(
      '- [Getting Started](https://ox.hakula.xyz/guides/getting-started/): Install ox',
    );
    expect(body).toContain(
      '- [Official Plugins](https://ox.hakula.xyz/reference/plugins/): Shipped official plugins',
    );
    expect(body).toContain('https://ox.hakula.xyz/reference/core/cli/');
    expect(body).toContain('https://ox.hakula.xyz/reference/tui/keybindings/');
    expect(body).toContain('https://ox.hakula.xyz/reference/tui/commands/');
    expect(body.indexOf('/guides/getting-started/')).toBeLessThan(
      body.indexOf('/guides/building-plugins/'),
    );
  });
});

function collectPageErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on('console', (msg) => {
    if (msg.type() === 'error') {
      errors.push(msg.text());
    }
  });
  page.on('pageerror', (err) => errors.push(err.message));
  return errors;
}
