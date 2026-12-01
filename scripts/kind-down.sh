#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
#
# Removes what scripts/kind-up.sh made: the cluster, the registry container and the
# kubeconfig file. Takes the same KIND_CLUSTER, KIND_REGISTRY and KIND_KUBECONFIG.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
name=${KIND_CLUSTER:-knoggin-test}
registry=${KIND_REGISTRY:-knoggin-registry}
kubeconfig=${KIND_KUBECONFIG:-$root/target/kind/$name.kubeconfig}

case "$name" in
    knoggin-test | knoggin-test-*) ;;
    *) echo "kind-down: KIND_CLUSTER must be knoggin-test or knoggin-test-<suffix>" >&2; exit 2 ;;
esac

if kind get clusters 2>/dev/null | grep -qx "$name"; then
    kind delete cluster --name "$name" --kubeconfig "$kubeconfig"
fi
docker rm -f "$registry" >/dev/null 2>&1 || true
rm -f "$kubeconfig"
