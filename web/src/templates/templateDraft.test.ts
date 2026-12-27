import assert from "node:assert/strict";
import test from "node:test";
import { MAX_VOLUME_GIB } from "../shared/volumeSize.ts";

import {
  TemplateDraftError,
  emptyTemplateDraft,
  templateDraftFromTemplate,
  templateDraftFromYaml,
  templateDraftToYaml,
} from "./templateDraft.ts";

test("numeric fields keep an empty editing state instead of coercing it to zero", () => {
  const draft = { ...emptyTemplateDraft(), requestCpu: "" };
  assert.throws(
    () => templateDraftToYaml(draft),
    (error) => error instanceof TemplateDraftError && error.code === "invalid_template_number",
  );
});

test("resource requests cannot exceed their limits", () => {
  const draft = { ...emptyTemplateDraft(), cpu: "1000", requestCpu: "1100" };
  assert.throws(
    () => templateDraftToYaml(draft),
    (error) => error instanceof TemplateDraftError && error.code === "resource_request_exceeds_limit",
  );
});

test("valid integer resource settings survive form and YAML round trips", () => {
  const draft = {
    ...emptyTemplateDraft(), name: "resource settings",
    cpu: "2001", memory: "4100", requestCpu: "37", requestMemory: "65", gpu: "65", disk: "16385",
  };
  assert.deepEqual(templateDraftFromYaml(templateDraftToYaml(draft)), draft);
});

test("older YAML combines both capacities once and preserves unrelated template settings", () => {
  const draft = {
    ...emptyTemplateDraft(), name: "storage", disk: "20", prepullImage: true,
    storagePolicy: { use_longhorn: true }, cpuOvercommitRatio: 7, codexDaemonUid: 1001,
  };
  const split = templateDraftToYaml(draft).replace("temporary_storage_gib: 0", "temporary_storage_gib: 10");
  const combined = templateDraftFromYaml(split);
  assert.deepEqual(combined, { ...draft, disk: "30" });
  const saved = templateDraftToYaml(combined);
  assert.match(saved, /disk_gib: 30\n/u);
  assert.match(saved, /temporary_storage_gib: 0\n/u);
  assert.deepEqual(templateDraftFromYaml(saved), combined);
  assert.equal(templateDraftFromYaml(templateDraftToYaml({ ...combined, disk: "37" })).disk, "37");
});

test("new YAML uses the entered total; persisted omissions retain the API's effective capacity", () => {
  const yaml = templateDraftToYaml({ ...emptyTemplateDraft(), name: "split", disk: "20" });
  assert.equal(templateDraftFromYaml(yaml).disk, "20");
  const withoutScratch = yaml.replace("    temporary_storage_gib: 0\n", "");
  const withoutPolicy = yaml.replace("  storage_policy:\n    temporary_storage_gib: 0\n    use_longhorn: false\n", "");
  for (const source of [withoutScratch, withoutPolicy]) {
    assert.doesNotMatch(source, /temporary_storage_gib/u);
    assert.equal(templateDraftFromYaml(source).disk, "20");
    const stored = templateDraftFromTemplate({
      yaml: source, storage_policy: { temporary_storage_gib: 10, use_longhorn: false },
    });
    assert.equal(stored.disk, "30");
    assert.equal(templateDraftFromYaml(templateDraftToYaml(stored, "save")).disk, "30");
  }
});

test("only unchanged legacy disk omissions inherit the original capacity on replacement", () => {
  const explicit = templateDraftToYaml({ ...emptyTemplateDraft(), name: "old", disk: "20" });
  const yaml = explicit.replace("    temporary_storage_gib: 0\n", "");
  const original = { yaml, storage_policy: { temporary_storage_gib: 10, use_longhorn: false } };
  const renamed = templateDraftFromYaml(yaml.replace("name: old", "name: edited"), original);
  assert.equal(renamed.name, "edited");
  assert.equal(renamed.disk, "30");
  assert.equal(templateDraftFromYaml(templateDraftToYaml(renamed, "save"), original).disk, "30");
  assert.equal(templateDraftFromYaml(yaml.replace("disk_gib: 20", "disk_gib: 21"), original).disk, "21");
  assert.equal(templateDraftFromYaml(explicit, original).disk, "20");
  const split = explicit.replace("temporary_storage_gib: 0", "temporary_storage_gib: 10");
  assert.equal(templateDraftFromYaml(yaml, { ...original, yaml: split }).disk, "20");
});

