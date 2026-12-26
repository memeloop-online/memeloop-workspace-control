import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { FormEvent } from "react";
import { FluentProvider } from "@fluentui/react-components";
import { ApiClient } from "./api";
import { BROWSER_SESSION, clearOidcResult, confirmOidc, logoutOidc, oidcResult, readOidcStatus, startOidc, type OidcAction, type OidcStatus } from "./browserAuth.ts";
import { AppShell, EmptyOrganization, LoadingView, LoginScreen, type AppNotice, type AppView } from "./design-system/AppShell";
import { darkTheme, lightTheme } from "./design-system/theme";
import { PortMappingLanding } from "./PortMappingLanding";
import { bootstrapDestination, clearPendingPortMapping, clearPortMappingHash, parsePortMappingHash, readPendingPortMapping, storePendingPortMapping, type PendingPortMapping } from "./portMappingReturn.ts";
import { WorkspacePanel } from "./WorkspacePanel";
import { useI18n, type MessageKey } from "./i18n";
import { canManageOrganization as mayManageOrganization, canManageSystem, hasApiKeyScope } from "./permissions";
import { principalQueryKey, useOrganizationsQuery, usePrincipalQuery, useWorkspacePreviewQuery } from "./state/appQueries";
import { queryClient, useAppStore } from "./state";
import type { Principal } from "./types";

const ERROR_NOTICE_DEDUPE_MS = 10_000;

const viewTitles: Record<AppView, MessageKey> = {
  workspaces: "workspaces",
  injections: "credentials",
  plugins: "pluginsTitle",
  administration: "administration",
  audit: "audit",
  settings: "settings",
};

const AuditPanel = lazy(() => import("./AuditPanel").then(({ AuditPanel: component }) => ({ default: component })));
const InjectionPanel = lazy(() => import("./InjectionPanel").then(({ InjectionPanel: component }) => ({ default: component })));
const PluginPanel = lazy(() => import("./PluginPanel").then(({ PluginPanel: component }) => ({ default: component })));
const SettingsPanel = lazy(() => import("./SettingsPanel").then(({ SettingsPanel: component }) => ({ default: component })));

