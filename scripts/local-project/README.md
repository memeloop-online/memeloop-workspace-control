# 静态 local PV：共享项目配额

仅由管理员在目标节点上执行。需要 Python 3.9+、util-linux、e2fsprogs 和支持
`repquota -P -O csv` 的 quota 工具。挂载点必须是已启用 `prjquota` 的读写
ext4 文件系统根目录，不能是系统 `/` 或子目录。从 `/` 到挂载点的每一级
都必须为 root 所有、非符号链接、组和其他人不可写（含带 sticky bit 的 `/tmp`）。
工具不格式化、挂载、修改文件系统特性或访问 Kubernetes。

**交付前提：所有租户写入进程必须位于非初始用户命名空间。** 在宿主初始
用户命名空间中，即使 UID 1000 不带任何 capability，文件所有者也可能清掉
子目录的 `+P` 或把文件改到项目 0，绕过计费。只保护顶层目录不够。
[Linux VFS](https://github.com/torvalds/linux/blob/v6.12/fs/ioctl.c) 会拒绝非初始
用户命名空间对这两个属性的变更。`--tenant-userns` 是管理员对使用条件的确认，
不是运行时隔离开关。必须在调度/准入侧强制输出中的 `requiredPodSpec`
（`hostUsers: false`），包括辅助、迁移和调试容器，并验证运行时和该卷支持
用户命名空间及 UID/GID 映射。禁止其他宿主身份写入；无法保证时不要交付此卷。

先为该文件系统独占保留一段非零 project ID（含两端），排除其他分配器和
管理员并发改动。首次执行会新建 `.mwc-projects`，绑定文件系统 UUID 和范围。
分配时在挂载点加锁，跳过已有记录或内核报告有用量、软限额或硬限额的 ID。
不会接管已有卷、递归改写数据、回收 ID 或自动修复已交付卷的漂移。

```bash
cd scripts/local-project
args=(--tenant-userns --mount /srv/workspaces --range 20000 29999 \
      --workspace 4975e189-4555-4732-b765-8c57324a9a8a)
sudo python3 -I project.py apply  "${args[@]}" --kib 67108864 --inodes 500000
sudo python3 -I project.py verify "${args[@]}" --kib 67108864 --inodes 500000
# 增长到 96 GiB，保持 inode 限额不变
sudo python3 -I project.py apply  "${args[@]}" --kib 100663296 --inodes 500000
```

成功时 stdout 只有一行 JSON。核对节点和 `filesystemUUID`，在该节点将
`relativePath` 拼到已核验的挂载点下，作为**一个**静态 PV 的 `local.path`；
另行设置节点亲和性和 `Retain`。用 `workspaceUUID`、`projectID`、
`capacityKiB`、`inodeLimit` 对账。不要把上级目录或记录交给租户。
`home` 和 `temporary` 初始归 1000:1000，共用两个硬限额（含三个目录本身）。
工作负载应以非特权身份使用这两个 subPath，不授予更改项目属性或绕过配额的权限。

中断后以相同参数重跑 `apply`；仅在成功后交付卷。`verify` 只读检查记录、
三个目录的身份和继承标志，以及项目计费与限额；不遍历租户文件，也不能发现
交付后其他管理员在别处复用同一个 ID。发生漂移时先检查挂载、记录及
`repquota -Pnv`，不要删除记录重建。配额是上限，不预留物理空间。
