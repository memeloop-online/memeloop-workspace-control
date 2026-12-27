export LC_ALL=C

inventory() {
    failure_step=tools
    for tool in tar python3 du df; do command -v "$tool" >/dev/null; done
    failure_step=capacity
    # The archive needs allocated blocks, not apparent size or filesystem overhead.
    copy_bytes=$(du -sx --block-size=1 /source | cut -f1)
    used_bytes=$copy_bytes
    filesystem_used=$(df -B1 --output=used /source | tail -1 | tr -d '[:space:]')
    if [ "$filesystem_used" -gt "$used_bytes" ]; then used_bytes=$filesystem_used; fi
    failure_step=inventory
    used_inodes=$(python3 -I - <<'PYTHON'
import os
import stat

def fail_walk(error):
    raise error

count = 1  # Include the source root. Only multiply linked non-directories need tracking.
seen_links = set()
for directory, directories, files in os.walk("/source", followlinks=False, onerror=fail_walk):
    for name in directories + files:
        metadata = os.lstat(os.path.join(directory, name))
        if metadata.st_nlink > 1 and not stat.S_ISDIR(metadata.st_mode):
            inode = (metadata.st_dev, metadata.st_ino)
            if inode in seen_links:
                continue
            seen_links.add(inode)
        count += 1
print(count)
PYTHON
    )
    failure_step=capacity
}

report_usage() {
    printf '{"used_bytes":%s,"used_inodes":%s}' "$used_bytes" "$used_inodes" > /dev/termination-log
}
