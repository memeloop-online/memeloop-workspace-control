import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { chromium } from "playwright-core";

const baseUrl = process.env.E2E_BASE_URL ?? "http://127.0.0.1:4173";
const messages = JSON.parse(await readFile(new URL("../src/locales/en.json", import.meta.url), "utf8"));
const cookieName = "mwc_fixture_session";
const workspaceId = "1b7d4f00-1111-4000-8000-0000000000bb";
const mappingId = "5f2c9d1e-0000-4000-8000-0000000000aa";
const identityOrigin = "https://identity.example.test";
const mappingOrigin = "https://p-fixture.example.test";
const apiKey = "fixture-correct-api-key-0123456789ab";
const wrongKey = "fixture-wrong-api-key-0123456789abcd";
const bootstrapPath = `/api/v1/workspaces/${workspaceId}/port-mappings/${mappingId}/open`;
const principal = {
  user_id: "mapping-visitor",
  display_name: "Mapping Visitor",
  system_admin: false,
  memberships: [],
  api_key_scopes: ["read_workspace"],
  api_key_expires_at: null,
  allowed_template_ids: null,
};

function bounceHash(next) {
  const params = new URLSearchParams();
  params.set("mwc-port", mappingId);
  params.set("workspace", workspaceId);
  if (next) params.set("next", next);
  return `#${params.toString()}`;
}

/**
 * Serves the built console plus a fixture identity provider and mapping
 * origin. `bootstrapResults` queues the responses of the one-time launch
 * endpoint: `{ status: 200, url }` succeeds, any other status fails with
 * that HTTP status. With `oidcEnabled: false` the console falls back to API
 * key sign-in; `apiKey` is accepted as a bearer credential.
 */
async function launchFixture({ bootstrapResults, oidcEnabled = true }) {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_BIN || chromium.executablePath(), headless: true, args: ["--no-sandbox", "--disable-dev-shm-usage"] });
  const events = { start: 0, bootstrap: [], unexpected: [] };
  let attempts = 0;
  const context = await browser.newContext();
  await context.addInitScript(() => localStorage.setItem("mwc.locale", "en"));
  await context.route("**/*", async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const method = request.method();
    const path = url.pathname;
    if (url.origin === identityOrigin) {
      await context.addCookies([{ name: cookieName, value: "signed-in", url: baseUrl, httpOnly: true }]);
      return route.fulfill({ status: 302, headers: { location: `${baseUrl}/` } });
    }
    if (url.origin === mappingOrigin) {
      return route.fulfill({ contentType: "text/html", body: "<title>workspace app</title>" });
    }
    if (url.origin !== new URL(baseUrl).origin) return route.abort();
    if (!path.startsWith("/api/")) return route.continue();
    const cookie = (await request.allHeaders()).cookie ?? "";
    const authed = cookie.split(/;\s*/).includes(`${cookieName}=signed-in`) || request.headers().authorization === `Bearer ${apiKey}`;
    if (method === "GET" && path === "/api/v1/auth/oidc/status") {
      return route.fulfill({ json: { enabled: oidcEnabled, signed_in: oidcEnabled && authed } });
    }
    if (method === "POST" && path === "/api/v1/auth/oidc/start") {
      events.start += 1;
      return route.fulfill({ json: { authorization_url: `${identityOrigin}/authorize?action=login` } });
    }
    if (!authed && (path === "/api/v1/me" || path === "/api/v1/organizations" || path === bootstrapPath)) {
      return route.fulfill({ status: 401, json: { error: { message: "unauthorized" } } });
    }
    if (method === "GET" && authed && path === "/api/v1/me") return route.fulfill({ json: principal });
    if (method === "GET" && authed && path === "/api/v1/organizations") return route.fulfill({ json: { items: [], next_cursor: null } });
    if (method === "GET" && authed && path === "/api/v1/me/profile") return route.fulfill({ json: { display_name: principal.display_name, avatar_url: null } });
    if (method === "POST" && authed && path === bootstrapPath) {
      const result = bootstrapResults[Math.min(attempts, bootstrapResults.length - 1)];
      attempts += 1;
      events.bootstrap.push(path);
      if (result.release) await result.release;
      if (result.status === 200) return route.fulfill({ json: { bootstrap_url: result.url } });
      return route.fulfill({ status: result.status, json: { error: { message: "denied" } } });
    }
    events.unexpected.push(`${method} ${path}`);
    return route.fulfill({ status: 501, json: {} });
  });
  return { browser, context, events };
}

