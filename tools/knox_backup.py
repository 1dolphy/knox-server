#!/usr/bin/env python3
"""
knox_backup.py — Zero-downtime SQLite Online Backup + SHA-256 verified restore for Knox Server.

Uses Python stdlib sqlite3.Connection.backup() so players.db and vehicles.db are snapshotted
transactionally even while Project Zomboid GameServer is actively running and writing WAL pages.
"""

import argparse
import datetime
import hashlib
import io
import os
import shutil
import sqlite3
import sys
import tarfile
import tempfile
from pathlib import Path

WORLD_FILES = (
    "map_meta.bin",
    "map_zone.bin",
    "map_sand.bin",
    "map_t.bin",
    "map_animals.bin",
    "map_ver.bin",
    "id_manager_data.bin",
    "global_mod_data.bin",
)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            b = f.read(65536)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def online_sqlite_backup(src_db: Path, dst_db: Path) -> None:
    dst_db.parent.mkdir(parents=True, exist_ok=True)
    # Open source read-only via URI so we never mutate or create WAL files on the live DB.
    uri = f"file:{src_db}?mode=ro"
    src = sqlite3.connect(uri, uri=True, timeout=15.0)
    try:
        dst = sqlite3.connect(str(dst_db))
        try:
            src.backup(dst, pages=256, sleep=0.005)
            dst.commit()
        finally:
            dst.close()
    finally:
        src.close()


def collect_targets(root: Path) -> list[tuple[str, Path, bool]]:
    """Returns list of (archive_rel_path, src_path, is_sqlite_db)."""
    items: list[tuple[str, Path, bool]] = []
    seen: set[str] = set()

    def add(rel: str, p: Path, is_db: bool) -> None:
        if p.is_file() and rel not in seen:
            seen.add(rel)
            items.append((rel, p, is_db))

    # Top-level cluster state file if present.
    add("player_homes.tsv", root / "player_homes.tsv", False)

    # Walk single-node (`home/Zomboid/...`) and cluster (`node-*/home/Zomboid/...`) layouts.
    for dirpath, _, filenames in os.walk(root):
        dp = Path(dirpath)
        rel_dir = dp.relative_to(root)
        # Skip backups/tmp/logs so archives stay compact and never recurse into themselves.
        parts = rel_dir.parts
        if any(p in ("backups", "tmp", "logs", "pinned", "mods") for p in parts):
            continue
        for fn in sorted(filenames):
            p = dp / fn
            rel = str(rel_dir / fn)
            if fn.endswith(".db"):
                add(rel, p, True)
            elif fn.endswith(".ini") or fn.endswith("_SandboxVars.lua") or fn in WORLD_FILES:
                add(rel, p, False)
    return items


def cmd_create(root: Path, out_dir: Path, keep: int) -> Path:
    if not root.exists():
        raise SystemExit(f"knox_backup: root does not exist: {root}")
    out_dir.mkdir(parents=True, exist_ok=True)
    items = collect_targets(root)
    if not items:
        raise SystemExit(f"knox_backup: no server state files found under {root}")

    ts = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%d-%H%M%SZ")
    archive = out_dir / f"knox-backup-{ts}.tar.gz"
    tmp_archive = out_dir / f".knox-backup-{ts}.{os.getpid()}.tmp"

    with tempfile.TemporaryDirectory(prefix="knox-bk-") as stage_s:
        stage = Path(stage_s)
        manifest_lines: list[str] = []
        for rel, src, is_db in items:
            dst = stage / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            if is_db:
                online_sqlite_backup(src, dst)
            else:
                shutil.copy2(src, dst)
            digest = sha256_file(dst)
            manifest_lines.append(f"{digest}  {rel}")

        manifest_bytes = ("\n".join(manifest_lines) + "\n").encode("utf-8")
        (stage / "MANIFEST.sha256").write_bytes(manifest_bytes)

        with tarfile.open(tmp_archive, "w:gz") as tf:
            tf.add(stage / "MANIFEST.sha256", arcname="MANIFEST.sha256")
            for rel, _, _ in items:
                tf.add(stage / rel, arcname=rel)

    os.replace(tmp_archive, archive)
    # Self-verify immediately after writing.
    verified = verify_archive(archive)
    if keep > 0:
        archives = sorted(out_dir.glob("knox-backup-*.tar.gz"), key=lambda p: p.stat().st_mtime, reverse=True)
        for old in archives[keep:]:
            old.unlink(missing_ok=True)

    size_kb = archive.stat().st_size / 1024.0
    print(f"OK {archive.name} ({size_kb:.1f} KB, {verified} files SHA-256 verified)")
    return archive


def verify_archive(archive: Path) -> int:
    if not archive.is_file():
        raise SystemExit(f"knox_backup: archive not found: {archive}")
    with tarfile.open(archive, "r:gz") as tf:
        try:
            mf = tf.extractfile("MANIFEST.sha256")
        except KeyError as exc:
            raise SystemExit("knox_backup: missing MANIFEST.sha256") from exc
        assert mf is not None
        manifest = mf.read().decode("utf-8")
        checked = 0
        for line in manifest.splitlines():
            if not line.strip():
                continue
            want_sha, rel = line.split("  ", 1)
            f = tf.extractfile(rel)
            if f is None:
                raise SystemExit(f"knox_backup: missing file in archive: {rel}")
            got_sha = sha256_bytes(f.read())
            if got_sha != want_sha:
                raise SystemExit(f"knox_backup: SHA-256 mismatch for {rel}: got {got_sha}, want {want_sha}")
            checked += 1
    return checked


