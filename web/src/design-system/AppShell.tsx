import {
  Avatar,
  Body1,
  Body1Strong,
  Button,
  Card,
  CardFooter,
  CardHeader,
  CardPreview,
  Dropdown,
  Drawer,
  DrawerBody,
  DrawerHeader,
  DrawerHeaderTitle,
  Field,
  Input,
  Menu,
  MenuItem,
  MenuList,
  MenuPopover,
  MenuTrigger,
  MessageBar,
  MessageBarBody,
  Option,
  Spinner,
  Subtitle1,
  Toast,
  ToastTitle,
  Toaster,
  Tooltip,
  useId,
  useToastController,
  makeStyles,
  tokens,
} from "@fluentui/react-components";
import {
  AppsRegular,
  ArrowExitRegular,
  DismissRegular,
  DarkThemeRegular,
  HistoryRegular,
  HomeRegular,
  KeyRegular,
  PanelLeftRegular,
  PersonRegular,
  PuzzlePieceRegular,
  SettingsRegular,
  WeatherSunnyRegular,
} from "@fluentui/react-icons";
import { useEffect, useState, type FormEvent, type ReactElement, type ReactNode } from "react";
import type { Locale, MessageKey } from "../i18n";
import type { OidcAction } from "../browserAuth";
import { BrandIcon } from "../BrandIcon";
import { UserAvatar } from "../UserAvatar";
import type { Organization, Principal } from "../types";

export type AppView = "workspaces" | "injections" | "plugins" | "administration" | "audit" | "settings";

