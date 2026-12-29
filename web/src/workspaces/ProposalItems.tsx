import { Caption1, Checkbox, makeStyles } from "@fluentui/react-components";

import { useI18n } from "../i18n";
import { formatBytes } from "../shared";

export interface ProposalItem {
  target: string;
  reason: string;
  estimated_bytes: number;
  recovery: string;
}

const useStyles = makeStyles({
  list: {
    display: "flex",
    flexDirection: "column",
    gap: "8px",
    margin: 0,
    padding: 0,
    listStyle: "none",
    overflowWrap: "anywhere",
  },
  details: {
    display: "flex",
    flexDirection: "column",
    gap: "2px",
    paddingLeft: "28px",
  },
});

export function ProposalItems({ items, selected, onChange }: { items: ProposalItem[]; selected: number[]; onChange: (indices: number[]) => void }) {
  const { t } = useI18n();
  const styles = useStyles();

  const toggle = (index: number, checked: boolean) => {
    onChange(checked ? [...selected, index] : selected.filter((i) => i !== index));
  };

  return (
    <ul className={styles.list}>
      {items.map((item, index) => (
        <li key={index}>
          <Checkbox
            label={`${index + 1}. ${item.target}`}
            checked={selected.includes(index)}
            onChange={(_, data) => toggle(index, data.checked === true)}
          />
          <div className={styles.details}>
            <Caption1>{t("cleanupReason")}: {item.reason}</Caption1>
            <Caption1>{t("cleanupEstimate")}: {formatBytes(item.estimated_bytes)}</Caption1>
            <Caption1>{t("cleanupRecovery")}: {item.recovery}</Caption1>
          </div>
        </li>
      ))}
    </ul>
  );
}
