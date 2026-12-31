# Input is the last in-memory kubectl result. Extend only the already projected
# observation; container names and waiting reasons are not free-form output.
include "startup-mount";

def allowed($values):
  . as $value | if type == "string" and ($values | index($value)) != null then $value else "other" end;

def waiting($init):
  select(.state.waiting != null) |
  {
    init: $init,
    container: (.name | allowed(["workspace-scratch-init", "workspace", "ssh-gateway", "ttyd"])),
    reason: (.state.waiting.reason | allowed([
      "PodInitializing", "ContainerCreating", "CrashLoopBackOff", "CreateContainerConfigError",
      "CreateContainerError", "RunContainerError", "ErrImagePull", "ImagePullBackOff",
      "InvalidImageName", "ErrImageNeverPull", "ImageInspectError", "ContainerStatusUnknown"
    ])),
    restart_count: (.restartCount | if type == "number" then . else null end)
  } + (.state.waiting.message | mount_detail);

(first(.items[]? | select(.kind == "Pod" and .metadata.uid == $uid)) // null) as $pod |
$state + {pod_timeout: {
  uid: $uid, observed_ms: $ms,
  waiting: (if $pod == null then null else
    [($pod.status.initContainerStatuses[]? | waiting(true)),
     ($pod.status.containerStatuses[]? | waiting(false))]
  end)
}}
