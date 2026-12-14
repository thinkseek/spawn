# The fleet's record off this host: dumps and bundles to Cloudflare R2

Encrypted off-host copy of everything Spawn cannot rebuild ([docs/storage.md](../../docs/storage.md)): hourly `pg_dump`
of the event log and daily git/transcript/sync bundles. All payloads are encrypted locally before upload; **no
credential on this host can delete or overwrite locked R2 objects** before bucket lock expiry.

CLI entrypoint: `spawn backup dump|bundle|verify|restore-drill` (`crates/spawn-cli/src/backup.rs`). Legacy manual shell
tools (`pg-backup.sh`, `pg-restore-drill.sh`, `lib.sh`) remain for ad-hoc use only (never scheduled).

| What | Where |
| --- | --- |
| Bucket | `spawn-store` (APAC, Standard, private, no public URL) |
| Format | Dumps: `pg_dump -Fc` (`SPAWN_BACKUP_DUMP_COMPRESS`, default `zstd:9`) + `gpg --symmetric` AES-256; bundles: zstd tar (`manifest.json`, `repos/*.bundle`, `transcripts/`, optional `sync/`) + same `gpg` passphrase |
| Schedule | `spawn-backup.timer` (hourly `dump`), `spawn-backup-bundle.timer` (`04:00` `bundle`), `spawn-backup-verify.timer` (`05:00` `verify`), `spawn-backup-restore-drill{,-missions,-controllers,-transcripts,-sync}.timer` (`05:30`–`06:30`); all `Persistent=true` |
| Records | Control events `backup.dumped`, `backup.bundled`, `backup.verified`, `backup.drilled.*` via owner-only `spawn_backup_record` |
| Settings | `SPAWN_BACKUP_KEY_FILE`, `SPAWN_R2_ENV_FILE`, `SPAWN_BACKUP_R2_LIMIT_MB` (`10000`), `SPAWN_BACKUP_R2_ALERT_MB` (`8000`), `SPAWN_BACKUP_TRANSCRIPT_DAYS` (`14`), `SPAWN_BACKUP_DRILL_DATABASE_URL`, `SPAWN_BACKUP_PREFIX` |

## Layout, locks and expiry

Keys: `postgres/<tier>/spawn-YYYYMMDD-HHMMSS.dump.gpg` and `bundles/<full|incr>/spawn-bundle-YYYYMMDD-HHMMSS-mmm-<8
hex>.tar.gpg` (UTC). Retention is enforced exclusively by R2 rules (`r2-lock-rules.json`, `r2-lifecycle-rules.json`):

| Prefix | Gets | Bucket lock | Lifecycle expiry | Max held |
| --- | --- | --- | --- | --- |
| `postgres/hourly/` | Every good dump | 5 h | 6 h | 30 |
| `postgres/daily/` | First good dump per UTC day | 6 d | 7 d | 8 |
| `postgres/weekly/` | First good dump per ISO week | 27 d | 28 d | 5 |
| `postgres/suspect/` | Plausibility failures | none | 30 d | 0 |
| `bundles/full/` | First bundle per ISO week (or >7d since full) | 13 d | 14 d | 3 |
| `bundles/incr/` | Incremental bundle against base | 13 d | 14 d | 13 |
| `postgres/monthly/` | Legacy (no longer written) | legacy | 400 d | ages out |
| `postgres/spawn-*` | Legacy flat layout | none | 15 d | ages out |
| `locktest/` | Lock-policy probes | 1 d | 2 d | 0–1 |

