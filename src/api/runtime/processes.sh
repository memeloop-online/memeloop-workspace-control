# No command line, environment, user-supplied arguments or temporary files.
# Open each status separately: short-lived processes can exit during the scan.
export LC_ALL=C
exec /usr/bin/awk '
BEGIN {
    for (i = 1; i < ARGC; i++) {
        path = ARGV[i]
        pid = rss = name = ""
        while ((getline line < path) > 0) {
            if (line ~ /^Name:/) { name = substr(line, 7); gsub(/[^ -~]/, "?", name) }
            if (line ~ /^Pid:/) pid = substr(line, 6) + 0
            if (line ~ /^VmRSS:/) { rss = substr(line, 8) + 0; break }
        }
        close(path)
        if (!pid || !rss || !name) continue
        for (j = 5; j > 0 && rss > mem[j]; j--) {
            mem[j+1] = mem[j]; rows[j+1] = rows[j]
        }
        mem[j+1] = rss
        rows[j+1] = sprintf("%.0f\t%d\t%s", rss, pid, name)
    }
    for (i = 1; i <= 5 && rows[i] != ""; i++) print rows[i]
    group = "/proc/self/cgroup"
    psi = "/sys/fs/cgroup/io.pressure"
    if ((getline line < group) == 1 && line == "0::/" && (getline line < group) == 0) {
        mounts = "/proc/self/mountinfo"
        while ((status = (getline < mounts)) > 0) {
            if ($5 == psi) exit
            if ($5 == "/sys/fs/cgroup") {
                if (mounted || $4 != "/" || !/ - cgroup2 /) exit
                mounted = 1
            }
        }
        if (status < 0 || !mounted) exit
        prefix = "psi\t"
        while ((getline line < psi) > 0) {
            print prefix line
            prefix = ""
        }
    }
    exit
}' /proc/[0-9]*/status
