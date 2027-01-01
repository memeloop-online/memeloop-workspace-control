import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { parseAllDocuments } from "../web/node_modules/yaml/dist/index.js";

const [enabledPath, disabledPath] = process.argv.slice(2);
assert(enabledPath && disabledPath, "provide enabled and disabled Helm render paths");

function documents(yaml: string) {
  return parseAllDocuments(yaml).map((document) => {
    assert.equal(document.errors.length, 0, `invalid rendered YAML: ${document.errors}`);
    return document.toJS();
  }).filter(Boolean);
}

function permitsFilters(rule: { apiGroups?: string[]; resources?: string[] }) {
  return rule.apiGroups?.some((group) => ["*", "networking.istio.io"].includes(group))
    && rule.resources?.some((resource) => ["*", "envoyfilters"].includes(resource));
}

const enabled = documents(readFileSync(enabledPath, "utf8"));
const disabled = documents(readFileSync(disabledPath, "utf8"));
for (const rendered of [enabled, disabled]) {
  const rules = rendered.filter((document) => document.kind === "WasmPlugin")
    .flatMap((document) => document.spec?.matchRules ?? []);
  const mappingRules = rules.filter((rule) => rule.config?.http_service?.endpoint?.path
    === "/api/v1/internal/port-mappings/authorize");
  assert.equal(mappingRules.length, 1, "port mappings need exactly one authentication rule");
  const rule = mappingRules[0];
  assert.deepEqual(rule.domain, ["*.example.com"]);
  assert.equal(rule.config.failure_mode_allow, false);
  assert.deepEqual(rule.config.match_list, [{
    match_rule_domain: "p-*.example.com",
    match_rule_path: "/",
    match_rule_type: "prefix",
  }], "custom mapping labels require authentication without intercepting other services sharing the suffix");
  const service = rule.config.http_service;
  assert.equal(service.endpoint_mode, "forward_auth", "Higress must supply the original X-Forwarded-Method");
  assert.deepEqual(service.authorization_request.allowed_headers,
    ["cookie", "accept", "sec-fetch-mode", "sec-fetch-dest"].map((exact) => ({ exact })));
  assert.deepEqual(service.authorization_response.allowed_client_headers,
    ["content-type", "set-cookie", "location", "cache-control", "referrer-policy"].map((exact) => ({ exact })));

  const controlPlane = rendered.flatMap((document) => document.spec?.template?.spec?.containers ?? [])
    .find((container) => container.name === "control-plane");
  assert.equal(controlPlane?.env.find((entry) => entry.name === "MWC_PORT_LOGIN_ORIGIN")?.value,
    "https://workspaces.example.com");
}
for (const document of [...enabled, ...disabled]) {
  if (document.kind === "ClusterRole") {
    assert(!document.rules?.some(permitsFilters), "gateway filter permissions must not be cluster-wide");
  }
}

const roles = enabled.filter((document) => document.kind === "Role" && document.rules?.some(permitsFilters));
assert.equal(roles.length, 1, "enabled deployment needs exactly one gateway Role");
const role = roles[0];
assert.equal(role.metadata.namespace, "higress-system");
assert.deepEqual(role.rules, [{
  apiGroups: ["networking.istio.io"],
  resources: ["envoyfilters"],
  verbs: ["get", "list", "create", "patch", "delete"],
}]);
const bindings = enabled.filter((document) => document.kind === "RoleBinding"
  && document.roleRef?.name === role.metadata.name);
assert.equal(bindings.length, 1);
assert.equal(bindings[0].metadata.namespace, role.metadata.namespace);
assert.equal(bindings[0].roleRef.kind, "Role");
assert.equal(bindings[0].subjects.length, 1);
const subject = bindings[0].subjects[0];
assert.equal(subject.kind, "ServiceAccount");
assert.equal(subject.namespace, "memeloop-workspace-control");
assert(enabled.some((document) => document.kind === "ServiceAccount" && document.metadata.name === subject.name));
assert(!disabled.some((document) => document.kind === "Role" && document.rules?.some(permitsFilters)),
  "disabled deployment must not require a gateway Role");