def cmd_list(out_dir: Path) -> None:
    if not out_dir.exists():
        print("(no backups directory yet)")
        return
    archives = sorted(out_dir.glob("knox-backup-*.tar.gz"), key=lambda p: p.stat().st_mtime, reverse=True)
    if not archives:
        print("(no backups found)")
        return
    for a in archives:
        st = a.stat()
        dt = datetime.datetime.fromtimestamp(st.st_mtime, tz=datetime.timezone.utc).strftime("%Y-%m-%d %H:%M:%SZ")
        print(f"{a.name:36s}  {st.st_size / 1024.0:8.1f} KB  {dt}")


def cmd_restore(archive: Path, root: Path, force: bool) -> None:
    if not force:
        for pidf in list(root.glob("*.pid")) + list(root.glob("node-*/server.pid")):
            try:
                pid = int(pidf.read_text().strip())
                os.kill(pid, 0)
                raise SystemExit(
                    f"knox_backup: refusing restore while server pid {pid} ({pidf}) is running; stop server first or pass --force"
                )
            except (ValueError, ProcessLookupError, PermissionError):
                pass

    n = verify_archive(archive)
    root.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive, "r:gz") as tf:
        for member in tf.getmembers():
            if member.name == "MANIFEST.sha256" or not member.isfile():
                continue
            rel = Path(member.name)
            if rel.is_absolute() or ".." in rel.parts:
                raise SystemExit(f"knox_backup: unsafe archive path: {member.name}")
            dst = root / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            f = tf.extractfile(member)
            assert f is not None
            tmp = dst.with_suffix(dst.suffix + ".restore.tmp")
            tmp.write_bytes(f.read())
            os.replace(tmp, dst)
            # Clear stale WAL/SHM sidecars beside a restored SQLite DB.
            if dst.name.endswith(".db"):
                for ext in ("-wal", "-shm"):
                    side = Path(str(dst) + ext)
                    side.unlink(missing_ok=True)
    print(f"RESTORED {n} verified files from {archive.name} -> {root}")


def self_test() -> None:
    with tempfile.TemporaryDirectory(prefix="knox-bk-selftest-") as td:
        base = Path(td)
        root = base / "sandbox"
        bkdir = base / "backups"
        db = root / "home" / "Zomboid" / "Saves" / "Multiplayer" / "knoxplay" / "players.db"
        db.parent.mkdir(parents=True, exist_ok=True)

        # Create a live WAL-mode SQLite DB with committed rows AND an open writer connection.
        conn = sqlite3.connect(str(db))
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("CREATE TABLE networkPlayers (id INTEGER PRIMARY KEY, username TEXT, x REAL, y REAL)")
        conn.execute("INSERT INTO networkPlayers VALUES (1, 'Alice', 10650.5, 9900.25)")
        conn.commit()

        # Take hot backup while writer connection stays open.
        archive = cmd_create(root, bkdir, keep=5)
        conn.close()

        # Corrupt the live DB to simulate disaster, then restore.
        db.write_bytes(b"CORRUPTED_BY_DISASTER")
        cmd_restore(archive, root, force=True)

        check = sqlite3.connect(str(db))
        rows = check.execute("SELECT id, username, x, y FROM networkPlayers").fetchall()
        check.close()
        assert rows == [(1, "Alice", 10650.5, 9900.25)], f"unexpected restored rows: {rows}"

        # Negative control: corrupt 1 byte inside the archived DB -> verify MUST fail!
        bad_arch = bkdir / "corrupt.tar.gz"
        with tarfile.open(archive, "r:gz") as rtf, tarfile.open(bad_arch, "w:gz") as wtf:
            for m in rtf.getmembers():
                data = rtf.extractfile(m).read()
                if m.name.endswith("players.db"):
                    data = bytes([data[0] ^ 0xFF]) + data[1:]
                info = tarfile.TarInfo(m.name)
                info.size = len(data)
                wtf.addfile(info, io.BytesIO(data))
        failed = False
        try:
            verify_archive(bad_arch)
        except SystemExit:
            failed = True
        assert failed, "negative control: corrupted archive must fail SHA-256 verify"
        print("knox_backup self-test: OK (WAL online backup + restore + tamper control)")


def main() -> None:
    p = argparse.ArgumentParser(description="Knox Server hot online SQLite backup & restore")
    sub = p.add_subparsers(dest="cmd", required=True)

    c = sub.add_parser("create")
    c.add_argument("--root", required=True, type=Path)
    c.add_argument("--out-dir", required=True, type=Path)
    c.add_argument("--keep", type=int, default=24)

    ls = sub.add_parser("list")
    ls.add_argument("--out-dir", required=True, type=Path)

    v = sub.add_parser("verify")
    v.add_argument("archive", type=Path)

    r = sub.add_parser("restore")
    r.add_argument("archive", type=Path)
    r.add_argument("--root", required=True, type=Path)
    r.add_argument("--force", action="store_true")

    sub.add_parser("self-test")

    args = p.parse_args()
    if args.cmd == "create":
        cmd_create(args.root, args.out_dir, args.keep)
    elif args.cmd == "list":
        cmd_list(args.out_dir)
    elif args.cmd == "verify":
        n = verify_archive(args.archive)
        print(f"VERIFIED {n} files in {args.archive.name}")
    elif args.cmd == "restore":
        cmd_restore(args.archive, args.root, args.force)
    elif args.cmd == "self-test":
        self_test()


if __name__ == "__main__":
    main()
