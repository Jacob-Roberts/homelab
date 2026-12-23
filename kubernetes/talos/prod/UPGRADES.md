# Upgrading Talos and Kubernetes

The desired versions live in
[`versions.yaml`](../../infrastructure/talos-upgrades/versions.yaml). Merging a
change to that file is the upgrade.

```
PR merged -> Flux syncs cluster-versions -> talos-upgrade-checker (every 10 min)
          -> one Job: control plane -> next run: worker -> next run: Kubernetes
```

The checker starts at most one Job per run, and only when every node is Ready
and uncordoned. Each Job checks cluster health, upgrades, confirms the new
version is really running, and checks health again. The Job always runs on a
different node from the one it reboots. A failed Job stops the rollout.

**Expect downtime.** This cluster has one control plane and one worker. The
Kubernetes API is down while the control plane reboots, and workloads are down
while the worker drains and reboots. Merge when that is acceptable.

## One-time setup

The checker ships suspended. Do these in order:

1. Enable Talos API access on the control plane, before merging the PR that adds
   this controller (otherwise the `talos-upgrades` Flux Kustomization fails and
   retries until it is enabled; nothing else depends on it). Use `patch mc`, not
   `talos.sh gen` and `apply`: with talosctl 1.14, `gen` combined with
   `talos-patch.yaml` currently produces a config that fails `talosctl validate`.

   ```sh
   talosctl -n 192.168.42.129 patch mc --patch @controlplane-patch.yaml --dry-run
   talosctl -n 192.168.42.129 patch mc --patch @controlplane-patch.yaml
   ```

2. After the merge, check that Flux applied it and Talos issued the credential:

   ```sh
   flux get kustomization talos-upgrades
   kubectl -n talos-upgrades get secret talos-api-credentials
   ```

3. Run the checker by hand. It must report `up to date`; if the nodes do not
   match `versions.yaml`, it starts a real upgrade.

   ```sh
   kubectl get nodes -o wide   # confirm the versions first
   kubectl -n talos-upgrades create job --from=cronjob/talos-upgrade-checker check-manual
   kubectl -n talos-upgrades logs -f job/check-manual
   kubectl -n talos-upgrades delete job check-manual
   ```

4. Open a PR setting `suspend: false` in
   `infrastructure/talos-upgrades/checker.yaml`.

## Doing an upgrade

1. Read the release notes. Move one minor at a time, going to the latest patch of
   the current minor first. The checker refuses minor skips and minor downgrades.
   Check that Talos and Kubernetes support each other: a new Talos must support the
   running Kubernetes, and Renovate may offer a Kubernetes minor that the running
   Talos does not support yet.

2. Review the Renovate PR (label `cluster-upgrade`, never automerged), or open
   one yourself. If Renovate offers several minors, merge the lowest first and let
   it finish. Prefer separate PRs for Talos and Kubernetes; if one PR changes
   both, Talos goes first.

   | Upgrade    | Change |
   | ---------- | ------ |
   | Talos      | `talos_version` in `versions.yaml`, and the image tag in `talos-patch.yaml` |
   | Kubernetes | `kubernetes_version` in `versions.yaml` |

   For Talos, also bump the pins in `.github/workflows/e2e.yaml` so CI tests the
   new version. Renovate changes all of these together. CI does not test the
   upgrade itself.

3. Just before merging, take an etcd snapshot. There is no second etcd member to
   recover from. The file contains every Kubernetes Secret, so never commit it.

   ```sh
   talosctl -n 192.168.42.129 etcd snapshot ~/etcd-$(date +%F).db
   ```

4. Merge, then watch:

   ```sh
   kubectl get nodes -o wide -w
   kubectl -n talos-upgrades get jobs,pods
   kubectl -n talos-upgrades logs -f job/talos-upgrade-<node>   # or job/kubernetes-upgrade
   ```

5. It is finished when the checker logs `up to date`.

## When it fails

The checker logs `HALTED` and does nothing more until the failed Job is deleted.

1. Read the Job's logs, then `talosctl -n <node-ip> dmesg` and
   `talosctl -n 192.168.42.129 health`.
2. If a node was left cordoned: `kubectl uncordon <node>`.
3. Either fix the cause or roll back (below), then resume:

   ```sh
   kubectl -n talos-upgrades delete job <failed-job>
   ```

## Rolling back

- **New Talos does not boot:** Talos falls back to the previous version by
  itself. The Job then fails its version check and the rollout halts.
- **Talos boots but something is broken, same minor:** revert the PR. The checker
  rolls the nodes back the same way. Delete any failed Job.
- **Across a minor:** the checker refuses. Revert the PR first so the checker does
  not upgrade the node again, then run `talosctl -n <node-ip> rollback`.
- **Kubernetes:** reverting works for patch versions only. A minor cannot be
  downgraded; fix forward or restore the etcd snapshot.

## Stopping everything

```sh
flux suspend kustomization talos-upgrades
kubectl -n talos-upgrades patch cronjob talos-upgrade-checker -p '{"spec":{"suspend":true}}'
```

Suspend Flux first, or it reverts the patch. This prevents new Jobs. Deleting a
Job that is already running does not cancel an upgrade the node has started.

## Security

The `talos-upgrades` namespace can obtain Talos `os:admin`, which is full control
of the cluster. Do not run anything else there.
