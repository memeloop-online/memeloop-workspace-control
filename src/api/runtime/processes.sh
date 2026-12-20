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
    exit
}' /proc/[0-9]*/status
