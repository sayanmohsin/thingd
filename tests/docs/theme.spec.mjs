import { expect, test, devices } from "@playwright/test";

test("search returns focus after keyboard dismissal", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator("#app[data-v-app]")).toBeAttached();
  const search = page.getByRole("button", { name: "Search", exact: true }).first();
  await search.focus();
  await page.keyboard.press("Enter");
  const input = page.getByRole("searchbox", { name: "Search" });
  await input.fill("queue");
  await expect(page.locator("#localsearch-item-0")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(search).toBeFocused();

  const link = page.locator(".VPNavBarMenuLink").first();
  await link.focus();
  await page.keyboard.press("ControlOrMeta+k");
  await expect(input).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(link).toBeFocused();
});

test.describe("touch and reduced motion", () => {
  const { viewport, deviceScaleFactor, isMobile, hasTouch, userAgent } = devices["iPhone 13"];
  test.use({ viewport, deviceScaleFactor, isMobile, hasTouch, userAgent, reducedMotion: "reduce" });

  test("mobile navigation and search remain usable", async ({ page }) => {
    await page.goto("/");
    await expect(page.locator("#app[data-v-app]")).toBeAttached();
    const menu = page.getByRole("button", { name: "mobile navigation" });
    await menu.tap();
    const explore = page.getByRole("button", { name: "Explore", exact: true });
    await explore.tap();
    const reference = page.getByRole("link", { name: "CLI Reference" });
    await expect(reference).toBeVisible();
    await explore.tap();
    await expect(reference).toBeHidden();
    await menu.tap();
    await page.getByRole("button", { name: "Search", exact: true }).first().tap();
    await page.getByRole("searchbox", { name: "Search" }).fill("queue");
    await expect(page.locator("#localsearch-item-0")).toBeVisible();
    await page.getByRole("button", { name: "Close search" }).tap();
    await expect(page.getByRole("searchbox")).toHaveCount(0);
    await expect(page.locator(".VPHero .main")).toHaveCSS("animation-name", "none");
  });
});
