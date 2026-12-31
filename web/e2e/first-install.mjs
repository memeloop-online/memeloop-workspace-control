// Standalone CI acceptance, not part of the mocked *.test.mjs suite.
import { chromium, errors } from "playwright-core";
import { execFile, execFileSync, spawn } from "node:child_process";
import { createHash, generateKeyPairSync, randomBytes, sign, X509Certificate } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import https from "node:https";
import { isIPv4 } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { promisify } from "node:util";

process.umask(0o077);
const dir = mkdtempSync(join(tmpdir(), "mwc-first-"));
const helm = process.argv[2] === "--helm";
const binary = helm ? null : resolve(process.argv[2]);
const issuerHost = helm ? process.argv[3] : "127.0.0.2";
const messages = JSON.parse(readFileSync(new URL("../src/locales/en.json", import.meta.url)));
const secret = () => randomBytes(32).toString("hex");
const key = secret();
const clientSecret = secret();
const env = { PATH: process.env.PATH, MWC_INSTALLATION_ID: "demo", RUST_LOG: "info",
  MWC_DATABASE_URL: `sqlite://${dir}/control-plane.sqlite?mode=rwc`, MWC_LISTEN_ADDRESS: "127.0.0.1:0" };
const hash = (bytes) => createHash("sha256").update(bytes).digest();
const encode = (obj) => Buffer.from(JSON.stringify(obj)).toString("base64url");
const check = (ok) => { if (!ok) throw new Error("failed acceptance check"); };

function certificates() {
  const openssl = (...args) => execFileSync("openssl", args, { cwd: dir, stdio: "ignore" });
  openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=Drill CA",
    "-addext", "basicConstraints=critical,CA:TRUE", "-keyout", "ca.key", "-out", "ca.pem");
  openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
    "-keyout", "tls.key", "-out", "tls.csr");
  writeFileSync(join(dir, "ext"), `subjectAltName=IP:127.0.0.1,IP:${issuerHost}\nextendedKeyUsage=serverAuth\n`);
  openssl("x509", "-req", "-in", "tls.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
    "-CAcreateserial", "-days", "1", "-extfile", "ext", "-out", "tls.pem");
  return { cert: readFileSync(join(dir, "tls.pem")), key: readFileSync(join(dir, "tls.key")) };
}

// Only record known drill steps, never URLs, credentials or response bodies.
const oidcSteps = new Map([
  ["/.well-known/openid-configuration", "discovery"], ["/keys", "JWKS"],
  ["/authorize", "authorize"], ["/token", "token"], ["/api/v1/me", "me"],
  ["/api/v1/auth/oidc/status", "status"], ["/api/v1/auth/oidc/start", "start"],
  ["/api/v1/auth/oidc/callback", "callback"], ["/api/v1/auth/oidc/confirm", "confirm"],
  ["/api/v1/auth/oidc/logout", "logout"],
]);
const oidcTrace = [];
function traceOidc(req, res) {
  const [path, query] = req.url.split("?", 2);
  let step = oidcSteps.get(path);
  if (path === "/") {
    const result = new URLSearchParams(query).get("oidc");
    step = ["unbound", "failed", "bind"].includes(result) ? `landing-${result}` : "console";
  }
  if (!step) return;
  const entry = { step, status: "pending" };
  oidcTrace.push(entry);
  res.once("close", () => { entry.status = res.writableFinished ? res.statusCode : "closed"; });
}

