#!/usr/bin/env bash
# Disposable Linux CI runner, unprivileged user, no external database.
set -euo pipefail
umask 077
tool=$(realpath "$(dirname "$0")/recovery.py")
scratch=$(mktemp -d /tmp/mwc-ci.XXXXXXXX)
cd "$scratch"
export TMPDIR="$scratch"
unset PGHOSTADDR PGSERVICE PGPORT PGOPTIONS
cleanup() {
  for data in live/pgdata restored-postgresql/pgdata mismatch-postgresql/pgdata; do
    if [[ -f $data/postmaster.pid ]]; then
      pg_ctl -D "$data" -w stop -m fast >/dev/null
    fi
  done
  cd /
  rm -r -- "$scratch"
}
trap cleanup EXIT

mkdir inputs
age-keygen -o identity 2>/dev/null
age-keygen -y identity > recipients
age-keygen -o wrong 2>/dev/null
echo 'installationId: drill' > inputs/values.yaml
echo 'encryption-key: CI_SECRET_MARKER' > inputs/secrets.yaml
echo '[{"pvc":"home","snapshot":"snap-1"}]' > inputs/volumes.json
tar czf inputs/chart.tgz -C inputs values.yaml

expect_failure() {
  if python3 "$tool" "$@" >>cli.log 2>&1; then
    echo "Unexpected recovery CLI success" >&2
    exit 1
  fi
}

expect_mismatch() {
  expect_failure "$@"
  tail -n 1 cli.log | grep -q 'Database installation ID'
}

sql() {
  if [[ $mode == sqlite ]]; then
    sqlite3 -batch -bail "$1/control-plane.sqlite" "$2"
  else
    psql -XAt -v ON_ERROR_STOP=1 -h "$scratch/$1/pgdata" -U postgres -d mwc -c "$2"
  fi
}

mkdir live
initdb -D live/pgdata -U postgres -E UTF8 --auth-local=trust --auth-host=reject >/dev/null
pg_ctl -D live/pgdata -o "-k $scratch/live/pgdata -c listen_addresses=" -w start >/dev/null
createdb -h "$scratch/live/pgdata" -U postgres mwc
printf '[mwc]\nhost=%s/live/pgdata\nuser=postgres\ndbname=mwc\npassfile=%s/CI_PASSFILE\n' \
  "$scratch" "$scratch" > CI_SERVICE
echo '*:*:*:*:CI_PASSWORD' > CI_PASSFILE
printf '[mwc]\nhost=%s/CI_MISSING_HOST\npassfile=%s/CI_PASSFILE\n' \
  "$scratch" "$scratch" > CI_BAD_SERVICE

for mode in sqlite postgresql; do
  printf '{"installationId":"drill","mode":"%s","version":"fixture","imageDigest":"sha256:%064d"}\n' \
    "$mode" 1 > inputs/release.json
  sql live "CREATE TABLE schema_migrations(version BIGINT PRIMARY KEY, applied_at BIGINT NOT NULL);
    INSERT INTO schema_migrations VALUES (35,1);
    CREATE TABLE installation_metadata(singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
      installation_id TEXT NOT NULL);
    INSERT INTO installation_metadata VALUES (1,'drill');
    CREATE TABLE probe(id INTEGER PRIMARY KEY, note TEXT);
    INSERT INTO probe VALUES (1,'before');"
  save=(backup --inputs inputs --recipients recipients --output "$mode.age")
  if [[ $mode == sqlite ]]; then
    source_args=(--sqlite live/control-plane.sqlite)
    # Leave a committed row in WAL without the last-close checkpoint.
    python3 -c '
import os, sqlite3
db = sqlite3.connect("live/control-plane.sqlite")
db.execute("PRAGMA journal_mode=WAL")
db.execute("UPDATE probe SET note = ?", ("before-wal",))
db.commit()
os._exit(0)'
    [[ -s live/control-plane.sqlite-wal ]]
    expected=before-wal
  else
    source_args=(--pg-service CI_SERVICE)
    expect_failure "${save[@]}" --pg-service CI_BAD_SERVICE
    expected=before
  fi
  # Backup must not put plaintext in system temp or the current directory.
  (unset TMPDIR; expect_failure "${save[@]}" "${source_args[@]}")
  tail -n 1 cli.log | grep -q 'Set TMPDIR'
  TMPDIR='' expect_failure "${save[@]}" "${source_args[@]}"
  tail -n 1 cli.log | grep -q 'Set TMPDIR'
  TMPDIR="$scratch/missing" expect_failure "${save[@]}" "${source_args[@]}"
  [[ ! -e $mode.age ]]
  sed -i 's/"drill"/"other"/' inputs/release.json
  expect_mismatch "${save[@]}" "${source_args[@]}"
  [[ ! -e $mode.age ]]
  sed -i 's/"other"/"drill"/' inputs/release.json
  python3 "$tool" "${save[@]}" "${source_args[@]}" >sum 2>>cli.log
  cat sum >>cli.log
  read -r hash <sum
  # Simulate a mislabeled older package with valid internal and external hashes.
  unpack="unpack-$mode"
  mkdir "$unpack"
  age -d -i identity "$mode.age" | tar -xf - -C "$unpack"
  (
    cd "$unpack"
    read -r old _ < <(sha256sum release.json)
    sed -i 's/"drill"/"other"/' release.json
    read -r new _ < <(sha256sum release.json)
    sed -i "s/$old/$new/" manifest.json
    tar -cf - *
  ) | age -R recipients -o "wrong-$mode.age"
  read -r wrong_hash _ < <(sha256sum "wrong-$mode.age")
  expect_mismatch restore --bundle "wrong-$mode.age" --sha256 "$wrong_hash" \
    --identity identity --target "mismatch-$mode"
  [[ ! -e mismatch-$mode/RESTORED ]]
  sql live "INSERT INTO probe VALUES (2,'after'); UPDATE schema_migrations SET version=36;"
  target="restored-$mode"
  load=(restore --bundle "$mode.age" --target "$target")
  expect_failure "${load[@]}" --sha256 "$hash" --identity wrong
  cp "$mode.age" original
  printf 'changed' >> "$mode.age"
  expect_failure "${load[@]}" --sha256 "$hash" --identity identity
  mv original "$mode.age"
  [[ ! -e $target ]]
  load+=(--sha256 "$hash" --identity identity)
  TMPDIR="$scratch/missing" PGHOST="$scratch/live/pgdata" PGDATABASE=mwc \
    python3 "$tool" "${load[@]}" >>cli.log 2>&1
  grep -qx "$mode schema=35" "$target/RESTORED"
  for file in inputs/*; do cmp "$file" "$target/${file##*/}"; done
  expect_failure "${load[@]}"
  if [[ $mode == postgresql ]]; then
    pg_ctl -D "$target/pgdata" -w start >/dev/null
  fi
  [[ $(sql "$target" 'SELECT note FROM probe ORDER BY id') == "$expected" ]]
  [[ $(sql live 'SELECT count(*) FROM probe') == 2 ]]
  [[ $(sql live 'SELECT version FROM schema_migrations') == 36 ]]
  echo "$mode: offline restore and source isolation OK"
done
if grep -Eq 'CI_(SECRET|SERVICE|BAD_SERVICE|PASSFILE|PASSWORD|MISSING_HOST)|live/pgdata' cli.log sum; then
  echo 'Sensitive marker in CLI output' >&2
  exit 1
fi