test("new templates emit backend-compatible storage defaults", () => {
  const draft = { ...emptyTemplateDraft(), name: "defaults" };
  const yaml = templateDraftToYaml(draft);
  assert.match(yaml, /disk_gib: 30\n/u);
  assert.match(yaml, /temporary_storage_gib: 0\n/u);
  assert.match(yaml, /use_longhorn: false/u);
  assert.match(yaml, /allowed_node_pools:\n      - default/u);
  assert.match(yaml, /default_node_pool: default/u);
  assert.doesNotMatch(yaml, /runtime_class_name/u);
  assert.match(yaml, /egress_policy: unrestricted/u);
});

test("an omitted Longhorn flag keeps the local Home default and rejects non-boolean values", () => {
  const yaml = templateDraftToYaml({ ...emptyTemplateDraft(), name: "local-home" });
  const omitted = yaml.replace("    use_longhorn: false\n", "");
  assert.equal(templateDraftFromYaml(omitted).storagePolicy.use_longhorn, false);
  assert.throws(
    () => templateDraftFromYaml(yaml.replace("    use_longhorn: false\n", "    use_longhorn: yes\n")),
    /use_longhorn/u,
  );
});

test("internet-only egress policy round-trips through template YAML", () => {
  const draft = { ...emptyTemplateDraft(), name: "internet", egressPolicy: "internet_only" as const };
  assert.equal(templateDraftFromYaml(templateDraftToYaml(draft)).egressPolicy, "internet_only");
});

test("prepull image flag round-trips through template YAML and is omitted when disabled", () => {
  const draft = { ...emptyTemplateDraft(), name: "prepull", prepullImage: true };
  const yaml = templateDraftToYaml(draft);
  assert.match(yaml, /prepull_image: true/u);
  assert.deepEqual(templateDraftFromYaml(yaml), draft);
  assert.doesNotMatch(templateDraftToYaml({ ...draft, prepullImage: false }), /prepull_image/u);
});

test("prepull image flag only accepts a YAML boolean and defaults to false", () => {
  const yaml = templateDraftToYaml({ ...emptyTemplateDraft(), name: "prepull", prepullImage: true });
  assert.equal(templateDraftFromYaml(yaml.replace("  prepull_image: true\n", "")).prepullImage, false);
  assert.throws(
    () => templateDraftFromYaml(yaml.replace("  prepull_image: true\n", "  prepull_image: \"false\"\n")),
    /prepull_image/u,
  );
});

test("node pool placement round-trips through template YAML", () => {
  const draft = {
    ...emptyTemplateDraft(),
    name: "pools",
    allowedNodePools: ["default", "gpu-pool"],
    defaultNodePool: "gpu-pool",
  };
  const yaml = templateDraftToYaml(draft);
  assert.match(yaml, /placement:\n    allowed_node_pools:\n      - default\n      - gpu-pool\n    default_node_pool: gpu-pool/u);
  const parsed = templateDraftFromYaml(yaml);
  assert.deepEqual(parsed.allowedNodePools, draft.allowedNodePools);
  assert.equal(parsed.defaultNodePool, draft.defaultNodePool);
});

