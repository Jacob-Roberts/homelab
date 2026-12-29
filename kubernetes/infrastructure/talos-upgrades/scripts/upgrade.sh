#!/usr/bin/env bash
# Upgrade one node's Talos, or the whole cluster's Kubernetes. Runs in a Job
# created by check.sh, on a different node from the one being rebooted.
set -euo pipefail

log() { echo "[$(date -u +%T)] $*"; }

# Use control plane IPs, not the in-cluster `talos` Service name: CoreDNS may be
# one of the pods being drained.
talos() { /opt/talosctl/talosctl --endpoints "$CONTROLPLANE_IPS" "$@"; }

health() {
  log "checking cluster health"
  talos --nodes "${CONTROLPLANE_IPS%%,*}" health --wait-timeout 10m \
    --control-plane-nodes "$CONTROLPLANE_IPS" \
    ${WORKER_IPS:+--worker-nodes "$WORKER_IPS"}
}

# With a single control plane the API is briefly gone after a reboot, so retry
# for up to 10 minutes instead of trusting one call.
wait_for_version() { # jsonpath
  local got="" i
  for ((i = 0; i < 60; i++)); do
    got="$(kubectl get nodes "${@:2}" -o jsonpath="$1" 2>/dev/null || true)"
    if [[ -n "$got" ]] && ! grep -qvwF "$DESIRED_VERSION" <<<"$got"; then
      return 0
    fi
    sleep 10
  done
  log "expected $DESIRED_VERSION but found: ${got:-no answer from the API}"
  return 1
}

health

case "$UPGRADE_KIND" in
  talos)
    log "upgrading $NODE_NAME ($NODE_IP) to $INSTALLER_IMAGE"
    # Cordons, drains, installs, reboots, waits and uncordons.
    talos --nodes "$NODE_IP" upgrade --image "$INSTALLER_IMAGE" \
      --drain-timeout 10m --timeout 30m --progress plain
    # Talos boots back into the old version if the new one fails to start.
    wait_for_version '{.status.nodeInfo.osImage}' "$NODE_NAME"
    ;;
  kubernetes)
    log "upgrading Kubernetes to $DESIRED_VERSION"
    talos --nodes "${CONTROLPLANE_IPS%%,*}" upgrade-k8s --to "${DESIRED_VERSION#v}"
    wait_for_version '{range .items[*]}{.status.nodeInfo.kubeletVersion}{"\n"}{end}'
    ;;
  *)
    log "unknown UPGRADE_KIND '$UPGRADE_KIND'"
    exit 1
    ;;
esac

health
log "done"
