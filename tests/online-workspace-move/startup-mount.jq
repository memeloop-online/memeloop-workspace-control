# Input is one kubelet/CRI message. Never export a capture, path, flag or error text.
def mount_target:
  if test("/kind/bin/mount-product-files\\.sh\\b") then "kind_product_hook"
  elif test("/dmi/id/product_(name|uuid)\\b") then "kind_dmi"
  else
    (capture("(?:to rootfs at |dst=|mountpoint for )\"?(?<path>/[^\" ,:]+)").path // "") as $path |
    ({"/var/lib/mwc/workspace-scratch":"scratch", "/workspace":"home",
      "/etc/workspace-platform":"platform_config", "/var/run/workspace-startup-gate":"startup_gate",
      "/run/workspace-startup-gate":"startup_gate", "/run/mwc-ssh":"ssh_runtime",
      "/run/mwc-ssh-gateway":"ssh_gateway", "/run/mwc-ssh-peers":"ssh_peers",
      "/etc/hosts":"hosts", "/etc/resolv.conf":"resolv_conf", "/etc/hostname":"hostname",
      "/dev/termination-log":"termination_log", "/dev/shm":"shm", "/proc":"proc", "/sys":"sys"
    }[$path] // "other")
  end;

def mount_source:
  if contains("/volume-subpaths/") then "volume_subpath"
  elif contains("/volumes/kubernetes.io~csi/") then "csi"
  elif contains("/volumes/kubernetes.io~empty-dir/") then "empty_dir"
  elif contains("/volumes/kubernetes.io~configmap/") then "config_map"
  elif contains("/volumes/kubernetes.io~projected/") then "projected"
  elif contains("/volumes/kubernetes.io~secret/") then "secret"
  elif test("/pods/[^/]+/etc-hosts\\b") then "kubelet_hosts"
  elif test("/pods/[^/]+/containers/") then "kubelet_container"
  elif test("/sandboxes/") then "cri_sandbox"
  elif test("/kind/(bin/mount-product-files\\.sh|product_)") then "kind"
  elif test("mounting \"sysfs\"|src=sysfs\\b") then "sysfs"
  else "other" end;

def mount_operation:
  if test("fork/exec|execve") then "exec"
  elif test("createcontainer hook") then "create_container_hook"
  elif test("mount_setattr|mount_attr_idmap") then "mount_setattr"
  elif test("move_mount") then "move_mount"
  elif test("open_tree\\(") then "open_tree"
  elif test("lookup mountpoint") then "lookup_mountpoint"
  elif test("make mountpoint|create mountpoint|mkdir") then "create_mountpoint"
  elif test("remount") then "remount"
  elif test("\\b(lstat|stat|statfs|statx)\\b") then "stat"
  elif test("\\b(open|openat|openat2)\\b") then "open"
  elif test("\\bms_bind\\b|\\bbind[ -]mount") then "bind_mount"
  elif test("mount (src|dst)=|error mounting") then "mount"
  else "other" end;

def mount_detail:
  (if type == "string" then ascii_downcase else "" end) |
  if test("mount|open_tree|createcontainer hook") then
    {mount:{target:mount_target, source:mount_source, operation:mount_operation}}
  else {} end;
