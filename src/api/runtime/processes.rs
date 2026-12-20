use std::{collections::HashSet, time::Duration};

use super::{Api, Client, Pod, Serialize, ToSchema, Uuid, WORKSPACE_NAMESPACE, Workspace};
use crate::{workspace_runtime::workspace_short_id_for, workspaces::WorkspaceState};
use kube::api::AttachParams;
use tokio::{io::AsyncReadExt, sync::Semaphore, time::timeout};

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct Process {
    pid: u32,
    name: String,
    rss_bytes: u64,
}

pub(in crate::api) struct Inspector {
    pods: Api<Pod>,
    allowed: HashSet<String>,
    slots: Semaphore,
}

fn pod_name(id: Uuid) -> String {
    format!("w-{}-0", workspace_short_id_for(id))
}

impl Inspector {
    pub(in crate::api) fn new(client: Client, pods: &str) -> Self {
        Self {
            pods: Api::namespaced(client, WORKSPACE_NAMESPACE),
            allowed: pods.split(',').map(str::to_owned).collect(),
            slots: Semaphore::new(4),
        }
    }

    pub(super) fn supports(&self, workspace: &Workspace) -> bool {
        workspace.state == WorkspaceState::Ready
            && !workspace.template.restricted_ssh
            && self.allowed.contains(&pod_name(workspace.id))
    }

    pub(super) async fn inspect(&self, id: Uuid) -> Option<Vec<Process>> {
        let _slot = self.slots.try_acquire().ok()?;
        timeout(Duration::from_secs(4), async {
            let params = AttachParams::default().container("workspace").stderr(false);
            let mut exec = self
                .pods
                .exec(
                    &pod_name(id),
                    ["/bin/sh", "-c", include_str!("processes.sh")],
                    &params,
                )
                .await
                .ok()?;
            let mut body = String::new();
            exec.stdout()?
                .take(1025)
                .read_to_string(&mut body)
                .await
                .ok()?;
            if body.len() > 1024 || exec.take_status()?.await?.status.as_deref() != Some("Success")
            {
                return None;
            }
            parse(&body)
        })
        .await
        .ok()
        .flatten()
    }
}

fn parse(body: &str) -> Option<Vec<Process>> {
    let rows = body
        .lines()
        .map(|line| {
            let mut cols = line.splitn(3, '\t');
            let rss_bytes = cols.next()?.parse::<u64>().ok()?.checked_mul(1024)?;
            let pid = cols.next()?.parse::<u32>().ok()?;
            let name = cols.next()?;
            if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
                return None;
            }
            Some(Process {
                pid,
                name: name.to_owned(),
                rss_bytes,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    (1..=5).contains(&rows.len()).then_some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accept_bounded_snapshots() {
        let rows = parse("2048\t123\tnode (vitest 1)\n").unwrap();
        assert_eq!(rows[0].rss_bytes, 2 * 1024 * 1024);
        assert_eq!(rows[0].name, "node (vitest 1)");
        assert!(parse("").is_none());
        assert!(parse("1\t2\tname\textra").is_none());
        assert!(parse(&"1\t2\tname\n".repeat(6)).is_none());
        assert!(parse("18446744073709551615\t2\tname").is_none());
    }
}
