"""Prepare an exclusive, seeded destination for a checksum rsync from a fenced source."""
import os
from pathlib import Path
import stat
import subprocess
import tempfile

from storage_move import entries


def linked_names(root, scanned=None):
    groups = {}
    count = 0
    for name, _, meta in entries(root):
        count += 1
        if scanned is not None:
            scanned(count)
        if not stat.S_ISDIR(meta.st_mode) and meta.st_nlink > 1:
            groups.setdefault(meta.st_ino, []).append(name)
    return [names for names in groups.values() if len(names) > 1]


def source_ids(root, candidates):
    # Only destination hard-link names need to cross to the source. Never open
    # a peer-supplied path: match names against our own single-filesystem walk.
    candidates = set(candidates)
    if not candidates:
        return {}
    return {name: (stat.S_IFMT(meta.st_mode), meta.st_ino)
            for name, _, meta in entries(root) if name in candidates}


def split_stale_links(root, groups, source):
    # All paths we modify come from the destination walk, not the peer. Missing
    # names and type replacements are already handled by rsync --delete -aH.
    root = Path(root)
    for names in groups:
        kind = stat.S_IFMT((root / names[0]).lstat().st_mode)
        wanted = {}
        for name in names:
            identity = source.get(name)
            if identity is not None and identity[0] == kind:
                wanted.setdefault(identity[1], []).append(root / name)
        partitions = sorted(wanted.values(), key=len, reverse=True)
        for first, *rest in partitions[1:]:
            if kind == stat.S_IFREG:
                # Keep a local rsync basis for each genuinely new inode. XFS
                # can reflink it; the fallback copies only this split inode.
                with tempfile.TemporaryDirectory(dir=first.parent) as staging:
                    basis = Path(staging) / "basis"
                    subprocess.run(["cp", "--reflink=auto", "--", first, basis],
                                   check=True, stderr=subprocess.DEVNULL)
                    os.replace(basis, first)
                for alias in rest:
                    alias.unlink()
                    os.link(first, alias)
            else:
                # rsync recreates symlinks, FIFOs, sockets and devices without
                # copying payload or following the stale link.
                for alias in (first, *rest):
                    alias.unlink()
