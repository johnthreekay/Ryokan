// Playwright Test configuration for Ryokan's browser tests.
//
// Run the suite with `scripts/browser-e2e.sh` from the repository root;
// it builds the fixture host first. See `tests/AGENTS.md` ("Browser e2e").
import { defineConfig } from '@playwright/test';

// GitHub Actions sets CI: two retries (as nextest's `ci` profile), plus
// annotations.
const ci = !!process.env.CI;

export default defineConfig({
  testDir: '.',
  testMatch: '*.spec.js',
  outputDir: 'test-results',
  reporter: ci ? [['list'], ['github']] : [['list']],
  // A stray `test.only` would make a green run mean almost nothing.
  forbidOnly: true,
  retries: ci ? 2 : 0,
  // Tests in one file run in order in one worker against one fixture
  // host; files run side by side, each worker with its own host process.
  fullyParallel: false,
  workers: process.env.RYOKAN_E2E_WORKERS ? Number(process.env.RYOKAN_E2E_WORKERS) : undefined,
  timeout: 30_000,
  expect: { timeout: 5_000 },
  // Every test runs on both engines. `--project=chromium` (or firefox)
  // narrows a run to one.
  projects: [
    {
      name: 'chromium',
      use: {
        browserName: 'chromium',
        // RYOKAN_CHROMIUM_BIN launches another Chromium build (a system
        // one, say) in place of Playwright's own.
        launchOptions: process.env.RYOKAN_CHROMIUM_BIN
          ? { executablePath: process.env.RYOKAN_CHROMIUM_BIN }
          : {},
      },
    },
    { name: 'firefox', use: { browserName: 'firefox' } },
  ],
  use: {
    headless: process.env.RYOKAN_BROWSER_HEADLESS !== '0',
    // Tests that care about the breakpoint set their own size.
    viewport: { width: 1366, height: 768 },
    // A failed test keeps its trace. Locally every test records one (under
    // a tenth of the run); CI records only on retry. No screenshot: one at
    // each test's end waits on fonts and adds seconds after a navigation.
    trace: ci ? 'on-first-retry' : 'retain-on-failure',
    screenshot: 'off',
  },
});