test("copied link lands on the dedicated page and returns to the requested path after sign-in", { timeout: 60_000 }, async () => {
  // Hold only the fixture's launch response while inspecting the loading state.
  // A fast 200 can otherwise navigate away between the two visibility checks.
  const launch = Promise.withResolvers();
  const { browser, context, events } = await launchFixture({
    bootstrapResults: [{ status: 200, url: `${mappingOrigin}/_mwc/bootstrap?ticket=one-time`, release: launch.promise }],
  });
  try {
    const page = await context.newPage();
    await Promise.all([
      page.waitForRequest((request) => new URL(request.url()).pathname === bootstrapPath),
      page.goto(`${baseUrl}/${bounceHash("/app/?q=1&r=2")}`),
    ]);
    await page.getByText(messages.portMappingLandingTitle, { exact: true }).waitFor();
    await page.getByText(messages.portMappingLandingOpening, { exact: true }).waitFor();
    assert.equal(
      await page.getByRole("button", { name: messages.workspaces, exact: true }).count(),
      0,
      "the workspaces home is not rendered underneath the landing page",
    );
    // The automatic single sign-on round trip returns signed in; the launch
    // then replaces the tab with the one-time URL carrying the original path.
    launch.resolve();
    await page.waitForURL((url) => url.origin === mappingOrigin, { timeout: 30_000 });
    const destination = new URL(page.url());
    assert.equal(destination.pathname, "/_mwc/bootstrap");
    assert.equal(destination.searchParams.get("ticket"), "one-time");
    assert.equal(destination.searchParams.get("next"), "/app/?q=1&r=2");
    assert.equal(events.start, 1, "single sign-on starts exactly once");
    assert.deepEqual(events.bootstrap, [bootstrapPath]);
    assert.deepEqual(events.unexpected, []);
  } finally {
    launch.resolve();
    await browser.close();
  }
});

test("permission failure explains the problem and retries from the landing page", { timeout: 60_000 }, async () => {
  const { browser, context, events } = await launchFixture({
    bootstrapResults: [{ status: 403 }, { status: 200, url: `${mappingOrigin}/_mwc/bootstrap?ticket=retry` }],
  });
  try {
    const page = await context.newPage();
    // Already signed in, so the failure comes from the access check itself.
    await context.addCookies([{ name: cookieName, value: "signed-in", url: baseUrl, httpOnly: true }]);
    await page.goto(`${baseUrl}/${bounceHash("/dashboard")}`);
    await page.getByText(messages.portMappingLandingDenied, { exact: true }).waitFor();
    assert.equal(
      await page.getByRole("button", { name: messages.workspaces, exact: true }).count(),
      0,
      "the workspaces home stays hidden behind the error",
    );
    await page.getByRole("button", { name: messages.retry, exact: true }).click();
    await page.waitForURL((url) => url.origin === mappingOrigin, { timeout: 30_000 });
    const destination = new URL(page.url());
    assert.equal(destination.searchParams.get("ticket"), "retry");
    assert.equal(destination.searchParams.get("next"), "/dashboard");
    assert.equal(events.bootstrap.length, 2, "the retry consumes a fresh one-time ticket");
    assert.deepEqual(events.unexpected, []);
  } finally {
    await browser.close();
  }
});

