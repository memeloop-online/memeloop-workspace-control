#!/usr/bin/env bash
# Disposable kind experiment only. The helper owns the parent; tenant Pods
# see just the child. No privileged helper, host socket or cluster credentials.
set -euo pipefail
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
action=$1 root=$2 pv=$3
[[ $root == "$RUNNER_TEMP"/quota.????????/volumes ]]
[[ $pv =~ ^pvc-[0-9a-f-]{36}$ ]]
test "$(findmnt -n -o TARGET -T "$root")" = "$root"
ledger=${root%/*}/projects
mkdir -p "$ledger"
exec 9>"$ledger/lock"
flock 9
record=$ledger/$pv
case "$action" in
  assign)
    name=$4
    [[ $name =~ ^home-[0-9]+$ ]]
    path=${pv}_default_$name
    volume=$root/$path
    test -d "$volume" && test ! -L "$volume" || exit 1
    if [[ -f $record ]]; then
      read -r project oldpath limit < "$record"
      test "$oldpath" = "$path"
    else
      # Allocate only from a dedicated range on this new filesystem.
      project=20000
      while grep -qs "^$project " "$ledger"/pvc-*; do ((project+=1)); done
      limit=$(sudo cat "$root/.size-$pv")
      [[ $limit =~ ^[1-9][0-9]*$ ]]
      (( limit % 1024 == 0 ))
      limit=$((limit/1024))
      printf '%s %s %s\n' "$project" "$path" "$limit" > "$record"
    fi
    sudo chattr -p "$project" +P "$volume"
    sudo setquota -P "$project" 0 "$limit" 0 128 "$root"
    sudo chown 1000:1000 "$volume"
    sudo touch "$root/.ready-$pv"
    ;;
  grow)
    read -r project path limit < "$record"
    [[ $4 =~ ^[1-9][0-9]*$ ]] && (( $4 >= limit )) || exit 1
    sudo setquota -P "$project" 0 "$4" 0 128 "$root"
    printf '%s %s %s\n' "$project" "$path" "$4" > "$record"
    ;;
  release)
    [[ -f $record ]] || exit 0
    read -r project path limit < "$record"
    test ! -e "$root/$path"
    # An unlinked file may still be held open. Retain the reservation then.
    if [[ ! -f $record.empty ]]; then
      sudo repquota -P -n -v "$root" | awk -v id="#$project" \
        '$1==id && $3==0 && $6==0 {empty=1} END {exit !empty}'
      touch "$record.empty"
    fi
    sudo setquota -P "$project" 0 0 0 0 "$root"
    sudo rm -f -- "$root/.ready-$pv" "$root/.size-$pv"
    rm -- "$record" "$record.empty"
    ;;
  *) exit 2 ;;
esac
