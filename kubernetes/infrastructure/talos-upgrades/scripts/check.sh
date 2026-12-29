#!/usr/bin/env bash
# Start at most one upgrade Job, and only when it is safe to. All state lives in
# the cluster, so an interrupted rollout resumes on the next run.
# Order: control planes, then workers, then Kubernetes.
set -euo pipefail

NS=talos-upgrades

log() { echo "$*"; }
halt() { echo "HALTED: $*" >&2; exit 1; }

for v in "$talos_version" "$kubernetes_version"; do
  [[ "$v" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || halt "'$v' is not a vX.Y.Z version"
done

# Talos only tests upgrades between adjacent minors, and minor downgrades are
# not safe. Patch moves in either direction are allowed (rollback by revert).
check_path() { # what current desired
  local cur_major cur_minor new_major new_minor
  IFS=. read -r cur_major cur_minor _ <<<"${2#v}"
  IFS=. read -r new_major new_minor _ <<<"${3#v}"
  if [[ "$cur_major" != "$new_major" ]] ||
    ((new_minor < cur_minor || new_minor > cur_minor + 1)); then
    halt "$1 $2 -> $3 is not a patch change or a single minor step up"
  fi
}

jobs="$(kubectl -n "$NS" get jobs -l app=talos-upgrade -o json)"
job_names() { # jq filter over the list of true condition types
  jq -r ".items[]
    | select([.status.conditions[]? | select(.status == \"True\") | .type] | $1)
    | .metadata.name" <<<"$jobs"
}

failed="$(job_names 'index("Failed") != null')"
[[ -z "$failed" ]] || halt "failed upgrade job(s): ${failed//$'\n'/ }. Fix the cause, then delete the job to resume."

active="$(job_names '(index("Failed") == null) and (index("Complete") == null)')"
if [[ -n "$active" ]]; then
  log "upgrade in progress: $active"
  exit 0
fi

# name, ip, role, ok, talos, kubelet - control planes first
nodes="$(kubectl get nodes -o json | jq -c '
  [.items[] | {
    name: .metadata.name,
    ip: (first(.status.addresses[] | select(.type == "InternalIP") | .address)),
    cp: (.metadata.labels | has("node-role.kubernetes.io/control-plane")),
    ok: ((.spec.unschedulable != true)
      and any(.status.conditions[]; .type == "Ready" and .status == "True")),
    talos: (.status.nodeInfo.osImage | capture("\\((?<v>v[^)]+)\\)").v),
    kubelet: .status.nodeInfo.kubeletVersion
  }] | sort_by((.cp | not), .name)')"
[[ "$(jq 'map(select(.cp)) | length' <<<"$nodes")" -gt 0 ]] || halt "no control plane node found"

jq -r '.[] | "\(.name) talos=\(.talos) kubelet=\(.kubelet) ok=\(.ok)"' <<<"$nodes"

target="$(jq -c --arg v "$talos_version" 'first(.[] | select(.talos != $v)) // empty' <<<"$nodes")"
if [[ -n "$target" ]]; then
  kind=talos
  current="$(jq -r .talos <<<"$target")"
  desired="$talos_version"
else
  target="$(jq -c --arg v "$kubernetes_version" 'first(.[] | select(.kubelet != $v)) // empty' <<<"$nodes")"
  if [[ -z "$target" ]]; then
    log "up to date: Talos $talos_version, Kubernetes $kubernetes_version"
    exit 0
  fi
  kind=kubernetes
  current="$(jq -r .kubelet <<<"$target")"
  desired="$kubernetes_version"
fi
check_path "$kind" "$current" "$desired"

if jq -e 'any(.[]; .ok | not)' <<<"$nodes" >/dev/null; then
  log "waiting: a node is not Ready or is cordoned"
  exit 0
fi

name="$(jq -r .name <<<"$target")"
if [[ "$kind" == talos ]]; then job="talos-upgrade-$name"; else job="kubernetes-upgrade"; fi
log "starting $job: $current -> $desired"

# Each target keeps only its latest Job.
kubectl -n "$NS" delete job "$job" --ignore-not-found --wait

# talosctl matches the version the target currently runs, as Talos recommends.
kubectl -n "$NS" get cronjob talos-upgrade -o json | jq \
  --arg job "$job" --arg kind "$kind" --arg desired "$desired" \
  --arg image "factory.talos.dev/installer/${talos_schematic}:${talos_version}" \
  --argjson node "$target" --argjson nodes "$nodes" '
  def ips(f): [$nodes[] | select(f) | .ip] | join(",");
  {
    apiVersion: "batch/v1",
    kind: "Job",
    metadata: {name: $job, namespace: .metadata.namespace, labels: {app: "talos-upgrade"}},
    spec: .spec.jobTemplate.spec
  }
  | .spec.template.spec |= (
      .containers[0].env += [
        {name: "UPGRADE_KIND", value: $kind},
        {name: "DESIRED_VERSION", value: $desired},
        {name: "INSTALLER_IMAGE", value: $image},
        {name: "NODE_NAME", value: $node.name},
        {name: "NODE_IP", value: $node.ip},
        {name: "CONTROLPLANE_IPS", value: ips(.cp)},
        {name: "WORKER_IPS", value: ips(.cp | not)}
      ]
      | (.volumes[] | select(.name == "talosctl").image.reference) |=
          sub(":[^:]+$"; ":" + $node.talos)
      | if $kind == "talos" then
          .affinity.nodeAffinity.requiredDuringSchedulingIgnoredDuringExecution.nodeSelectorTerms = [
            {matchFields: [{key: "metadata.name", operator: "NotIn", values: [$node.name]}]}
          ]
        else . end
    )' | kubectl create -f -