test("a denied visit can leave the landing page for the regular console", { timeout: 60_000 }, async () => {
  const { browser, context, events } = await launchFixture({ bootstrapResults: [{ status: 403 }] });
  try {
    const page = await context.newPage();
    await context.addCookies([{ name: cookieName, value: "signed-in", url: baseUrl, httpOnly: true }]);
    await page.goto(`${baseUrl}/${bounceHash("")}`);
    await page.getByText(messages.portMappingLandingDenied, { exact: true }).waitFor();
    await page.getByRole("button", { name: messages.portMappingLandingConsole, exact: true }).click();
    await page.getByText(messages.portMappingLandingTitle, { exact: true }).waitFor({ state: "detached" });
    assert.equal(events.bootstrap.length, 1, "the pending mapping was consumed exactly once");
    // A reload does not bounce back into the launch flow.
    await page.reload();
    await page.getByRole("button", { name: messages.workspaces, exact: true }).first().waitFor();
    assert.deepEqual(events.unexpected, []);
  } finally {
    await browser.close();
  }
});

test("an insecure bootstrap URL is rejected without navigating", { timeout: 60_000 }, async () => {
  const { browser, context, events } = await launchFixture({
    bootstrapResults: [{ status: 200, url: `http://p-fixture.example.test/_mwc/bootstrap?ticket=weak` }],
  });
  try {
    const page = await context.newPage();
    await context.addCookies([{ name: cookieName, value: "signed-in", url: baseUrl, httpOnly: true }]);
    await page.goto(`${baseUrl}/${bounceHash("/dashboard")}`);
    await page.getByText(messages.portMappingUnsafeBootstrapUrl, { exact: true }).waitFor();
    assert.equal(new URL(page.url()).origin, new URL(baseUrl).origin, "the tab stays on the console");
    await page.getByRole("button", { name: messages.retry, exact: true }).waitFor();
    assert.deepEqual(events.unexpected, []);
  } finally {
    await browser.close();
  }
});

test("a failed single sign-on round trip stays on the sign-in screen with a retry", { timeout: 60_000 }, async () => {
  const { browser, context, events } = await launchFixture({
    bootstrapResults: [{ status: 200, url: `${mappingOrigin}/_mwc/bootstrap?ticket=after-retry` }],
  });
  try {
    const page = await context.newPage();
    await page.goto(`${baseUrl}/?oidc=failed${bounceHash("/dashboard")}`);
    await page.getByText(messages.ssoFailed, { exact: true }).waitFor();
    await page.getByText(messages.portMappingLandingSignInHint, { exact: true }).waitFor();
    assert.equal(events.start, 0, "a failed round trip does not restart sign-in automatically");
    await page.getByRole("button", { name: messages.ssoSignIn, exact: true }).click();
    // The fixture provider signs the browser in and returns; the launch then
    // completes without further interaction.
    await page.waitForURL((url) => url.origin === mappingOrigin, { timeout: 30_000 });
    assert.equal(events.start, 1);
    assert.deepEqual(events.bootstrap, [bootstrapPath]);
    assert.deepEqual(events.unexpected, []);
  } finally {
    await browser.close();
  }
});

test("a consumed automatic sign-in attempt without a callback offers manual sign-in", { timeout: 60_000 }, async () => {
  const { browser, context, events } = await launchFixture({
    bootstrapResults: [{ status: 200, url: `${mappingOrigin}/_mwc/bootstrap?ticket=unused` }],
  });
  try {
    // The OIDC attempt was already consumed but the provider returned without
    // a callback; the page must offer sign-in instead of spinning forever.
    await context.addInitScript((pending) => {
      sessionStorage.setItem("mwc.pending-port-mapping", JSON.stringify(pending));
    }, { workspaceId, mappingId, next: "/dashboard", oidcStarted: true });
    const page = await context.newPage();
    await page.goto(`${baseUrl}/`);
    await page.getByRole("button", { name: messages.ssoSignIn, exact: true }).waitFor();
    await page.getByText(messages.portMappingLandingSignInHint, { exact: true }).waitFor();
    assert.equal(await page.getByText(messages.portMappingLandingOpening, { exact: true }).count(), 0, "no endless opening state");
    assert.equal(events.start, 0, "the consumed attempt is not restarted automatically");
    // The back action leaves the launch flow for the regular console.
    await page.getByRole("button", { name: messages.portMappingLandingConsole, exact: true }).click();
    await page.getByText(messages.loginTitle, { exact: true }).waitFor();
    assert.equal(await page.getByText(messages.portMappingLandingSignInHint, { exact: true }).count(), 0);
    assert.deepEqual(events.bootstrap, []);
    assert.deepEqual(events.unexpected, []);
  } finally {
    await browser.close();
  }
});

