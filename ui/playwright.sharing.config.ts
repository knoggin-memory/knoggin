// SPDX-License-Identifier: AGPL-3.0-only
import { defineConfig } from '@playwright/test';
import local from './playwright.config';

// The one-host harness starts the router and signs in both browser sessions.
export default defineConfig({
  ...local,
  testIgnore: [],
  testMatch: 'sharing.spec.ts',
  globalSetup: undefined,
  workers: 1,
  timeout: 180_000,
});
