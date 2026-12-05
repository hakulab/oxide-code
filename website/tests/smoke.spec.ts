import { expect, test } from '@playwright/test';

test.describe('oxide-code docs smoke tests', () => {
  test('landing page renders hero demo and toggles theme', async ({ page }) => {
    const errors: string[] = [];
    page.on('console', (msg) => {
      if (msg.type() === 'error') {
        errors.push(msg.text());
      }
    });
    page.on('pageerror', (err) => errors.push(err.message));

    await page.goto('/');
    await expect(page).toHaveTitle(/oxide-code/);

    const heroImg = page.locator('img[src="/assets/demo/ox-demo.webp"]');
    await expect(heroImg).toBeVisible();
    await expect
      .poll(() => heroImg.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0))
      .toBe(true);

    const themeToggle = page.locator('starlight-theme-toggle button').first();
    await expect(themeToggle).toHaveAttribute('data-theme-preference', 'auto');

    await themeToggle.click();
    await expect(themeToggle).toHaveAttribute('data-theme-preference', 'dark');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');

    await themeToggle.click();
    await expect(themeToggle).toHaveAttribute('data-theme-preference', 'light');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');

    await themeToggle.click();
    await expect(themeToggle).toHaveAttribute('data-theme-preference', 'auto');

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

  test('getting-started and themes pages load with SVGs, source links, and editUrl', async ({
    page,
  }) => {
    const errors: string[] = [];
    page.on('console', (msg) => {
      if (msg.type() === 'error') {
        errors.push(msg.text());
      }
    });
    page.on('pageerror', (err) => errors.push(err.message));

    await page.goto('/guides/getting-started/');
    await expect(page.locator('h1')).toContainText('Getting Started');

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
    const errors: string[] = [];
    page.on('console', (msg) => {
      if (msg.type() === 'error') {
        errors.push(msg.text());
      }
    });
    page.on('pageerror', (err) => errors.push(err.message));

    await page.goto('/architecture/overview/');
    await expect(page.locator('h1')).toContainText('Architecture Overview');

    const expectRenderedMermaid = async (theme: 'dark' | 'light') => {
      const svg = page.locator(`pre.mermaid[data-mermaid-theme="${theme}"] svg`).first();
      await expect(svg).toBeVisible({ timeout: 15_000 });
      await expect
        .poll(async () => {
          const box = await svg.boundingBox();
          return box ? Math.min(box.width, box.height) : 0;
        })
        .toBeGreaterThan(0);
    };

    const initialTheme =
      (await page.locator('html').getAttribute('data-theme')) === 'light' ? 'light' : 'dark';
    await expectRenderedMermaid(initialTheme);

    const themeToggle = page.locator('starlight-theme-toggle button').first();
    for (const nextTheme of ['dark', 'light'] as const) {
      await themeToggle.click();
      await expect(themeToggle).toHaveAttribute('data-theme-preference', nextTheme);
      await expect(page.locator('html')).toHaveAttribute('data-theme', nextTheme);
      await expectRenderedMermaid(nextTheme);
    }

    await themeToggle.click();
    await expect(themeToggle).toHaveAttribute('data-theme-preference', 'auto');
    await expectRenderedMermaid(initialTheme);

    await expect(
      page.locator(
        'a[href="https://github.com/hakulab/oxide-code/edit/main/docs/architecture/overview.md"]',
      ),
    ).toBeVisible();

    expect(errors).toEqual([]);
  });
});
