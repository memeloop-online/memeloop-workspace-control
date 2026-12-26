import {
  Body1,
  Body1Strong,
  Button,
  Card,
  CardHeader,
  MessageBar,
  MessageBarBody,
  Spinner,
  Subtitle1,
  makeStyles,
  tokens,
} from "@fluentui/react-components";
import { BrandIcon } from "./BrandIcon";
import { LanguagePicker, ThemeToggle } from "./design-system/AppShell";
import type { Locale, MessageKey } from "./i18n";

const useStyles = makeStyles({
  page: {
    minHeight: "100vh",
    display: "grid",
    placeItems: "center",
    padding: tokens.spacingHorizontalL,
    backgroundColor: tokens.colorNeutralBackground2,
    "@media (max-width: 560px)": { padding: tokens.spacingHorizontalS },
  },
  card: { width: "min(480px, 100%)", "@media (max-width: 560px)": { boxShadow: "none" } },
  header: { display: "grid", gap: tokens.spacingVerticalM },
  brand: { display: "flex", alignItems: "center", gap: tokens.spacingHorizontalM },
  brandCopy: { minWidth: 0, display: "grid", gap: tokens.spacingVerticalXXS },
  brandCaption: { color: tokens.colorNeutralForeground3, fontSize: tokens.fontSizeBase200 },
  controls: { display: "flex", justifyContent: "flex-end", gap: tokens.spacingHorizontalS },
  error: { width: "100%" },
  opening: {
    display: "grid",
    justifyItems: "center",
    gap: tokens.spacingVerticalM,
    paddingBlock: tokens.spacingVerticalXXL,
    textAlign: "center",
    color: tokens.colorNeutralForeground2,
  },
});

interface PortMappingLandingProps {
  locale: Locale;
  setLocale: (locale: Locale) => void;
  themeMode: "light" | "dark";
  onToggleTheme: () => void;
  /** Translated explanation of a failed launch attempt, when any. */
  error: string | null;
  /** Re-attempts the one-time launch after a failure. */
  onRetry?: () => void;
  /** Leaves the launch flow and returns to the regular console. */
  onExit?: () => void;
  t: (key: MessageKey) => string;
}

/**
 * Standalone page for a copied port-mapping link that the gateway bounced to
 * the console. It only covers waiting for the launch and recovering from a
 * failed attempt; sign-in and binding reuse the regular LoginScreen. The
 * workspaces home is never rendered underneath.
 */
export function PortMappingLanding(props: PortMappingLandingProps) {
  const classes = useStyles();
  const { error, t } = props;
  return (
    <main className={classes.page}>
      <Card className={classes.card} size="large">
        <CardHeader
          header={
            <div className={classes.header}>
              <div className={classes.brand}>
                <BrandIcon size={48} />
                <div className={classes.brandCopy}><Body1Strong>Memeloop</Body1Strong><span className={classes.brandCaption}>Workspace Control</span></div>
              </div>
              <Subtitle1>{t("portMappingLandingTitle")}</Subtitle1>
            </div>
          }
          action={<div className={classes.controls}><LanguagePicker locale={props.locale} setLocale={props.setLocale} t={t} compact /><ThemeToggle themeMode={props.themeMode} onToggleTheme={props.onToggleTheme} t={t} /></div>}
        />
        {error ? (
          <>
            <MessageBar className={classes.error} intent="error" role="alert"><MessageBarBody>{error}</MessageBarBody></MessageBar>
            {props.onRetry && <Button type="button" appearance="primary" size="large" onClick={props.onRetry}>{t("retry")}</Button>}
            {props.onExit && <Button type="button" appearance="subtle" onClick={props.onExit}>{t("portMappingLandingConsole")}</Button>}
          </>
        ) : (
          <div className={classes.opening}>
            <Spinner size="large" aria-label={t("loading")} />
            <Body1>{t("portMappingLandingOpening")}</Body1>
          </div>
        )}
      </Card>
    </main>
  );
}
