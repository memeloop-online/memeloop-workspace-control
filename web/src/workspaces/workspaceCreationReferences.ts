import type { StoredInjection, WorkspaceTemplate } from "../types";

export function creationReferenceChoices(
  template: WorkspaceTemplate | undefined,
  organizationId: string,
  ownerId: string,
  organization: StoredInjection[],
  user: StoredInjection[],
) {
  if (!template) return { organization: [], user: [] };
  // The selection labels are the ones available before a workspace exists.
  const labels: Record<string, string> = {
    organization_id: organizationId,
    owner_id: ownerId,
    template_id: template.id,
    image: template.image,
    access_mode: template.access_mode,
  };
  const matches = (item: StoredInjection) =>
    (item.template_selector === null || item.template_selector === "*" || item.template_selector === template.id)
    && Object.entries(item.labels).every(([key, value]) => Object.hasOwn(labels, key) && labels[key] === value);

  return {
    organization: organization.filter((item) => item.scope_id === organizationId && matches(item)),
    user: user.filter((item) => item.scope_id === ownerId && matches(item)),
  };
}

export function availableReferenceKeys(items: StoredInjection[], selected: string[]) {
  return selected.filter((key) => items.some((item) => item.key === key));
}