const useStyles = makeStyles({
  app: {
    display: "grid",
    gridTemplateColumns: "minmax(232px, 272px) minmax(0, 1fr)",
    minHeight: "100vh",
    backgroundColor: tokens.colorNeutralBackground2,
    color: tokens.colorNeutralForeground1,
    "@media (max-width: 900px)": { display: "block" },
  },
  sidebar: {
    position: "sticky",
    top: 0,
    alignSelf: "start",
    height: "100vh",
    display: "flex",
    flexDirection: "column",
    gap: tokens.spacingVerticalXL,
    padding: tokens.spacingVerticalXXL + " " + tokens.spacingHorizontalL,
    borderRight: tokens.strokeWidthThin + " solid " + tokens.colorNeutralStroke2,
    backgroundColor: tokens.colorNeutralBackground1,
    "@media (max-width: 900px)": { display: "none" },
  },
  brand: {
    display: "flex",
    alignItems: "center",
    gap: tokens.spacingHorizontalM,
    padding: "0 " + tokens.spacingHorizontalS,
  },
  brandCopy: {
    minWidth: 0,
    display: "grid",
    gap: tokens.spacingVerticalXXS,
  },
  brandName: { fontSize: tokens.fontSizeBase400, lineHeight: tokens.lineHeightBase400 },
  brandCaption: { color: tokens.colorNeutralForeground3, fontSize: tokens.fontSizeBase200 },
  nav: { display: "grid", gap: tokens.spacingVerticalXS },
  navButton: { justifyContent: "flex-start", width: "100%", minHeight: "42px" },
  content: { minWidth: 0 },
  topbar: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: tokens.spacingHorizontalL,
    minHeight: "76px",
    padding: tokens.spacingVerticalM + " " + tokens.spacingHorizontalXXL,
    borderBottom: tokens.strokeWidthThin + " solid " + tokens.colorNeutralStroke2,
    backgroundColor: tokens.colorNeutralBackground1,
    "@media (max-width: 900px)": { paddingInline: tokens.spacingHorizontalL },
    "@media (max-width: 560px)": { alignItems: "center", paddingBlock: tokens.spacingVerticalM },
  },
  org: {
    minWidth: 0,
    display: "grid",
    gap: tokens.spacingVerticalXXS,
    "@media (max-width: 560px)": { flex: "1 1 auto", maxWidth: "calc(100% - 116px)" },
  },
  orgLabel: { color: tokens.colorNeutralForeground3, fontSize: tokens.fontSizeBase200 },
  orgName: { overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
  topbarActions: {
    display: "flex",
    alignItems: "center",
    gap: tokens.spacingHorizontalS,
    "@media (max-width: 560px)": { gap: tokens.spacingHorizontalXS },
  },
  userTrigger: {
    maxWidth: "240px",
    justifyContent: "flex-start",
    textAlign: "left",
    "@media (max-width: 560px)": { maxWidth: "48px", paddingInline: tokens.spacingHorizontalXS },
  },
  userTriggerContent: {
    minWidth: 0,
    display: "grid",
    gap: tokens.spacingVerticalXXS,
    "@media (max-width: 560px)": { display: "none" },
  },
  userName: { overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
  userRole: { color: tokens.colorNeutralForeground3, fontSize: tokens.fontSizeBase200 },
  main: { minWidth: 0 },
  loginPage: {
    minHeight: "100vh",
    display: "grid",
    placeItems: "center",
    padding: tokens.spacingHorizontalL,
    backgroundColor: tokens.colorNeutralBackground2,
    "@media (max-width: 560px)": { padding: tokens.spacingHorizontalS },
  },
  loginCard: { width: "min(440px, 100%)", "@media (max-width: 560px)": { boxShadow: "none" } },
  loginError: { width: "100%" },
  loginHint: { color: tokens.colorNeutralForeground2 },
  loginHeader: { display: "grid", gap: tokens.spacingVerticalM },
  loginBrand: { display: "flex", alignItems: "center", gap: tokens.spacingHorizontalM },
  loginControls: { display: "flex", justifyContent: "flex-end", gap: tokens.spacingHorizontalS },
  loginForm: { display: "grid", gap: tokens.spacingVerticalL },
  loading: {
    minHeight: "min(56vh, 480px)",
    display: "grid",
    placeItems: "center",
    gap: tokens.spacingVerticalM,
    padding: tokens.spacingHorizontalL,
    color: tokens.colorNeutralForeground2,
  },
  loadingCard: { display: "grid", justifyItems: "center", gap: tokens.spacingVerticalM, padding: tokens.spacingHorizontalXXL },
  emptyPage: {
    minHeight: "calc(100vh - 76px)",
    display: "grid",
    placeContent: "center",
    justifyItems: "center",
    gap: tokens.spacingVerticalM,
    padding: tokens.spacingHorizontalL,
    textAlign: "center",
  },
  emptyText: { maxWidth: "440px", color: tokens.colorNeutralForeground2 },
  drawerNav: { display: "grid", gap: tokens.spacingVerticalXS },
  drawerTools: {
    display: "grid",
    gap: tokens.spacingVerticalM,
    marginTop: tokens.spacingVerticalXL,
    paddingTop: tokens.spacingVerticalL,
    borderTop: tokens.strokeWidthThin + " solid " + tokens.colorNeutralStroke2,
  },
  drawerLanguage: { width: "100%" },
  mobileMenu: { display: "none", "@media (max-width: 900px)": { display: "inline-flex" } },
  desktopOnly: { display: "inline-flex", "@media (max-width: 900px)": { display: "none" } },
});

const viewIcons: Record<AppView, ReactElement> = {
  workspaces: <HomeRegular />,
  injections: <KeyRegular />,
  plugins: <PuzzlePieceRegular />,
  administration: <AppsRegular />,
  audit: <HistoryRegular />,
  settings: <SettingsRegular />,
};

type Translation = (key: MessageKey) => string;

export function ThemeToggle({ themeMode, onToggleTheme, t }: { themeMode: "light" | "dark"; onToggleTheme: () => void; t: Translation }) {
  const [tooltipVisible, setTooltipVisible] = useState(false);
  const label = themeMode === "dark" ? t("themeLight") : t("themeDark");
  return (
    <Tooltip content={label} relationship="label" visible={tooltipVisible} onVisibleChange={(_, data) => setTooltipVisible(data.visible)}>
      <Button
        appearance="subtle"
        icon={themeMode === "dark" ? <WeatherSunnyRegular /> : <DarkThemeRegular />}
        aria-label={label}
        onClick={() => { setTooltipVisible(false); onToggleTheme(); }}
      />
    </Tooltip>
  );
}

interface LanguagePickerProps {
  locale: Locale;
  setLocale: (locale: Locale) => void;
  t: Translation;
  compact?: boolean;
  className?: string;
}

export function LanguagePicker({ locale, setLocale, t, compact = false, className }: LanguagePickerProps) {
  return (
    <Dropdown
      className={className}
      aria-label={t("language")}
      value={locale === "zh-CN" ? t("languageChinese") : locale === "ru" ? t("languageRussian") : t("languageEnglish")}
      selectedOptions={[locale]}
      onOptionSelect={(_, data) => { if (data.optionValue) setLocale(data.optionValue as Locale); }}
      size="small"
      appearance={compact ? "underline" : "outline"}
    >
      <Option value="zh-CN">{t("languageChinese")}</Option>
      <Option value="en">{t("languageEnglish")}</Option>
      <Option value="ru">{t("languageRussian")}</Option>
    </Dropdown>
  );
}

export type NoticeIntent = "info" | "success" | "warning" | "error";

export interface AppNotice {
  id: number;
  message: string;
  intent: NoticeIntent;
}

interface LoginScreenProps {
  locale: Locale;
  setLocale: (locale: Locale) => void;
  themeMode: "light" | "dark";
  onToggleTheme: () => void;
  tokenDraft: string;
  setTokenDraft: (value: string) => void;
  onSubmit: (event: FormEvent) => void;
  loading: boolean;
  allowKeySignIn: boolean;
  onRetryStatus?: () => void;
  fatal: string;
  success?: string;
  /** Overrides the sign-in title, e.g. on the port-mapping launch flow. */
  title?: MessageKey;
  /** Extra context line above the sign-in actions. */
  hint?: MessageKey;
  /** Optional way out of a wrapped flow, shown below the form. */
  onBack?: () => void;
  backLabel?: MessageKey;
  sso?: {
    busy: boolean;
    proofAction: "bind" | "unbind" | null;
    unbound: boolean;
    onStart: (action: OidcAction) => void;
    onCancel: () => void;
  };
  t: Translation;
}

export function LoginScreen(props: LoginScreenProps) {
  const classes = useStyles();
  const { sso, t } = props;
  const proofAction = sso?.proofAction;
  const credentialLabel = t(proofAction ? "ssoAccountKey" : "token");
  const feedback = (props.fatal || props.success) && <MessageBar className={classes.loginError} intent={props.fatal ? "error" : "success"} role={props.fatal ? "alert" : "status"}><MessageBarBody>{props.fatal || props.success}</MessageBarBody></MessageBar>;
  return (
    <main className={classes.loginPage}>
      <Card className={classes.loginCard} size="large">
        <CardHeader
          header={
            <div className={classes.loginHeader}>
              <div className={classes.loginBrand}><BrandIcon size={48} /><div className={classes.brandCopy}><Body1Strong>Memeloop</Body1Strong><span className={classes.brandCaption}>Workspace Control</span></div></div>
              <Subtitle1>{t(proofAction === "bind" ? "ssoBind" : proofAction === "unbind" ? "ssoUnbind" : props.title ?? "loginTitle")}</Subtitle1>
            </div>
          }
          action={<div className={classes.loginControls}><LanguagePicker locale={props.locale} setLocale={props.setLocale} t={props.t} compact /><ThemeToggle themeMode={props.themeMode} onToggleTheme={props.onToggleTheme} t={props.t} /></div>}
        />
        {feedback}
        {props.hint && !proofAction && <Body1 className={classes.loginHint}>{t(props.hint)}</Body1>}
        {props.onRetryStatus && <Button type="button" appearance="primary" size="large" onClick={props.onRetryStatus}>{t("retry")}</Button>}
        {sso && !proofAction && <Button type="button" appearance="primary" size="large" disabled={sso.busy || props.loading} onClick={() => sso.onStart("login")}>{t("ssoSignIn")}</Button>}
        {(props.allowKeySignIn || proofAction) && <form className={classes.loginForm} onSubmit={props.onSubmit}>
          <Field label={credentialLabel} required hint={t(proofAction ? "ssoProofHint" : "tokenPlaceholder")}>
            <Input aria-label={credentialLabel} autoFocus type="password" autoComplete={proofAction ? "off" : "current-password"} minLength={32} required disabled={sso?.busy} value={props.tokenDraft} onChange={(_, data) => props.setTokenDraft(data.value)} />
          </Field>
          <Button type="submit" appearance="primary" size="large" disabled={props.loading || sso?.busy}>{t(proofAction ? (props.loading ? "ssoConfirming" : "ssoConfirm") : props.loading ? "signingIn" : "signIn")}</Button>
        </form>}
        {sso && proofAction && <Button type="button" appearance="subtle" disabled={sso.busy} onClick={sso.onCancel}>{t("cancel")}</Button>}
        {sso?.unbound && !proofAction && <Button type="button" appearance="subtle" disabled={sso.busy} onClick={() => sso.onStart("bind")}>{t("ssoBind")}</Button>}
        {props.onBack && props.backLabel && <Button type="button" appearance="subtle" disabled={sso?.busy} onClick={props.onBack}>{t(props.backLabel)}</Button>}
      </Card>
    </main>
  );
}

interface AppShellProps {
  children: ReactNode;
  view: AppView;
  onViewChange: (view: AppView) => void;
  locale: Locale;
  setLocale: (locale: Locale) => void;
  themeMode: "light" | "dark";
  onToggleTheme: () => void;
  principal: Principal;
  currentOrganization?: Organization;
  organizationRole?: string;
  canOpenAdministration: boolean;
  canManageGlobalState: boolean;
  canManageOrganizationState: boolean;
  onLogout: () => void;
  onUnlink?: () => void;
  notice: AppNotice | null;
  t: Translation;
}

export function AppShell(props: AppShellProps) {
  const classes = useStyles();
  const toasterId = useId("mwc-toaster");
  const { dispatchToast, dismissToast } = useToastController(toasterId);
  const [mobileOpen, setMobileOpen] = useState(false);

  useEffect(() => {
    if (!props.notice) return;
    const toastId = `mwc-notice-${props.notice.intent}-${props.notice.message}`;
    dispatchToast(
      <Toast><ToastTitle action={<Button appearance="subtle" size="small" icon={<DismissRegular />} aria-label={props.t("close")} onClick={() => dismissToast(toastId)} />}>{props.notice.message}</ToastTitle></Toast>,
      { toastId, intent: props.notice.intent, timeout: props.notice.intent === "error" ? 8000 : 5000 },
    );
  }, [dispatchToast, dismissToast, props.notice, props.t]);

  const canShowPlugins = props.canManageGlobalState || props.canManageOrganizationState;
  const nav = (
    <nav className={classes.nav} aria-label={props.t("primaryNavigation")}>
      <NavItem view="workspaces" current={props.view} onSelect={props.onViewChange} t={props.t} />
      <NavItem view="injections" current={props.view} onSelect={props.onViewChange} t={props.t} />
      {canShowPlugins && <NavItem view="plugins" current={props.view} onSelect={props.onViewChange} t={props.t} />}
      {canShowPlugins && <NavItem view="audit" current={props.view} onSelect={props.onViewChange} t={props.t} />}
      <NavItem view="settings" current={props.view} onSelect={props.onViewChange} t={props.t} />
    </nav>
  );

  return (
    <div className={classes.app}>
      <aside className={classes.sidebar} aria-label={props.t("appName")}>
        <Brand classes={classes} />
        {nav}
      </aside>
      <div className={classes.content}>
        <header className={classes.topbar}>
          <Tooltip content={props.t("menu")} relationship="label"><Button className={classes.mobileMenu} appearance="subtle" icon={<PanelLeftRegular />} aria-label={props.t("menu")} onClick={() => setMobileOpen(true)} /></Tooltip>
          <div className={classes.org}><span className={classes.orgLabel}>{props.t("currentOrganization")}</span><Body1Strong className={classes.orgName}>{props.currentOrganization?.name ?? props.t("noOrganization")}</Body1Strong></div>
          <div className={classes.topbarActions}>
            <div className={classes.desktopOnly}><LanguagePicker locale={props.locale} setLocale={props.setLocale} t={props.t} compact /></div>
            <ThemeToggle themeMode={props.themeMode} onToggleTheme={props.onToggleTheme} t={props.t} />
            <UserMenu principal={props.principal} organizationRole={props.organizationRole} onSettings={() => props.onViewChange("settings")} onLogout={props.onLogout} onUnlink={props.onUnlink} t={props.t} classes={classes} />
          </div>
        </header>
        <main className={classes.main}>{props.children}</main>
      </div>
      <Drawer type="overlay" separator open={mobileOpen} onOpenChange={(_, data) => setMobileOpen(data.open)} position="start">
        <DrawerHeader><DrawerHeaderTitle action={<Button appearance="subtle" icon={<DismissRegular />} aria-label={props.t("close")} onClick={() => setMobileOpen(false)} />}>Memeloop</DrawerHeaderTitle></DrawerHeader>
        <DrawerBody>
          <div className={classes.drawerNav}>{nav}</div>
          <div className={classes.drawerTools}>
            <LanguagePicker locale={props.locale} setLocale={props.setLocale} t={props.t} className={classes.drawerLanguage} />
          </div>
        </DrawerBody>
      </Drawer>
      <Toaster toasterId={toasterId} position="top-end" />
    </div>
  );
}

function Brand({ classes }: { classes: ReturnType<typeof useStyles> }) {
  return <div className={classes.brand}><BrandIcon /><div className={classes.brandCopy}><Body1Strong className={classes.brandName}>Memeloop</Body1Strong><span className={classes.brandCaption}>Workspace Control</span></div></div>;
}

function NavItem({ view, current, onSelect, t }: { view: AppView; current: AppView; onSelect: (view: AppView) => void; t: Translation }) {
  const labels: Record<AppView, MessageKey> = { workspaces: "workspaces", injections: "credentials", plugins: "pluginsTitle", administration: "administration", audit: "audit", settings: "settings" };
  return <Button className={useStyles().navButton} appearance={view === current ? "secondary" : "subtle"} icon={viewIcons[view]} aria-current={view === current ? "page" : undefined} onClick={() => onSelect(view)}>{t(labels[view])}</Button>;
}

function UserMenu({ principal, organizationRole, onSettings, onLogout, onUnlink, t, classes }: { principal: Principal; organizationRole?: string; onSettings: () => void; onLogout: () => void; onUnlink?: () => void; t: Translation; classes: ReturnType<typeof useStyles> }) {
  return <Menu><MenuTrigger disableButtonEnhancement><Button className={classes.userTrigger} appearance="subtle" icon={<Avatar name={principal.display_name} image={{ src: principal.avatar_url ?? undefined }} />} iconPosition="before"><span className={classes.userTriggerContent}><Body1Strong className={classes.userName}>{principal.display_name}</Body1Strong><span className={classes.userRole}>{principal.system_admin ? t("systemAdmin") : organizationRole === "organization_admin" ? t("organizationAdmin") : t("organizationMember")}</span></span></Button></MenuTrigger><MenuPopover><MenuList><MenuItem icon={<PersonRegular />} onClick={onSettings}>{t("settings")}</MenuItem>{onUnlink && <MenuItem onClick={onUnlink}>{t("ssoUnbind")}</MenuItem>}<MenuItem icon={<ArrowExitRegular />} onClick={onLogout}>{t("logout")}</MenuItem></MenuList></MenuPopover></Menu>;
}

export function LoadingView({ label }: { label: string }) {
  const classes = useStyles();
  return <div className={classes.loading} role="status" aria-label={label}><Card className={classes.loadingCard}><Spinner size="medium" /><Body1>{label}</Body1></Card></div>;
}

export function EmptyOrganization({ systemAdmin, t }: { systemAdmin: boolean; t: Translation }) {
  const classes = useStyles();
  return <div className={classes.emptyPage}><Card><CardPreview><BrandIcon size={54} /></CardPreview><CardHeader header={<Subtitle1>{t("noOrganization")}</Subtitle1>} description={<span className={classes.emptyText}>{systemAdmin ? t("noOrganizationAdmin") : t("noOrganizationMember")}</span>} /><CardFooter><Button as="a" href="/api/v1/openapi.json" target="_blank" rel="noreferrer" appearance="primary">{t("viewOpenApi")}</Button></CardFooter></Card></div>;
}
