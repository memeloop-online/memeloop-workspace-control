# Production user-credential acceptance

`production-user-credentials.test.mjs` uses the deployed UI and real backend. It does not intercept API requests. Run it from `web/` with Node.js 24 and `playwright-core` plus Chromium available:

```sh
E2E_BASE_URL=https://workspace.example.org \
E2E_ADMIN_TOKEN="$ADMIN_TOKEN" \
E2E_ORGANIZATION_ID="$ORGANIZATION_ID" \
E2E_TARGET_USER_ID="$ACCEPTANCE_USER_ID" \
node --test e2e/production-user-credentials.test.mjs
```

The token must belong to an unrestricted system administrator with `manage_system` and `manage_api_keys`. The target must be a different, enabled user. By default the test only reads; set `E2E_ALLOW_WRITES=1` to create a short-lived key through the UI, verify copy/list readback, and revoke it. The test also attempts revocation during cleanup if an assertion fails. Do not use a person's account as the target. `CHROMIUM_BIN` and `E2E_PLAYWRIGHT_MODULE` can point to an existing browser/runtime in restricted environments.

CI runs separate system-administrator-to-target-user and organization-administrator-self-service flows against an ephemeral loopback backend through `ci-real-user-credentials.sh`. It permits `http://127.0.0.1` only when `E2E_LOCAL_BACKEND=1`; deployed acceptance remains HTTPS-only. The helper uses a temporary SQLite database, fixture-only random tokens, and `MWC_KUBERNETES_ENABLED=0`.

The same helper also runs `production-scaling-concurrency.test.mjs`, which edits the system Scaling job worker concurrency through the real UI, verifies the API read-back and persistence across reload, and restores the original value in cleanup. It exercises only the ephemeral CI backend.

Set `E2E_NODE_WORKSPACE_ID` to a running workspace in the selected organization to compare its runtime node with the workspace card and check that the full image is accessible through Environment details. The injection editor test changes only an unsaved browser draft; it does not write an injection.

## Refresh the documentation screenshots

Run from `web/` with an existing Playwright and Chromium setup. Point
`E2E_BASE_URL` at the deployed console's root and write the images to a
temporary directory before reviewing and copying them into
`docs-site/static/img/screenshots/`:

```sh
E2E_BASE_URL=https://workspace.example.org/ \
SCREENSHOT_DIR=/tmp/mwc-docs-screenshots \
node e2e/capture-settings-docs.mjs
```

The browser uses a fresh context, loads the console's static files, and
intercepts the API with synthetic fixtures. It does not need a real session
or API key. Review the images before publishing them.