export default function App() {
  const { locale, setLocale, t } = useI18n();
  const storedToken = useAppStore((state) => state.token);
  const [oidcStatus, setOidcStatus] = useState<OidcStatus | "unavailable" | null>(null);
  const [oidcStatusAttempt, setOidcStatusAttempt] = useState(0);
  const oidc = oidcStatus === "unavailable" ? null : oidcStatus;
  const [callback, setCallback] = useState(() => oidcResult(window.location.search));
  const [proofKey, setProofKey] = useState("");
  const [oidcBusy, setOidcBusy] = useState(false);
  const [oidcFeedback, setOidcFeedback] = useState<{ key: MessageKey; error?: boolean } | null>(null);
  const pendingProof = callback === "bind" || callback === "unbind" ? callback : null;
  const proofAction = oidc?.enabled ? pendingProof : null;
  const browserSession = Boolean(oidc?.signed_in);
  const allowKeySignIn = oidc?.enabled === false;
  const token = browserSession ? BROWSER_SESSION : allowKeySignIn ? storedToken : "";
  const organizationId = useAppStore((state) => state.organizationId);
  const theme = useAppStore((state) => state.theme);
  const view = useAppStore((state) => state.view);
  const setToken = useAppStore((state) => state.setToken);
  const setOrganizationId = useAppStore((state) => state.setOrganizationId);
  const setTheme = useAppStore((state) => state.setTheme);
  const setView = useAppStore((state) => state.setView);
  const [tokenDraft, setTokenDraft] = useState(storedToken);
  const [notice, setNoticeState] = useState<AppNotice | null>(null);
  const noticeSequence = useRef(0);
  const lastErrorRef = useRef<{ message: string; at: number }>({ message: "", at: 0 });
  const activeTokenRef = useRef(token);
  const unauthorizedTokenRef = useRef<string | null>(null);
  const [fatal, setFatal] = useState("");
  activeTokenRef.current = token;
  // A port-mapping visit bounced here by the gateway carries its target in
  // the fragment; session storage keeps it across the OIDC round trip only.
  // The fragment is parsed during initialization so the landing page shows
  // on the first render instead of flashing the regular screens.
  const [pendingMapping, setPendingMapping] = useState<PendingPortMapping | null>(() => parsePortMappingHash(window.location.hash) ?? readPendingPortMapping());
  const mappingBootstrapKeyRef = useRef<string | null>(null);
  const mappingOidcAutoStartRef = useRef(false);
  // Single source for the automatic sign-in attempt: only a fresh bounce
  // with no callback and no session starts OIDC on its own. A consumed
  // attempt (oidcStarted without a callback) shows the sign-in screen
  // instead of waiting forever.
  const mappingAutoStart = Boolean(pendingMapping && !pendingMapping.oidcStarted && callback === null && oidc?.enabled && !oidc.signed_in && !token && !oidcFeedback?.error && !oidcBusy);
  // A failed launch attempt keeps the tab on the landing page with this
  // explanation; retrying starts a fresh attempt of the same mapping.
  const [mappingError, setMappingError] = useState<string | null>(null);
  const [mappingAttempt, setMappingAttempt] = useState(0);

  useEffect(() => {
    const abort = new AbortController();
    void readOidcStatus(abort.signal).then((status) => {
      if (!abort.signal.aborted) setOidcStatus(status);
    }).catch(() => {
      if (!abort.signal.aborted) setOidcStatus("unavailable");
    });
    return () => abort.abort();
  }, [oidcStatusAttempt]);

  const clearSession = useCallback(() => {
    activeTokenRef.current = "";
    queryClient.clear();
    setToken("");
    setOrganizationId("");
    setView("workspaces");
    setTokenDraft("");
    setNoticeState(null);
    setOidcStatus((current) => typeof current === "object" && current ? { ...current, signed_in: false } : current);
  }, [setOrganizationId, setToken, setView]);

  async function logout() {
    if (oidcBusy) return;
    if (browserSession) {
      setOidcBusy(true);
      try {
        if (!(await logoutOidc()).ok) throw new Error("oidc_logout_failed");
      } catch {
        reportError(t("ssoLogoutFailed"));
        return;
      } finally {
        setOidcBusy(false);
      }
    }
    setOidcFeedback(null);
    clearPendingPortMapping();
    setMappingError(null);
    setPendingMapping(null);
    clearSession();
  }

  const api = useMemo(() => new ApiClient(token, () => {
    if (!token || activeTokenRef.current !== token || unauthorizedTokenRef.current === token) return;
    unauthorizedTokenRef.current = token;
    if (browserSession) setOidcFeedback({ key: "ssoSessionExpired", error: true });
    else setFatal(t("loginInvalidToken"));
    clearSession();
  }), [browserSession, clearSession, t, token]);

  const principalQuery = usePrincipalQuery(api, Boolean(token));
  const organizationsQuery = useOrganizationsQuery(api, Boolean(token));
  const principal = principalQuery.data ?? null;
  const organizations = organizationsQuery.data?.items ?? [];
  const workspacePreviewQuery = useWorkspacePreviewQuery(
    api,
    organizationId,
    Boolean(token && organizationId && view === "injections"),
  );
  const { data: workspacePreview, error: workspacePreviewError, refetch: refetchWorkspacePreview } = workspacePreviewQuery;
  const { error: principalError, refetch: refetchPrincipal } = principalQuery;
  const { error: organizationsError, refetch: refetchOrganizations } = organizationsQuery;
  const loading = Boolean(token && (principalQuery.isPending || organizationsQuery.isPending));
  const authError = principalError ?? organizationsError;

  const organizationRole = principal?.memberships.find((membership) => membership.organization_id === organizationId)?.role;
  const canManageGlobalState = Boolean(principal && canManageSystem(principal));
  const canManageOrganizationState = Boolean(principal && organizationId && mayManageOrganization(principal, organizationId, "manage_organization"));
  const canManageMembers = Boolean(principal && organizationId && mayManageOrganization(principal, organizationId, "manage_members"));
  const canManageOwnApiKeys = Boolean(principal && hasApiKeyScope(principal, "manage_api_keys"));
  const canOpenAdministration = canManageGlobalState || canManageOrganizationState || canManageMembers || canManageOwnApiKeys;
  const currentOrganization = organizations.find((organization) => organization.id === organizationId);

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    document.documentElement.style.colorScheme = theme;
  }, [theme]);

  useEffect(() => {
    document.title = pendingMapping ? `${t("portMappingLandingTitle")} · ${t("appName")}` : token && principal ? `${t(viewTitles[view])} · ${t("appName")}` : t("appName");
  }, [pendingMapping, principal, t, token, view]);

  // Capture the gateway bounce fragment once, before any sign-in redirect
  // (OIDC leaves the page) can lose it, then drop it from the address bar.
  useEffect(() => {
    const bounced = parsePortMappingHash(window.location.hash);
    if (!bounced) return;
    storePendingPortMapping(bounced);
    clearPortMappingHash();
    setMappingError(null);
    setPendingMapping(bounced);
  }, []);

  useEffect(() => {
    if (window.location.hash) setView(viewFromHash(window.location.hash));
  }, [setView]);

  const reportError = useCallback((errorMessage: string) => {
    const value = errorMessage.trim();
    if (!value) return;
    const now = Date.now();
    if (value === lastErrorRef.current.message && now - lastErrorRef.current.at < ERROR_NOTICE_DEDUPE_MS) return;
    lastErrorRef.current = { message: value, at: now };
    setNoticeState({ id: ++noticeSequence.current, message: value, intent: "error" });
  }, []);

  useEffect(() => {
    if (!principal || (callback !== "failed" && callback !== "unbound")) return;
    reportError(t(callback === "unbound" ? "ssoAccountNotLinked" : "ssoFailed"));
    clearOidcResult();
    setCallback(null);
  }, [callback, principal, reportError, t]);

  // A bounced mapping visit with no session goes straight to OIDC once. A
  // failed round trip (callback set, or oidcStarted persisted) leaves the
  // manual SSO button instead of looping redirects.
  useEffect(() => {
    if (mappingOidcAutoStartRef.current || !mappingAutoStart || !pendingMapping) return;
    mappingOidcAutoStartRef.current = true;
    const started = { ...pendingMapping, oidcStarted: true };
    storePendingPortMapping(started);
    setPendingMapping(started);
    void chooseOidc("login");
  }, [mappingAutoStart, pendingMapping]);

  // Once signed in, mint the one-time bootstrap ticket and replace the tab.
  // The pending entry is consumed before the request so a denial cannot
  // bounce the tab back later or authorize twice; failures stay on the
  // landing page with an explanation and a retry instead of the workspaces
  // home.
  useEffect(() => {
    if (!pendingMapping || !token || !principal || principalError || mappingError) return;
    const attemptKey = `${pendingMapping.workspaceId}/${pendingMapping.mappingId}`;
    if (mappingBootstrapKeyRef.current === attemptKey) return;
    mappingBootstrapKeyRef.current = attemptKey;
    clearPendingPortMapping();
    void api.bootstrapPortMapping(pendingMapping.workspaceId, pendingMapping.mappingId).then((bootstrap) => {
      const destination = bootstrapDestination(bootstrap.bootstrap_url, pendingMapping.next);
      if (destination) window.location.replace(destination);
      else setMappingError(t("portMappingUnsafeBootstrapUrl"));
    }).catch((error: unknown) => {
      if (error instanceof Error && "status" in error && (error as Error & { status: number }).status === 401) {
        // The session expired before the launch. Keep the target for the
        // coming sign-in round trip and reset the attempt state, so the
        // next sign-in retries the launch instead of spinning.
        mappingBootstrapKeyRef.current = null;
        storePendingPortMapping(pendingMapping);
        return;
      }
      setMappingError(
        error instanceof Error && "status" in error && (error as Error & { status: number }).status === 403
          ? t("portMappingLandingDenied")
          : message(error, t("requestFailed")),
      );
    });
  }, [api, mappingAttempt, mappingError, pendingMapping, principal, principalError, t, token]);

  const retryMappingBootstrap = useCallback(() => {
    mappingBootstrapKeyRef.current = null;
    setMappingError(null);
    setMappingAttempt((attempt) => attempt + 1);
  }, []);

  const exitMappingLanding = useCallback(() => {
    clearPendingPortMapping();
    setMappingError(null);
    setPendingMapping(null);
  }, []);

  const navigate = useCallback((next: AppView) => {
    if (next === viewFromHash(window.location.hash)) {
      setView(next);
      return;
    }
    window.history.pushState(null, "", `#${next}`);
    setView(next);
  }, []);

  useEffect(() => {
    const restoreView = () => setView(viewFromHash(window.location.hash));
    window.addEventListener("popstate", restoreView);
    window.addEventListener("hashchange", restoreView);
    return () => {
      window.removeEventListener("popstate", restoreView);
      window.removeEventListener("hashchange", restoreView);
    };
  }, []);

  const refresh = useCallback(async () => {
    const result = await refetchWorkspacePreview();
    if (result.error) reportError(message(result.error, t("requestFailed")));
  }, [refetchWorkspacePreview, reportError, t]);

  const refreshOrganizations = useCallback(async (preferredOrganizationId?: string) => {
    const [nextPrincipal, organizationPage] = await Promise.all([
      refetchPrincipal(),
      refetchOrganizations(),
    ]);
    if (nextPrincipal.error) throw nextPrincipal.error;
    if (organizationPage.error) throw organizationPage.error;
    const visibleOrganizations = organizationPage.data?.items ?? [];
    const next = preferredOrganizationId && visibleOrganizations.some((organization) => organization.id === preferredOrganizationId)
      ? preferredOrganizationId
      : visibleOrganizations.some((organization) => organization.id === organizationId)
        ? organizationId
        : visibleOrganizations[0]?.id ?? "";
    setOrganizationId(next);
  }, [organizationId, refetchOrganizations, refetchPrincipal, setOrganizationId]);

  useEffect(() => {
    if (!token || !authError) {
      if (token && principal) setFatal("");
      return;
    }
    setFatal(isAuthenticationError(authError) ? t(browserSession ? "ssoSessionExpired" : "loginInvalidToken") : message(authError, t("requestFailed")));
  }, [authError, browserSession, principal, t, token]);

  useEffect(() => {
    if (workspacePreviewError) reportError(message(workspacePreviewError, t("requestFailed")));
  }, [reportError, t, workspacePreviewError]);

  useEffect(() => {
    if (organizationsQuery.isPending || organizationsQuery.isError) return;
    if (organizations.length === 0) {
      if (organizationId) setOrganizationId("");
      return;
    }
    if (!organizations.some((organization) => organization.id === organizationId)) {
      setOrganizationId(organizations[0].id);
    }
  }, [organizationId, organizations, organizationsQuery.isError, organizationsQuery.isPending, setOrganizationId]);

  useEffect(() => {
    if (!principal) return;
    const allowed = canManageGlobalState || canManageOrganizationState;
    if ((view === "audit" || view === "plugins") && !allowed) {
      navigate("workspaces");
    }
  }, [canManageGlobalState, canManageOrganizationState, canOpenAdministration, navigate, principal, view]);

  function login(event: FormEvent) {
    event.preventDefault();
    const value = tokenDraft.trim();
    activeTokenRef.current = value;
    unauthorizedTokenRef.current = null;
    queryClient.clear();
    setToken(value);
    if (callback) dismissProof();
    setFatal("");
    setNoticeState(null);
  }

  function dismissProof() {
    clearOidcResult();
    setCallback(null);
    setProofKey("");
    setOidcFeedback(null);
  }

  async function chooseOidc(action: OidcAction) {
    if (oidcBusy) return;
    setOidcFeedback(null);
    setOidcBusy(true);
    try {
      await startOidc(action);
    } catch {
      if (principal) reportError(t("ssoFailed"));
      else setOidcFeedback({ key: "ssoFailed", error: true });
      setOidcBusy(false);
    }
  }

  async function submitProof(event: FormEvent) {
    event.preventDefault();
    if (!proofAction || oidcBusy) return;
    const apiKey = proofKey.trim();
    setProofKey("");
    if (apiKey.length < 32) return;
    setOidcFeedback(null);
    setOidcBusy(true);
    try {
      const response = await confirmOidc(proofAction, apiKey);
      if (response.status !== 204) {
        const key = response.status === 401 || response.status === 403 ? "ssoProofRejected" : response.status === 409 ? "ssoBindingConflict" : "ssoFailed";
        setOidcFeedback({ key, error: true });
        return;
      }
      dismissProof();
      let remainsSignedIn = browserSession;
      if (proofAction === "unbind") {
        const status = await readOidcStatus().catch(() => ({ enabled: true, signed_in: false }));
        if (browserSession && !status.signed_in) clearSession();
        setOidcStatus(status);
        remainsSignedIn = status.signed_in;
      }
      const key = proofAction === "bind" ? "ssoLinked" : "ssoUnlinked";
      if (remainsSignedIn) setNoticeState({ id: ++noticeSequence.current, message: t(key), intent: "success" });
      setOidcFeedback({ key });
    } catch {
      setOidcFeedback({ key: "ssoFailed", error: true });
    } finally {
      setOidcBusy(false);
    }
  }

  const scopedWorkspaces = workspacePreview?.items ?? [];

  function selectOrganization(next: string) {
    // Settings may expose a placeholder option; never transition into an
    // organization-less state from an invalid selection.
    if (!organizations.some((organization) => organization.id === next)) return;
    setOrganizationId(next);
  }

  function renderLoginScreen(landing?: { onBack: () => void }) {
    const callbackError = callback === "unbound" ? "ssoAccountNotLinked" : callback === "failed" || (pendingProof && !oidc?.enabled) ? "ssoFailed" : null;
    const errorKey = oidcStatus === "unavailable" ? "ssoStatusUnavailable" : oidcFeedback ? (oidcFeedback.error ? oidcFeedback.key : null) : callbackError;
    return (
      <LoginScreen
        locale={locale} setLocale={setLocale} themeMode={theme} onToggleTheme={() => setTheme(theme === "dark" ? "light" : "dark")}
        tokenDraft={proofAction ? proofKey : tokenDraft} setTokenDraft={proofAction ? setProofKey : setTokenDraft}
        onSubmit={proofAction ? submitProof : login} loading={proofAction ? oidcBusy : loading}
        allowKeySignIn={allowKeySignIn}
        onRetryStatus={oidcStatus === "unavailable" ? () => {
          setOidcStatus(null);
          setOidcStatusAttempt((attempt) => attempt + 1);
        } : undefined}
        fatal={errorKey ? t(errorKey) : fatal} success={oidcFeedback && !oidcFeedback.error ? t(oidcFeedback.key) : undefined}
        sso={oidc?.enabled ? { busy: oidcBusy, proofAction, unbound: callback === "unbound", onStart: chooseOidc, onCancel: dismissProof } : undefined}
        title={landing ? "portMappingLandingTitle" : undefined}
        hint={landing ? "portMappingLandingSignInHint" : undefined}
        onBack={landing?.onBack}
        backLabel={landing ? "portMappingLandingConsole" : undefined}
        t={t}
      />
    );
  }

  // A copied port-mapping link takes over the whole page until the launch
  // completes, fails with a retry, or is explicitly left for the console.
  // Sign-in and binding reuse the regular login screen; the standalone page
  // only covers the opening wait and a failed launch attempt.
  if (pendingMapping) {
    const mappingSignedIn = Boolean(token && principal && !principalError);
    // Opening covers waiting for the sign-in status, the automatic sign-in
    // attempt, a login redirect in flight, and the one-time launch after
    // sign-in. A consumed attempt (oidcStarted without a callback) falls
    // through to the sign-in screen instead of waiting forever.
    const mappingOpening = oidcStatus === null || mappingSignedIn || (Boolean(token) && !principalError) || mappingAutoStart || (oidcBusy && callback === null);
    if (mappingOpening) {
      return (
        <FluentProvider theme={theme === "dark" ? darkTheme : lightTheme} style={{ minHeight: "100vh" }}>
          <PortMappingLanding
            locale={locale} setLocale={setLocale} themeMode={theme} onToggleTheme={() => setTheme(theme === "dark" ? "light" : "dark")}
            error={mappingError}
            onRetry={mappingError && mappingSignedIn ? retryMappingBootstrap : undefined}
            onExit={mappingError ? exitMappingLanding : undefined}
            t={t}
          />
        </FluentProvider>
      );
    }
    return (
      <FluentProvider theme={theme === "dark" ? darkTheme : lightTheme} style={{ minHeight: "100vh" }}>
        {renderLoginScreen({ onBack: exitMappingLanding })}
      </FluentProvider>
    );
  }

  if (oidcStatus === null || (browserSession && loading && !proofAction)) {
    return <FluentProvider theme={theme === "dark" ? darkTheme : lightTheme}><LoadingView label={t("loading")} /></FluentProvider>;
  }

  if (proofAction || !token || !principal || authError) {
    return (
      <FluentProvider theme={theme === "dark" ? darkTheme : lightTheme} style={{ minHeight: "100vh" }}>
        {renderLoginScreen()}
      </FluentProvider>
    );
  }

  return (
    <FluentProvider theme={theme === "dark" ? darkTheme : lightTheme} style={{ minHeight: "100vh" }}>
      <AppShell view={view} onViewChange={navigate} locale={locale} setLocale={setLocale} themeMode={theme} onToggleTheme={() => setTheme(theme === "dark" ? "light" : "dark")} principal={principal} currentOrganization={currentOrganization} organizationRole={organizationRole} canOpenAdministration={canOpenAdministration} canManageGlobalState={canManageGlobalState} canManageOrganizationState={canManageOrganizationState} onLogout={logout} onUnlink={oidc?.enabled && !oidcBusy ? () => void chooseOidc("unbind") : undefined} notice={notice} t={t}>
        <Suspense fallback={<LoadingView label={t("loading")} />}>
          {view === "settings" || view === "administration" ? (
            <SettingsPanel api={api} principal={principal} organizations={organizations} organizationId={organizationId} onOrganizationChange={selectOrganization} onOrganizationsChanged={refreshOrganizations} onProfileChanged={(profile) => queryClient.setQueryData<Principal>(principalQueryKey(), (current) => current ? { ...current, ...profile } : current)} onError={reportError} theme={theme} onThemeChange={setTheme} />
          ) : view === "audit" ? (
            <AuditPanel api={api} organizationId={organizationId} systemAdmin={canManageGlobalState} onError={reportError} />
          ) : !organizationId ? <EmptyOrganization systemAdmin={canManageGlobalState} t={t} /> : view === "workspaces" ? (
            <WorkspacePanel api={api} principal={principal} organizationId={organizationId} workspaces={scopedWorkspaces} busy={loading} onRefresh={refresh} onError={reportError} />
          ) : view === "injections" ? (
            <InjectionPanel api={api} principal={principal} organizationId={organizationId} workspaces={scopedWorkspaces} onError={reportError} />
          ) : view === "plugins" ? (
            <PluginPanel token={token} organizationId={organizationId} systemAdmin={canManageGlobalState} onOpenCredentials={() => navigate("injections")} />
          ) : null}
        </Suspense>
      </AppShell>
    </FluentProvider>
  );
}

function message(error: unknown, fallback: string) {
  return error instanceof Error ? error.message : fallback;
}

function isAuthenticationError(error: unknown): boolean {
  return error instanceof Error && "status" in error && (error as Error & { status: number }).status === 401;
}

function viewFromHash(hash: string): AppView {
  const candidate = hash.replace(/^#/, "") as AppView;
  if (candidate === "administration") return "settings";
  return ["workspaces", "injections", "plugins", "administration", "audit", "settings"].includes(candidate)
    ? candidate
    : "workspaces";
}
