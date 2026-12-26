"""Render guard first, then a separate exec grant only after live CONNECT checks."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import urlencode


NAMESPACE = "memeloop-workspace-control"
ADMISSION = "admissionregistration.k8s.io/v1"
RBAC = "rbac.authorization.k8s.io"
# Nonexistent names, not a user's workspace. The second deliberately fails the regex.
PROBE = "w-0000000000000000-0"
OTHER = "w-0000000000000000-1"


def commands():
    # Match include_str! and concat! byte-for-byte, including the final newlines.
    runtime = Path(__file__).resolve().parents[2] / "src/api/runtime"

    def source(path):
        return (runtime / path).read_bytes().decode("utf-8")

    def python(helper):
        script = source("processes.py") + "\n" + source("processes/" + helper)
        return ["/usr/bin/python3", "-I", "-S", "-B", "-c", script]

    return ["/bin/sh", "-c", source("processes.sh")], python("sample.py"), python("terminate.py")


def guard(name, username, termination):
    shell, sample, terminate = commands()
    allowed = f"(!variables.input && object.command == {json.dumps(shell)})"
    if termination:
        allowed += f" || (!variables.input && object.command == {json.dumps(sample)})"
        allowed += f" || (variables.input && object.command == {json.dumps(terminate)})"
    # Scope the match only to the caller and namespace. A wrong Pod, container or
    # command must fail validation, not skip the policy.
    spec = {
        "failurePolicy": "Fail",
        "matchConstraints": {
            "matchPolicy": "Exact", "namespaceSelector": {}, "objectSelector": {},
            "resourceRules": [{
                "apiGroups": [""], "apiVersions": ["v1"], "scope": "Namespaced",
                "operations": ["CONNECT"], "resources": ["pods/exec"],
            }],
        },
        "matchConditions": [{
            "name": "controller",
            "expression": f"request.namespace == '{NAMESPACE}' && request.userInfo.username == '{username}'",
        }],
        "variables": [{"name": "input", "expression": "has(object.stdin) && object.stdin"}],
        "validations": [{
            "expression": (
                "request.name.matches('^w-[0-9a-f]{16}-0$') && "
                "has(object.container) && object.container == 'workspace' && "
                "has(object.stdout) && object.stdout && "
                "(!has(object.tty) || !object.tty) && (!has(object.stderr) || !object.stderr) && "
                f"({allowed})"
            ),
            "reason": "Forbidden",
            "message": "MWC guarded process inspection only",
        }],
    }
    return [
        {"apiVersion": ADMISSION, "kind": "ValidatingAdmissionPolicy",
         "metadata": {"name": name}, "spec": spec},
        {"apiVersion": ADMISSION, "kind": "ValidatingAdmissionPolicyBinding",
         "metadata": {"name": name}, "spec": {"policyName": name, "validationActions": ["Deny"]}},
    ]


def access(name, sa, *, probes):
    meta = {"name": name, "namespace": NAMESPACE}
    rule = {"apiGroups": [""], "resources": ["pods/exec"], "verbs": ["get", "create"]}
    if probes:
        rule["resourceNames"] = [PROBE, OTHER]
    return [
        {"apiVersion": RBAC + "/v1", "kind": "Role", "metadata": meta, "rules": [rule]},
        {"apiVersion": RBAC + "/v1", "kind": "RoleBinding", "metadata": meta,
         "roleRef": {"apiGroup": RBAC, "kind": "Role", "name": name},
         "subjects": [{"kind": "ServiceAccount", "name": sa, "namespace": NAMESPACE}]},
    ]


def verify(kubectl, policies, username, termination):
    name = policies[0]["metadata"]["name"]
    for expected in policies:
        kind = ("validatingadmissionpolicies" if expected["kind"] == "ValidatingAdmissionPolicy"
                else "validatingadmissionpolicybindings")
        path = f"/apis/{ADMISSION}/{kind}/{name}"
        live = json.loads(subprocess.check_output([*kubectl, "get", "--raw", path]))
        if live["spec"] != expected["spec"] or live["metadata"].get("deletionTimestamp"):
            raise SystemExit(f"{kind}: live guard does not match this release and configuration")

    # CONNECT has no dry-run. With no Upgrade header and no Pod, a permitted
    # request reaches the Pod lookup (404); an invalid one must hit this guard.
    shell, sample, terminate = commands()
    for method, raw in (("GET", ["get"]), ("POST", ["create", "-f", "-"])):
        def probe(label, argv, *, allow=False, pod=PROBE, **options):
            params = {"container": "workspace", "stdout": "true", **options, "command": argv}
            url = f"/api/v1/namespaces/{NAMESPACE}/pods/{pod}/exec?{urlencode(params, doseq=True)}"
            result = subprocess.run([*kubectl, "--as", username, *raw, "--raw", url],
                                    input="", capture_output=True, text=True, check=False)
            error = result.stderr
            if allow:
                matched = "(NotFound)" in error and f'pods "{pod}" not found' in error
            else:
                matched = ("(Forbidden)" in error
                           and f"ValidatingAdmissionPolicy '{name}' with binding '{name}' denied" in error
                           and "MWC guarded process inspection only" in error)
            if not result.returncode or not matched:
                raise SystemExit(f"{method} {label}: missing expected admission evidence; no grant")
            print(f"{method} {label}: {'Pod lookup' if allow else 'denied by ' + name}", file=sys.stderr)

        probe("control", shell, allow=True)
        probe("other-pod", shell, pod=OTHER)
        probe("other-container", shell, container="ttyd")
        probe("missing-container", shell, container="")
        probe("other-command", ["/bin/true"])
        probe("extra-argument", [*shell, "extra"])
        probe("different-script", [*shell[:-1], shell[-1] + "\n"])
        probe("interactive", shell, tty="true")
        probe("stderr", shell, stderr="true")
        probe("no-stdout", shell, stdout="false")
        probe("shell-stdin", shell, stdin="true")
        probe("sample", sample, allow=termination)
        probe("sample-stdin", sample, stdin="true")
        probe("terminate", terminate, stdin="true", allow=termination)
        probe("terminate-no-stdin", terminate)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stage", choices=["policy", "grant"])
    parser.add_argument("installation")
    parser.add_argument("--termination", action="store_true")
    parser.add_argument("--kubeconfig", type=Path, help="explicit target for grant checks")
    args = parser.parse_args()
    if not re.fullmatch("[a-z0-9]([-a-z0-9]{0,18}[a-z0-9])?", args.installation):
        parser.error("expected the chart installationId")
    sa = "mwc-" + args.installation
    name = sa + "-guarded-rescue"
    username = f"system:serviceaccount:{NAMESPACE}:{sa}"
    policies = guard(name, username, args.termination)
    if args.stage == "policy":
        items = policies + access(name + "-probe", sa, probes=True)
    else:
        if not args.kubeconfig:
            parser.error("grant requires --kubeconfig")
        kubectl = ["kubectl", "--kubeconfig", args.kubeconfig, "--request-timeout=10s"]
        verify(kubectl, policies, username, args.termination)
        items = access(name, sa, probes=False)
    print(json.dumps({"apiVersion": "v1", "kind": "List", "items": items}, indent=2))


if __name__ == "__main__":
    main()