Apply rules from the owner's machine (the host S3 key lacks account rights: locked `DELETE`/overwrite returns `409
ObjectLockedByBucketPolicy`; lifecycle access returns `403`):

```sh
cf r2 buckets locks update spawn-store --rules @deploy/backup/r2-lock-rules.json -f
cf r2 buckets lifecycle update spawn-store --rules @deploy/backup/r2-lifecycle-rules.json -f
```

## The limit and the alert

`SPAWN_BACKUP_R2_LIMIT_MB` (default `10000` decimal MB) caps total bucket bytes under `<root>/.backup.lock`; runs that
would exceed the cap refuse before PUT (hourly dump exits `4`). Passing `SPAWN_BACKUP_R2_ALERT_MB` (default `8000`) sets
`over_alert` and fires `backup_budget`. Invalid/inverted values exit `2`.

## Plausibility

Before uploading, `spawn backup dump` compares `spawn_events` row count and dump size against the last good
`backup.dumped` record. A row drop or >50% size drop routes the object to `postgres/suspect/` only and exits `3` (no
retry). Override intentional drops once via `SPAWN_BACKUP_ACCEPT_DROP=1`.

## Keys to keep safe

| File (`0600`; Keep `/run/keep/*` `0400`/`0600`) | Holds | If lost |
| --- | --- | --- |
| `~/.config/spawn/backup.key` (or Keep `backup.key.k1` / `backup.encryption-key`) | 32-byte base64 AES-256 passphrase | **All R2 backups are unreadable** — store off-host |
| `~/.config/spawn/r2.env` (or Keep `r2.credentials`) | `SPAWN_R2_ENDPOINT`, `SPAWN_R2_BUCKET`, `SPAWN_R2_ACCESS_KEY_ID`, `SPAWN_R2_SECRET_ACCESS_KEY` | Rotate scoped `spawn-store-backup` R2 item R/W token |
| `~/.local/share/spawn-rsi/spawn.env` (or Keep `spawn.database-url` & `spawn.backup-drill-database-url`) | Live & disposable drill DB URLs | — |

Both `spawn backup`/`store` and `deploy/backup/lib.sh` support Keep Wave K3 (`$CREDENTIALS_DIRECTORY`, fail-closed exit
`78` on bad files, fallback to `.env` when absent). Passphrases pass by file path, R2 keys pass to `curl` on stdin
(`--config -`), and DB credentials pass via env — never CLI args or logs.

## What a run checks

- `spawn backup dump`: verifies `pg_restore -l`, non-empty `spawn_events`, plausibility (exit `3`), decrypt round-trip
  SHA-256, <5 GiB limit, and R2 ETag MD5; tags `x-amz-meta-sha256` and `x-amz-meta-spawn-events`.
- `spawn backup bundle`: exports only `refs/heads/*` and `refs/tags/*` (excluding remote-tracking and
  `refs/spawn-owner/*`), records `empty` / zero-byte `delta` repos cleanly, verifies `git bundle`, decrypt SHA-256, and
  ETag MD5.
- `spawn backup verify`: restores newest dump into a scratch DB and checks newest bundle manifest/heads/transcript sizes
  (exit `0` pass, `1` fail, `2` cannot run).

## Install

Compatible with `curl >= 7.88` (explicit `x-amz-content-sha256: UNSIGNED-PAYLOAD`, sorted SigV4 query). After deploying
`bin/spawn` and setting `SPAWN_BACKUP_DRILL_DATABASE_URL` in `spawn.env`:

```sh
install -m 644 deploy/systemd/spawn-backup{,-bundle,-verify}.{service,timer} ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now spawn-backup.timer spawn-backup-bundle.timer spawn-backup-verify.timer
```

Scoped daily drills (`--only missions|controllers|transcripts|sync`, plus combined `spawn-backup-restore-drill`) install
their matching `spawn-backup-restore-drill*.{service,timer}` units, verify into `/data/tmp` (enforcing
`SPAWN_BACKUP_DRILL_FLOOR_MB=40960` free space for transcripts/sync, regular files/dirs only, never touching live
files), and emit `backup.drilled.<scope>`. Run a supervised `systemctl --user start <unit>` before enabling each timer.

## Unit runtime contract: PG17 client gate, disk scratch and memory (issue #348)

All six verify/drill units (`spawn-backup-verify.service` and
`spawn-backup-restore-drill{,-controllers,-missions,-sync,-transcripts}.service`) enforce:
- **PG17 client gate**: `ExecStartPre` runs `deploy/backup/pg-client-check.sh` resolving `SPAWN_BACKUP_PG_BIN` ->
  versioned distro dirs -> `PATH`, requiring major `>= SPAWN_BACKUP_PG_MIN_MAJOR` (default `17`; exits `2`,
  non-retrying). Tested by `deploy/backup/test-pg-client-check.sh`.
- **Disk scratch**: `Environment=TMPDIR=/data/tmp` (keeps scratch off `/tmp` tmpfs).
- **Memory cap**: `MemoryMax=2G`.

Custom PG17 paths use a host-local drop-in (`~/.config/systemd/user/spawn-backup-*.service.d/50-pg17-client.conf`,
listed in `deploy/systemd/host-local`):

```ini
[Service]
Environment=SPAWN_BACKUP_PG_BIN=/path/to/pg17/bin
```

## Restore drill

- `spawn backup verify`: fetches newest dump, checks metadata & decrypt SHA-256, restores into a fresh
  `spawn_drill_<ts>_<rand>` database on `SPAWN_BACKUP_DRILL_DATABASE_URL`, verifies `spawn_events` count & max id, and
  drops the scratch DB; then fetches/unpacks newest bundle and validates manifest, transcript sizes, and `git bundle
  list-heads` / `git bundle verify`.
- `spawn backup restore-drill [--root <dir>] [--into <dir>] [--keep] [--only missions|controllers|transcripts|sync]`:
  replays the full+incremental bundle chain into mode `0700` scratch under `--into` (`/data/tmp`), verifies transcript
  offsets/SHA-256 (`transcripts.sha256`), `git clone --mirror` + `git fsck --connectivity-only`, and read-only
  comparison against live mirrors/transcripts/controllers/sync. Exit `0` pass, `1` fail, `2` cannot run. Tested by
  `deploy/backup/test-restore-drill.sh` and `deploy/backup/test-pg-restore-drill.sh` (manual Docker drill:
  `pg-restore-drill.sh [KEY]`).

## Restoring for real

Stop writers (`systemctl --user stop spawn-loop spawn-integrate spawn-serve`), restore into a **new** database, then
switch `SPAWN_DATABASE_URL`:

```sh
set -a; . ~/.config/spawn/r2.env; set +a
curl --aws-sigv4 aws:amz:auto:s3 --user "$SPAWN_R2_ACCESS_KEY_ID:$SPAWN_R2_SECRET_ACCESS_KEY" \
  -H "x-amz-content-sha256: UNSIGNED-PAYLOAD" \
  -o spawn.dump.gpg "$SPAWN_R2_ENDPOINT/$SPAWN_R2_BUCKET/postgres/daily/spawn-YYYYMMDD-HHMMSS.dump.gpg"
gpg --batch --pinentry-mode loopback --passphrase-file ~/.config/spawn/backup.key -o spawn.dump -d spawn.dump.gpg
createdb ... spawn_restored && pg_restore --no-owner -d '<url of spawn_restored>' spawn.dump
```

Unpack the newest `bundles/full/` object and subsequent `bundles/incr/` objects in order (zstd/gzip/plain detected by
magic bytes), `git clone --mirror` each `repos/<name>.bundle` (`git init --bare` for `empty` entries), and apply
`transcripts/` slices at their `manifest.json` offsets.

## Cost

Steady-state footprint sits around **0.5–0.6 GB** (~6% of R2's 10 GB free tier, ~7% of the 8 GB alert): ~20 retained
dump tiers (~194 MB), 3 full bundles (~269 MB, zstd `-3` ~7.7:1 on real transcripts), and up to 13 daily increments
(~150 MB total). Monthly Class A ops are ~2,000–3,000 against R2's 1M free tier; egress is free.