console.log("ttyd mTLS RBAC render checks passed");

const namespace = "memeloop-workspace-control";
const chart = "deploy/helm/memeloop-workspace-control";
const controller = "mwc-public-a";
const serviceName = `${controller}-workspace-ports`;
const selector = { "app.kubernetes.io/name": "memeloop-workspace-control", "app.kubernetes.io/instance": controller };

function renderPublic(overrides: string) {
  const helm = existsSync("linux-amd64/helm") ? "linux-amd64/helm" : "helm";
  return documents(execFileSync(helm, [
    "template", "public", chart, "--namespace", namespace,
    "-f", `${chart}/values.example.yaml`, "--set", overrides,
  ], { encoding: "utf8" }));
}

const snatIPs = ["192.0.2.10", "2001:db8::1"];
const snat = `workspace.portApiSnatIPs={${snatIPs.join(",")}}`;
const withSnat = renderPublic(snat);
const noMappings = renderPublic(`public.portMappingDomain=,${snat}`);
const namespaced = renderPublic(`serviceAccount.rbacScope=namespace,workspace.clusterAccess=false,${snat}`);
for (const rendered of [noMappings, namespaced]) {
  assert.doesNotMatch(JSON.stringify(rendered), /MWC_WORKSPACE_PORT_API|workspace-ports|\b8082\b|tokenreviews/);
}

for (const rendered of [withSnat, namespaced]) {
  const name = `${controller}-workspace-resize`;
  const grants = rendered.filter((doc) => ["Role", "ClusterRole"].includes(doc.kind))
    .flatMap((doc) => doc.rules.filter((rule) =>
      rule.apiGroups?.some((group) => ["discovery.k8s.io", "*"].includes(group))
      && rule.resources?.some((resource) => ["endpointslices", "*"].includes(resource)))
      .map((rule) => ({ kind: doc.kind, name: doc.metadata.name, namespace: doc.metadata.namespace, rule })));
  assert.deepEqual(grants, [{
    kind: "Role", name, namespace,
    rule: { apiGroups: ["discovery.k8s.io"], resources: ["endpointslices"], verbs: ["list"] },
  }]);
  const bindings = rendered.filter((doc) => doc.kind === "RoleBinding" && doc.roleRef.name === name);
  assert.deepEqual(bindings.map((doc) => [doc.metadata.namespace, doc.roleRef.kind, doc.subjects]),
    [[namespace, "Role", [{ kind: "ServiceAccount", name: controller, namespace }]]]);
}

const fallback = "workspace.scratchFallback.storageClassName=alternate,workspace.scratchFallback.capacityNamespace=topolvm-system";
const helper = `workspace.storageShrink.helperImage=helper@sha256:${"a".repeat(64)},workspace.storageShrink.xattrPolicy=posix-user`;
const helperWithSnat = `${helper},workspace.storageShrink.sourceNodeSnat=true`;
const fallbackOnly = renderPublic(fallback);
function nodeVerbs(rendered: ReturnType<typeof renderPublic>) {
  return rendered.filter((doc) => doc.kind === "ClusterRole" && doc.metadata.name === controller)
    .flatMap((doc) => doc.rules).filter((rule) => rule.resources.includes("nodes"))
    .flatMap((rule) => rule.verbs).sort();
}
assert.deepEqual(nodeVerbs(namespaced), []);
assert.throws(() => renderPublic(`serviceAccount.rbacScope=namespace,workspace.clusterAccess=false,${fallback}`),
  /workspace\.scratchFallback requires cluster RBAC/);
assert.deepEqual(nodeVerbs(noMappings), ["get"]);
assert.deepEqual(nodeVerbs(fallbackOnly), ["get", "list"]);
assert.deepEqual(nodeVerbs(renderPublic(helper)), ["get", "list"]);
assert.deepEqual(nodeVerbs(renderPublic(helperWithSnat)), ["get", "list"]);
assert.deepEqual(nodeVerbs(renderPublic(`${helperWithSnat},${fallback}`)), ["get", "list"]);
const capacityRoles = fallbackOnly.filter((doc) => ["Role", "ClusterRole"].includes(doc.kind)
  && doc.rules.some((rule) => rule.resources.includes("csistoragecapacities")));