test("an expired session at launch keeps the target and retries after re-login", { timeout: 60_000 }, async () => {
  const { browser, context, events } = await launchFixture({
    bootstrapResults: [{ status: 401 }, { status: 200, url: `${mappingOrigin}/_mwc/bootstrap?ticket=second` }],
  });
  try {
    const page = await context.newPage();
    await context.addCookies([{ name: cookieName, value: "signed-in", url: baseUrl, httpOnly: true }]);
    await page.goto(`${baseUrl}/${bounceHash("/dashboard")}`);
    // The one-time launch answers 401: the console explains the expired
    // session on the sign-in screen and keeps the pending target.
    await page.getByText(messages.ssoSessionExpired, { exact: true }).waitFor();
    assert.equal(events.start, 0, "the expired session is explained instead of restarting sign-in automatically");
    const kept = await page.evaluate(() => sessionStorage.getItem("mwc.pending-port-mapping"));
    assert.ok(kept && JSON.parse(kept).mappingId === mappingId, "the pending mapping survives the re-login");
    await page.getByRole("button", { name: messages.ssoSignIn, exact: true }).click();
    await page.waitForURL((url) => url.origin === mappingOrigin, { timeout: 30_000 });
    const destination = new URL(page.url());
    assert.equal(destination.searchParams.get("ticket"), "second");
    assert.equal(destination.searchParams.get("next"), "/dashboard");
    assert.equal(events.bootstrap.length, 2, "the retried sign-in relaunches the same mapping");
    assert.deepEqual(events.unexpected, []);
  } finally {
    await browser.close();
  }
});

test("a wrong API key explains the failure, keeps the target, and retries", { timeout: 60_000 }, async () => {
  const { browser, context, events } = await launchFixture({
    bootstrapResults: [{ status: 200, url: `${mappingOrigin}/_mwc/bootstrap?ticket=key-flow` }],
    oidcEnabled: false,
  });
  try {
    const page = await context.newPage();
    await page.goto(`${baseUrl}/${bounceHash("/dashboard")}`);
    await page.getByText(messages.portMappingLandingSignInHint, { exact: true }).waitFor();
    const tokenInput = page.getByLabel(messages.token, { exact: true });
    await tokenInput.fill(wrongKey);
    await page.getByRole("button", { name: messages.signIn, exact: true }).click();
    // The rejected key clears the session; the error must stay visible on
    // the sign-in screen and the pending mapping must survive.
    await page.getByText(messages.loginInvalidToken, { exact: true }).waitFor();
    const kept = await page.evaluate(() => sessionStorage.getItem("mwc.pending-port-mapping"));
    assert.ok(kept && JSON.parse(kept).mappingId === mappingId, "the pending mapping survives the failed key");
    await tokenInput.fill(apiKey);
    await page.getByRole("button", { name: messages.signIn, exact: true }).click();
    await page.waitForURL((url) => url.origin === mappingOrigin, { timeout: 30_000 });
    const destination = new URL(page.url());
    assert.equal(destination.searchParams.get("ticket"), "key-flow");
    assert.equal(destination.searchParams.get("next"), "/dashboard");
    assert.deepEqual(events.bootstrap, [bootstrapPath]);
    assert.deepEqual(events.unexpected, []);
  } finally {
    await browser.close();
  }
});