test("placement requires an allowed default node pool with valid names", () => {
  assert.throws(
    () => templateDraftToYaml({ ...emptyTemplateDraft(), allowedNodePools: [] }),
    (error) => error instanceof TemplateDraftError && error.code === "invalid_node_pool_placement",
  );
  assert.throws(
    () => templateDraftToYaml({ ...emptyTemplateDraft(), allowedNodePools: ["default"], defaultNodePool: "gpu-pool" }),
    (error) => error instanceof TemplateDraftError && error.code === "invalid_node_pool_placement",
  );
  assert.throws(
    () => templateDraftToYaml({ ...emptyTemplateDraft(), allowedNodePools: ["Invalid_Pool"], defaultNodePool: "Invalid_Pool" }),
    (error) => error instanceof TemplateDraftError && error.code === "invalid_node_pool_placement",
  );
});

test("duplicate node pools are normalized before writing YAML", () => {
  const yaml = templateDraftToYaml({ ...emptyTemplateDraft(), name: "dedup", allowedNodePools: ["default", "default"] });
  assert.deepEqual(templateDraftFromYaml(yaml).allowedNodePools, ["default"]);
});

test("browser desktop settings round-trip through template YAML and remain optional", () => {
  const draft = {
    ...emptyTemplateDraft(),
    name: "desktop",
    desktopEnabled: true,
    desktopPort: "6080",
    desktopDisplayName: "Security desktop",
  };
  const yaml = templateDraftToYaml(draft);
  assert.match(yaml, /desktop:\n    internal_port: 6080\n    display_name: Security desktop/u);
  assert.deepEqual(templateDraftFromYaml(yaml), draft);
  assert.doesNotMatch(templateDraftToYaml({ ...draft, desktopEnabled: false }), /desktop:/u);
});

test("browser desktop YAML rejects unavailable port values", () => {
  const yaml = templateDraftToYaml({ ...emptyTemplateDraft(), name: "desktop" }).replace(
    "  egress_policy: unrestricted\n",
    "  desktop:\n    internal_port: 0\n  egress_policy: unrestricted\n",
  );
  assert.throws(() => templateDraftFromYaml(yaml), /desktop\.internal_port/u);
  assert.throws(
    () => templateDraftToYaml({ ...emptyTemplateDraft(), desktopEnabled: true, desktopPort: "8080" }),
    TemplateDraftError,
  );
});

test("an optional RuntimeClass name round-trips through the template YAML", () => {
  const draft = { ...emptyTemplateDraft(), name: "sandbox", runtimeClassName: "gvisor-sandbox" };
  const yaml = templateDraftToYaml(draft);
  assert.match(yaml, /runtime_class_name: gvisor-sandbox/u);
  assert.equal(templateDraftFromYaml(yaml).runtimeClassName, "gvisor-sandbox");
});

test("the single disk accepts exact capacities up to the volume limit without clamping", () => {
  const draft = { ...emptyTemplateDraft(), name: "capacity" };
  for (const disk of ["1", "2001", String(MAX_VOLUME_GIB)]) {
    assert.equal(templateDraftFromYaml(templateDraftToYaml({ ...draft, disk }, "save")).disk, disk);
  }
  for (const disk of ["", "0", "-1", "1.5", String(MAX_VOLUME_GIB + 1)]) {
    assert.throws(() => templateDraftToYaml({ ...draft, disk }, "save"), TemplateDraftError);
  }
  const yaml = templateDraftToYaml({ ...draft, disk: String(MAX_VOLUME_GIB - 10) });
  const split = (size: string) => yaml.replace("temporary_storage_gib: 0", `temporary_storage_gib: ${size}`);
  assert.equal(templateDraftFromYaml(split("10")).disk, String(MAX_VOLUME_GIB));
  for (const size of ["-1", "1.5", "null", "false", '"10"', "[]", String(Number.MAX_SAFE_INTEGER)]) {
    assert.throws(() => templateDraftFromYaml(split(size)), TemplateDraftError);
  }
  assert.throws(() => templateDraftFromYaml(split("10").replace(`disk_gib: ${MAX_VOLUME_GIB - 10}`, "disk_gib: 0")), TemplateDraftError);
});

