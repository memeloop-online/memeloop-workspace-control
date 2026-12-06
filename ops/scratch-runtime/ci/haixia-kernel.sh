#!/usr/bin/env bash
# Exact Arch kernel, used only in the disposable QEMU rehearsal.
set -Eeuo pipefail
trap 'printf "Arch kernel preparation failed at %s:%s\n" "${BASH_SOURCE[0]}" "$LINENO" >&2' ERR
version=7.0.12-arch1-1
kernel_package=linux-7.0.12.arch1-1-x86_64.pkg.tar.zst
kernel_sha=894afe1d20b619f7f63b34f2b9a545a12292bec8ed1b0582fa9466118ae956f1
keyring_package=archlinux-keyring-20260612-1-any.pkg.tar.zst
keyring_sha=f6175381217b06e9f95fe5c52d2771da85c4f07df2c798d8c6f101ae8a2f78b2
signer=83BC8889351B5DEBBB68416EB8AC08600F108CDF
archive=https://archive.archlinux.org/packages
guest_only() {
  case "$(systemd-detect-virt --vm)" in kvm|qemu) ;; *) exit 2 ;; esac
}

case $1 in
 fetch)
  test "${GITHUB_ACTIONS:-}" = true
  test "${RUNNER_ENVIRONMENT:-}" = github-hosted
  dir=$2
  curl --fail --silent --show-error --location --retry 3 --max-time 180 "$archive/l/linux/$kernel_package" -o "$dir/haixia-kernel.pkg.tar.zst"
  curl --fail --silent --show-error --location --retry 3 --max-time 30 "$archive/l/linux/$kernel_package.sig" -o "$dir/haixia-kernel.sig"
  curl --fail --silent --show-error --location --retry 3 --max-time 30 "$archive/a/archlinux-keyring/$keyring_package" -o "$dir/haixia-keyring.pkg.tar.zst"
  printf '%s  %s\n' "$kernel_sha" "$dir/haixia-kernel.pkg.tar.zst" "$keyring_sha" "$dir/haixia-keyring.pkg.tar.zst" | sha256sum -c -
  mkdir -m 0700 "$dir/haixia-gnupg"
  # Arch publishes an armored OpenPGP bundle despite the .gpg filename.
  tar --zstd -xOf "$dir/haixia-keyring.pkg.tar.zst" usr/share/pacman/keyrings/archlinux.gpg > "$dir/haixia-gnupg/archlinux.asc"
  gpg --no-options --batch --homedir "$dir/haixia-gnupg" --dearmor \
   --output "$dir/haixia-gnupg/archlinux.gpg" "$dir/haixia-gnupg/archlinux.asc"
  gpgv --homedir "$dir/haixia-gnupg" --keyring "$dir/haixia-gnupg/archlinux.gpg" --status-fd 1 \
   "$dir/haixia-kernel.sig" "$dir/haixia-kernel.pkg.tar.zst" > "$dir/haixia-signature.txt"
  awk -v signer="$signer" '$1=="[GNUPG:]" && $2=="VALIDSIG" && $3==signer {found=1} END {exit !found}' "$dir/haixia-signature.txt"
  jq -n --arg kernel "$version" --arg name "$kernel_package" --arg sha "$kernel_sha" --arg keyring "$keyring_package" \
   --arg keyring_sha "$keyring_sha" --arg signer "$signer" \
   '{release:$kernel,package:$name,package_sha256:$sha,keyring_package:$keyring,keyring_sha256:$keyring_sha,signing_fingerprint:$signer}' \
   > "$dir/haixia-kernel-inputs.json"
  ;;
 guest)
  guest_only
  src=/home/ubuntu/mwc-ci
  printf '%s  %s\n' "$kernel_sha" "$src/haixia-kernel.pkg.tar.zst" | sha256sum -c -
  apt-get update
  DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends initramfs-tools zstd
  tar --zstd -xf "$src/haixia-kernel.pkg.tar.zst" -C / "usr/lib/modules/$version"
  test -s "/usr/lib/modules/$version/vmlinuz"
  depmod "$version"
  # Keep the boot image small; normal post-boot device/module discovery uses
  # the full Arch tree installed in this same guest's persistent root.
  printf '%s\n' MODULES=list > /etc/initramfs-tools/conf.d/99-haixia-ci
  printf '%s\n' virtio_pci virtio_blk virtio_net ext4 >> /etc/initramfs-tools/modules
  install -m 0644 "/usr/lib/modules/$version/vmlinuz" "$src/haixia-vmlinuz"
  mkinitramfs -c gzip -o "$src/haixia-initrd" "$version"
  chmod 0644 "$src/haixia-initrd"
  test "$(findmnt -n -o LABEL /)" = cloudimg-rootfs
  ;;
 verify)
  guest_only
  test "$(uname -r)" = "$version"
  for module in virtio_blk virtio_net ext4 xfs dm_thin_pool overlay br_netfilter veth; do
    modprobe "$module"
  done
  uname -a
  lsmod
  sha256sum "/usr/lib/modules/$version/vmlinuz"
  ;;
 *) exit 2 ;;
esac