const { privateKey, publicKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
const codes = new Map();
let issuer, origin, backend;
async function provider(req, res) {
  traceOidc(req, res);
  const { pathname, searchParams: p } = new URL(req.url, issuer);
  const json = (obj) => res.writeHead(200, { "Content-Type": "application/json" }).end(JSON.stringify(obj));
  const callback = `${origin}/api/v1/auth/oidc/callback`;
  if (pathname === "/.well-known/openid-configuration") return json({
    issuer, authorization_endpoint: `${issuer}authorize`, token_endpoint: `${issuer}token`,
    jwks_uri: `${issuer}keys`, id_token_signing_alg_values_supported: ["RS256"],
    code_challenge_methods_supported: ["S256"], token_endpoint_auth_methods_supported: ["client_secret_post"],
  });
  if (pathname === "/keys") return json({ keys: [{ ...publicKey.export({ format: "jwk" }),
    kid: "drill", alg: "RS256", use: "sig" }] });
  if (pathname === "/authorize") {
    check(p.get("redirect_uri") === callback && p.get("client_id") === "drill" &&
      p.get("code_challenge_method") === "S256" && p.get("nonce") && p.get("state"));
    const code = secret();
    codes.set(code, p);
    return res.writeHead(302, { Location: `${callback}?${new URLSearchParams({ code, state: p.get("state") })}` }).end();
  }
  if (pathname !== "/token" || req.method !== "POST") return res.writeHead(404).end();
  let body = "";
  for await (const part of req) body += part;
  const form = new URLSearchParams(body);
  const auth = codes.get(form.get("code"));
  codes.delete(form.get("code"));
  check(auth && form.get("client_id") === "drill" && form.get("client_secret") === clientSecret &&
    form.get("redirect_uri") === callback && form.get("grant_type") === "authorization_code" &&
    hash(form.get("code_verifier")).toString("base64url") === auth.get("code_challenge"));
  const now = Math.floor(Date.now() / 1000);
  const claims = { iss: issuer, sub: "drill-subject", aud: "drill", nonce: auth.get("nonce"),
    auth_time: now, iat: now, exp: now + 300 };
  if (auth.get("scope") === "openid mwc-session") {
    Object.assign(claims, { mwc_session_expires_at: now + 900, mwc_session_browser_only: false });
  } else check(auth.get("scope") === "openid" && auth.get("prompt") === "login" && auth.get("max_age") === "0");
  const input = `${encode({ kid: "drill", alg: "RS256" })}.${encode(claims)}`;
  json({ id_token: `${input}.${sign("RSA-SHA256", Buffer.from(input), privateKey).toString("base64url")}` });
}

let child, browser, gateway, idp;
const namespace = "memeloop-workspace-control";
const kubectl = ["-n", namespace];
const k = (args, input) => execFileSync("kubectl", [...kubectl, ...args], { input, stdio: ["pipe", "ignore", "ignore"] });
const pod = ["exec", "-i", "mwc-example-0", "-c", "control-plane", "--"];

async function enableHelmOidc() {
  k(["create", "-f", "-"], JSON.stringify({ apiVersion: "v1", kind: "Secret",
    metadata: { name: "mwc-drill-oidc" }, stringData: { "client-secret": clientSecret } }));
  // Only the public drill CA crosses into the disposable SQLite volume.
  const ca = "/var/lib/mwc/first-install-ca.pem";
  k([...pod, "tee", ca], readFileSync(join(dir, "ca.pem")));
  execFileSync("helm", ["upgrade", namespace, `deploy/helm/${namespace}`, "--namespace", namespace,
    "--reuse-values", "--set-string", `oidc.origin=${origin},oidc.issuer=${issuer},oidc.clientId=drill,oidc.clientSecretName=mwc-drill-oidc`],
    { stdio: "ignore" });
  k(["set", "env", "statefulset/mwc-example", `SSL_CERT_FILE=${ca}`]);
  // Keep serving discovery requests while the new pod becomes ready.
  await promisify(execFile)("kubectl", [...kubectl, "rollout", "status", "statefulset/mwc-example", "--timeout=4m"]);
}

async function start(extra) {
  const stdio = ["ignore", "pipe", "ignore"];
  child = helm
    ? spawn("kubectl", [...kubectl, "port-forward", "--address=127.0.0.1", "svc/mwc-example", ":8080"], { stdio })
    : spawn(binary, ["serve"], { env: { ...env, ...extra }, stdio });
  const lines = createInterface({ input: child.stdout });
  for await (const line of lines) {
    const fields = helm ? null : JSON.parse(line).fields;
    const address = helm ? line.match(/^Forwarding from (127\.0\.0\.1:\d+) -> /)?.[1]
      : fields?.message === "control plane listening" ? fields.address : null;
    if (address) {
      backend = `http://${address}`;
      stage += ": /readyz";
      const ready = await fetch(`${backend}/readyz`);
      stage += ` (HTTP ${ready.status})`;
      check(ready.ok);
      return;
    }
  }
  throw new Error("server exited before readiness");
}

async function stop() {
  if (child && child.exitCode === null && child.signalCode === null) {
    const exit = once(child, "exit");
    child.kill();
    await exit;
  }
}

function proxy(req, res) {
  traceOidc(req, res);
  const upstream = http.request(backend + req.url, { method: req.method, headers: req.headers },
    (reply) => reply.pipe(res.writeHead(reply.statusCode, reply.headers)));
  upstream.on("error", () => res.destroy());
  req.pipe(upstream);
}

let stage = "first administrator";
try {
  const create = ["admin", "create-user", "--display-name", "Administrator", "--system-admin"];
  if (helm) {
    check(process.env.GITHUB_ACTIONS === "true" && process.env.RUNNER_ENVIRONMENT === "github-hosted" &&
      process.env.KUBECONFIG?.startsWith(join(process.env.RUNNER_TEMP, "mwc-install.")) && isIPv4(issuerHost));
    k([...pod, "sh", "-ec", 'IFS= read -r MWC_ADMIN_TOKEN; export MWC_ADMIN_TOKEN; exec "$@"',
      "drill", "memeloop-workspace-control", "--installation-id", "example", ...create], `${key}\n`);
  } else {
    execFileSync(binary, create, { env: { ...env, MWC_ADMIN_TOKEN: key }, stdio: "ignore" });
  }
  await start({});
  stage = "anonymous console and installation identity";
  const info = await (await fetch(`${backend}/api/v1/system/info`)).json();
  check(info.installation_id === (helm ? "example" : "demo") && info.database_mode === "sqlite");
  check((await fetch(`${backend}/api/v1/me`)).status === 401);
  const me = await fetch(`${backend}/api/v1/me`, { headers: { Authorization: `Bearer ${key}` } });
  const admin = await me.json();
  check(me.ok && admin.system_admin && admin.display_name === "Administrator" && admin.user_id);
  const tls = certificates();
  const spki = new X509Certificate(tls.cert).publicKey.export({ type: "spki", format: "der" });
  browser = await chromium.launch({ env: { PATH: process.env.PATH, HOME: dir },
    args: [`--ignore-certificate-errors-spki-list=${hash(spki).toString("base64")}`] });
  stage = "API key console login";
  const local = await browser.newPage({ locale: "en-US" });
  check((await local.goto(backend)).ok() && await local.evaluate(() => document.doctype?.name === "html"));
  await local.getByLabel(messages.token, { exact: true }).fill(key);
  await local.getByRole("button", { name: messages.signIn, exact: true }).click();
  await local.getByRole("button", { name: /Administrator/ }).waitFor();
  await local.close();
  await stop();

  stage = "OIDC issuer and gateway startup";
  idp = https.createServer(tls, (req, res) => provider(req, res).catch(() => res.writeHead(400).end()));
  gateway = https.createServer(tls, proxy);
  idp.listen(0, issuerHost);
  await once(idp, "listening");
  gateway.listen(0, "127.0.0.1");
  await once(gateway, "listening");
  issuer = `https://${issuerHost}:${idp.address().port}/`;
  origin = `https://127.0.0.1:${gateway.address().port}`;
  if (helm) {
    stage = "Helm OIDC upgrade and rollout";
    await enableHelmOidc();
  }
  stage = helm ? "OIDC port-forward startup" : "OIDC binary startup";
  await start({ SSL_CERT_FILE: join(dir, "ca.pem"), MWC_OIDC_ISSUER: issuer, MWC_OIDC_ORIGIN: origin,
    MWC_OIDC_CLIENT_ID: "drill", MWC_OIDC_CLIENT_SECRET: clientSecret });
  stage = "OIDC console navigation";
  const page = await browser.newPage({ locale: "en-US" });
  const button = (name) => page.getByRole("button", { name: messages[name], exact: true });
  const menu = page.getByRole("button", { name: /Administrator/ });
  const who = () => page.evaluate(async () => {
    const reply = await fetch("/api/v1/me");
    return reply.ok ? (await reply.json()).user_id : reply.status;
  });
  await page.goto(origin);
  stage = "OIDC anonymous /me (expected 401)";
  check(await who() === 401);
  stage = "OIDC first sign-in click";
  await button("ssoSignIn").click();
  stage = "OIDC unlinked account notice";
  await page.getByText(messages.ssoAccountNotLinked).waitFor();
  stage = "fresh authentication and key confirmation";
  await button("ssoBind").click();
  await page.getByLabel(messages.ssoAccountKey, { exact: true }).fill(key);
  await button("ssoConfirm").click();
  await page.getByText(messages.ssoLinked).waitFor();
  check(await who() === 401);
  stage = "OIDC session and reload";
  await button("ssoSignIn").click();
  await menu.waitFor();
  check(await who() === admin.user_id);
  await page.reload();
  await menu.waitFor();
  check(await who() === admin.user_id);
  const session = (await page.context().cookies(origin)).find(c => c.name === "__Host-mwc-session");
  check(session?.secure && session.httpOnly && session.sameSite === "Lax" && session.expires > Date.now() / 1000);
  stage = "logout and replay rejection";
  await menu.click();
  await page.getByRole("menuitem", { name: messages.logout, exact: true }).click();
  await button("ssoSignIn").waitFor();
  check(await who() === 401);
  await page.context().addCookies([session]);
  check(await who() === 401);
  console.log(`${helm ? "Helm" : "Binary"}: anonymous entry, first key, OIDC binding, same-account reload and logout verified`);
} catch (error) {
  // Browser exceptions may contain bearer values or callback URLs.
  const reason = error instanceof errors.TimeoutError ? " (Playwright timeout)" : "";
  console.error(`${helm ? "Helm" : "Binary"} first install failed at: ${stage}${reason}`);
  if (oidcTrace.length) console.error("OIDC requests:", oidcTrace.map(({ step, status }) => `${step}=${status}`).join(" "));
  process.exitCode = 1;
} finally {
  await browser?.close();
  gateway?.close();
  idp?.close();
  await stop();
  rmSync(dir, { recursive: true });
}