test("a split template over the single-disk limit stays editable until save", () => {
  const draft = { ...emptyTemplateDraft(), name: "split", disk: String(MAX_VOLUME_GIB) };
  const split = templateDraftToYaml(draft).replace("temporary_storage_gib: 0", "temporary_storage_gib: 10");
  const selected = templateDraftFromYaml(split);
  const total = String(MAX_VOLUME_GIB + 10);
  assert.equal(selected.disk, total);
  const preview = templateDraftToYaml(selected);
  assert.deepEqual(templateDraftFromYaml(preview), selected);
  assert.throws(() => templateDraftToYaml(selected, "save"), TemplateDraftError);

  const corrected = templateDraftFromYaml(preview.replace(`disk_gib: ${total}`, `disk_gib: ${draft.disk}`));
  assert.equal(templateDraftToYaml(corrected, "save"), templateDraftToYaml(draft));
});

test("template form rejects unknown fields at every schema object level", () => {
  const yaml = templateDraftToYaml({ ...emptyTemplateDraft(), name: "strict" });
  const cases = [
    yaml.replace("spec:\n", "arbitrary_typo: true\nspec:\n"),
    yaml.replace("  name: strict\n", "  name: strict\n  arbitrary_typo: true\n"),
    yaml.replace("  image: \"\"\n", "  arbitrary_typo: true\n  image: \"\"\n"),
    yaml.replace("    cpu_millis: 2000\n", "    arbitrary_typo: true\n    cpu_millis: 2000\n"),
    yaml.replace("    cpu_millis: 500\n", "    arbitrary_typo: true\n    cpu_millis: 500\n"),
    yaml.replace("    temporary_storage_gib: 0\n", "    arbitrary_typo: true\n    temporary_storage_gib: 0\n"),
  ];

  for (const candidate of cases) {
    assert.throws(() => templateDraftFromYaml(candidate), /unknown field .*arbitrary_typo/u);
  }
});

test("explicit CPU reservation overrides survive form edits and YAML round-trips", () => {
  const base = templateDraftToYaml({ ...emptyTemplateDraft(), name: "cpu-policy" });
  for (const ratio of [1, 10, 1001, 65535]) {
    const yaml = base.replace("spec:\n", `spec:\n  cpu_overcommit_ratio: ${ratio}\n`);
    const draft = templateDraftFromYaml(yaml);
    assert.equal(draft.cpuOvercommitRatio, ratio);
    const saved = templateDraftToYaml({ ...draft, name: "renamed-template" });
    assert.match(saved, new RegExp(`cpu_overcommit_ratio: ${ratio}\\n`, "u"));
    assert.equal(templateDraftFromYaml(saved).cpuOvercommitRatio, ratio);
  }
  assert.doesNotMatch(templateDraftToYaml(templateDraftFromYaml(base)), /cpu_overcommit_ratio/u);
  const inherited = templateDraftFromYaml(base.replace("spec:\n", "spec:\n  cpu_overcommit_ratio: null\n"));
  assert.equal(inherited.cpuOvercommitRatio, undefined);
  assert.doesNotMatch(templateDraftToYaml(inherited), /cpu_overcommit_ratio/u);
});

test("CPU reservation overrides reject malformed YAML values without dropping the policy", () => {
  const base = templateDraftToYaml({ ...emptyTemplateDraft(), name: "cpu-policy" });
  for (const value of ["0", "65536", "-1", "1.5", '"10"', "true", "[]", "{}", "NaN"]) {
    assert.throws(() => templateDraftFromYaml(base.replace("spec:\n", `spec:\n  cpu_overcommit_ratio: ${value}\n`)), TemplateDraftError);
  }
  for (const cpuOvercommitRatio of [0, 65536, -1, 1.5, Number.NaN, Number.POSITIVE_INFINITY]) {
    assert.throws(() => templateDraftToYaml({ ...emptyTemplateDraft(), cpuOvercommitRatio }), TemplateDraftError);
  }
});