assert.equal(capacityRoles.length, 1);
assert.equal(capacityRoles[0].kind, "Role");
assert.equal(capacityRoles[0].metadata.namespace, "topolvm-system");
assert.deepEqual(capacityRoles[0].rules, [{
  apiGroups: ["storage.k8s.io"], resources: ["csistoragecapacities"], verbs: ["list"],
}]);

const basePolicy = noMappings.find((doc) => doc.kind === "NetworkPolicy").spec;
for (const [rendered, baseline] of [
  [enabled, noMappings],
  [disabled, noMappings],
  [withSnat, noMappings],
  [renderPublic("workspace.clusterAccess=false"), renderPublic("workspace.clusterAccess=false,public.portMappingDomain=")],
]) {
  const baseRole = baseline.find((doc) => doc.kind === "ClusterRole");
  assert.deepEqual(rendered.find((doc) => doc.kind === "ClusterRole" && doc.metadata.name === controller).rules, [
    ...baseRole.rules, { apiGroups: ["authentication.k8s.io"], resources: ["tokenreviews"], verbs: ["create"] },
  ]);
  const bindings = rendered.filter((doc) => doc.kind === "ClusterRoleBinding" && doc.roleRef.name === controller);
  assert.deepEqual(bindings.flatMap((doc) => doc.subjects), [{ kind: "ServiceAccount", name: controller, namespace }]);
  const service = rendered.find((doc) => doc.kind === "Service" && doc.metadata.name === serviceName);
  assert.deepEqual(service.spec, {
    type: "ClusterIP", selector,
    ports: [{ name: "workspace-ports", protocol: "TCP", port: 8082, targetPort: "workspace-ports" }],
  });
  const plane = rendered.find((doc) => doc.kind === "Deployment" && doc.metadata.name === controller);
  const container = plane.spec.template.spec.containers.find((item) => item.name === "control-plane");
  assert.deepEqual(container.ports.filter((port) => port.containerPort === 8082),
    [{ name: "workspace-ports", protocol: "TCP", containerPort: 8082 }]);
  assert.deepEqual(container.env.filter((entry) => entry.name === "MWC_WORKSPACE_PORT_API"), [{
    name: "MWC_WORKSPACE_PORT_API", value: `http://${serviceName}.${namespace}.svc:8082/api/v1/self/port-mappings`,
  }]);
  assert.deepEqual(container.env.filter((entry) => entry.name === "MWC_WORKSPACE_PORT_API_SNAT_IPS_JSON"),
    rendered === withSnat ? [{ name: "MWC_WORKSPACE_PORT_API_SNAT_IPS_JSON", value: JSON.stringify(snatIPs) }] : []);
  const nodePeers = rendered === withSnat
    ? [{ ipBlock: { cidr: "192.0.2.10/32" } }, { ipBlock: { cidr: "2001:db8::1/128" } }] : [];
  const other = rendered.filter((doc) => doc !== service &&
    (["Service", "Ingress", "WasmPlugin"].includes(doc.kind) || doc.kind.endsWith("Route")));
  assert.doesNotMatch(JSON.stringify(other), /workspace-ports|\b8082\b|\/api\/v1\/self\/port-mappings/);
  assert.deepEqual(rendered.filter((doc) => doc.kind === "NetworkPolicy").map((doc) => doc.spec), [{
    podSelector: { matchLabels: selector },
    policyTypes: ["Ingress"],
    ingress: [...basePolicy.ingress, {
      from: [{ podSelector: {
        matchLabels: {
          "app.kubernetes.io/component": "workspace",
          "app.kubernetes.io/managed-by": "memeloop-workspace-control",
          "workspace.memeloop.dev/owner-installation": "public-a",
        },
        matchExpressions: [{ key: "workspace.memeloop.dev/workspace-id", operator: "Exists" }],
      } }, ...nodePeers],
      ports: [{ protocol: "TCP", port: 8082 }],
    }],
  }]);
}
console.log("workspace port API isolation render checks passed");
