# Project only the selected objects and fixed diagnostic values. Event messages
# are used for classification and never become part of the output.
include "startup-mount";

def utc:
  strings | select(test("\\A[1-9][0-9]{3}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](\\.[0-9]{1,9})?Z\\z"));

def failure_reasons:
  ["FailedScheduling", "FailedCreatePodSandBox", "FailedMount", "FailedAttachVolume"];

# Kubelet uses the generic Failed and BackOff reasons for several distinct failures.
def timeout_failures:
  ["Failed", "BackOff", "FailedCreatePodSandbox", "FailedPodSandBoxStatus", "SandboxChanged",
   "FailedToRetrieveImagePullSecret", "NetworkNotReady", "FailedSync", "Unhealthy", "Other"];

def cause:
  (.message | if type == "string" then ascii_downcase else "" end) |
  if test("operation not permitted") then "operation_not_permitted"
  elif test("permission denied|access denied") then "permission_denied"
  elif test("not supported|unsupported") then "unsupported"
  elif test("invalid argument") then "invalid_argument"
  elif test("no such file or directory|not found") then "not_found"
  elif test("timed out|deadline exceeded") then "timeout"
  else "other" end;

def blocker($reason; $timeout):
  (.message | if type == "string" then ascii_downcase else "" end) |
  if test("persistentvolumeclaim \"w-[0-9a-f]{16}-scratch\" not found") then "tmp_pvc_missing"
  elif test("pod has unbound immediate persistentvolumeclaims|pod has unbound persistentvolumeclaims") then "pvc_unbound"
  elif test("operation cannot be fulfilled on persistentvolumeclaims? .*: the object has been modified") then "pvc_conflict"
  elif test("did not have enough free storage|insufficient storage|exceed max volume count|too many pods") then "node_or_storage_capacity"
  elif test("insufficient (cpu|memory|ephemeral-storage|hugepages-[0-9]+[a-z]+)([ ,.);]|$)") then "resource_capacity"
  elif test("didn't match pod's node affinity/selector|didn't match node selector|volume node affinity conflict|didn't match persistent volume's node affinity|untolerated taint|node\\(s\\) were unschedulable") then "placement"
  elif test("sysfs") then "sysfs_mount"
  elif test("id[-_ ]?map|mount_setattr") then "idmapped_mount"
  elif test("user[-_ ]?(ns|namespace)") then "user_namespace"
  elif test("subpath|sub-path") then "volume_subpath"
  elif $timeout and ($reason == "FailedToRetrieveImagePullSecret" or
    (test("pull(ing)? image|image pull|imagepull|image name") and (test("sandbox image") | not))) then "image_pull"
  elif test("sandbox image|pull image") then "sandbox_image"
  elif test("\\bcni\\b|network plugin|failed to set up sandbox network") or
    ($timeout and ($reason == "NetworkNotReady" or test("sandbox network|network namespace"))) then "sandbox_network"
  elif $timeout and ($reason == "FailedMount" or test("mount|volume setup")) then "mount"
  elif $timeout and test("oci runtime|containerd|\\brunc\\b|container runtime") then "runtime"
  elif $timeout and (($reason | test("Sand[Bb]ox")) or test("pod sandbox")) then "sandbox"
  elif test("permission denied|operation not permitted") then "permission_denied"
  elif test("timed out|deadline exceeded") then "timeout"
  else "other" end;

def role_key($kind; $uid): [$kind, $uid] | join(":");

(reduce (
  $owned[] as $o |
  select(($o.sample | type) == "number") |
  [
    ["Pod", $o.pod_uid, "pod"],
    ["PersistentVolumeClaim", $o.home_uid, "home"],
    ["PersistentVolumeClaim", $o.tmp_uid, "tmp"]
  ][] |
  select(.[1] | strings | length > 0) |
  {key: role_key(.[0]; .[1]), sample: $o.sample, role: .[2],
   timeout: (.[0] == "Pod" and $o.timeout == true)}
) as $entry ({}; .[$entry.key] = ($entry | {sample, role, timeout}))) as $objects |
.items[]? |
select(.involvedObject.uid | strings | length > 0) |
select(.involvedObject.kind == "Pod" or .involvedObject.kind == "PersistentVolumeClaim") |
$objects[role_key(.involvedObject.kind; .involvedObject.uid)] as $match |
select($match != null) |
(.reason | strings) as $raw |
([
  "Scheduled",
  "WaitForFirstConsumer", "WaitForPodScheduled",
  "Provisioning", "ProvisioningSucceeded", "ProvisioningFailed", "ExternalProvisioning"
] + failure_reasons + (if $match.timeout then timeout_failures else [] end)) as $allowed |
(if ($allowed | index($raw)) != null then $raw
 elif $match.timeout and .type == "Warning" then "Other"
 else empty end) as $reason |
((failure_reasons + timeout_failures) | index($reason) != null) as $failed |
(
  (.eventTime | utc) // (.firstTimestamp | utc) // (.metadata.creationTimestamp | utc)
) as $at |
{
  event: "scheduler_event",
  wave: $wave,
  sample: $match.sample,
  role: $match.role,
  reason: $reason,
  at: $at,
  series_through: ((.series.lastObservedTime | utc) // (.lastTimestamp | utc) // $at),
  count: ((.series.count // .count) | if type == "number" and . >= 1 then . else 1 end),
  blocker: (if $failed then blocker($reason; $match.timeout) else null end)
} + (if $match.timeout then
       {pod_uid: .involvedObject.uid, cause: (if $failed then cause else null end)}
       + (if $failed then .message | mount_detail else {} end)
     else {} end)
