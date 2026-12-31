import type { Page } from '@playwright/test';
import { expect, test } from '@playwright/test';

test.describe('oxide-code docs smoke tests', () => {
  test('landing page renders hero demo and toggles theme', async ({ page }) => {
    const errors = collectPageErrors(page);

    await page.goto('/');
    await expect(page).toHaveTitle(/oxide-code/);

    const heroVideo = page.locator('video.hero-demo');
    await expect(heroVideo).toBeVisible();
    await expect(heroVideo).toHaveAttribute('poster', '/assets/demo/ox-demo-poster.webp');
    await expect(heroVideo.locator('source')).toHaveAttribute('src', '/assets/demo/ox-demo.mp4');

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
    await expect(themeSelect).toHaveValue('dark');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
    await expect(darkLogo).toBeVisible();
    await expect
      .poll(() =>
        darkLogo.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0),
      )
      .toBe(true);
    await expect(lightLogo).toBeHidden();

    await themeSelect.selectOption('light');
    await expect(themeSelect).toHaveValue('light');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
    await expect(lightLogo).toBeVisible();
    await expect
      .poll(() =>
        lightLogo.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0),
      )
      .toBe(true);
    await expect(darkLogo).toBeHidden();

    await themeSelect.selectOption('auto');
    await expect(themeSelect).toHaveValue('auto');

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

    for (const href of [
      '/guides/getting-started/',
      '/reference/core/cli/',
      '/reference/tui/tui/',
      '/reference/extensions/hooks/',
      '/reference/plugins/',
      '/reference/plugins/protocol/',
      '/architecture/overview/',
    ]) {
      await expect(page.locator(`nav[aria-label="Main"] a[href="${href}"]`)).toBeVisible();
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
      await expect(themeSelect).toHaveValue(nextTheme);
      await expect(page.locator('html')).toHaveAttribute('data-theme', nextTheme);
      await expectRenderedMermaid();
    }

    await themeSelect.selectOption('auto');
    await expect(themeSelect).toHaveValue('auto');
    await expectRenderedMermaid();

    await expect(
      page.locator(
        'a[href="https://github.com/hakulab/oxide-code/edit/main/docs/architecture/overview.md"]',
      ),
    ).toBeVisible();

    expect(errors).toEqual([]);
  });

  test('official plugins page links directly to every workspace plugin GitHub README', async ({
    page,
  }) => {
    const errors = collectPageErrors(page);

    await page.goto('/reference/plugins/');
    await expect(page.locator('h1')).toHaveCount(1);
    await expect(page.locator('h1')).toHaveText('Official Plugins');

    for (const plugin of ['compaction', 'guard', 'mcp', 'stats', 'statusline', 'tools'] as const) {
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

    await page.setViewportSize({
      width: 1440,
      height: 900,
    });
    for (const path of ['/reference/core/performance/', '/guides/migrating/']) {
      await page.goto(path);
      const layout = await inspectTables();
      expect(layout.hasPageOverflow).toBe(false);
      expect(layout.wrapperCount).toBe(layout.tableCount);
      expect(layout.hasScrollableWrapper).toBe(false);
    }

    await page.setViewportSize({
      width: 1200,
      height: 800,
    });
    for (const path of ['/reference/core/performance/', '/reference/plugins/']) {
      await page.goto(path);
      const layout = await inspectTables();
      expect(layout.hasPageOverflow).toBe(false);
      expect(layout.wrapperCount).toBe(layout.tableCount);
    }

    await page.setViewportSize({
      width: 390,
      height: 844,
    });
    for (const path of ['/reference/core/performance/', '/reference/plugins/']) {
      await page.goto(path);
      const layout = await inspectTables();
      expect(layout.hasPageOverflow).toBe(false);
      expect(layout.wrapperCount).toBe(layout.tableCount);
      expect(layout.hasScrollableWrapper).toBe(true);
    }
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
