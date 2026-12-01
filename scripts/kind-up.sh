#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
#
# A local Kubernetes cluster for the Kubernetes suite (crates/knoggin-server/tests/
# stack_kubernetes.rs): kind with one node, Calico for NetworkPolicy, and a local registry
# that the node pulls from. It builds the image from the working tree with SKIP_MODEL=1,
# pushes it there, and prints two lines for the suite (append them to $GITHUB_ENV in CI):
#
#   KNOGGIN_KIND_KUBECONFIG=<the cluster's own kubeconfig file>
#   KNOGGIN_KIND_IMAGE=localhost:<port>/knoggin@sha256:<digest>
#
# Everything else goes to standard error. The script writes its own kubeconfig file and
# never touches ~/.kube/config; every kubectl call names that file and the cluster's
# context. scripts/kind-down.sh removes the cluster, the registry and the file.
#
# Needs docker, kind and kubectl. Settings, for running beside other clusters:
#   KIND_CLUSTER        knoggin-test, or knoggin-test-<suffix> (the context is kind-<name>)
#   KIND_REGISTRY       the registry container's name (knoggin-registry)
#   KIND_REGISTRY_PORT  its loopback port (5001)
#   KIND_KUBECONFIG     the kubeconfig file (target/kind/<cluster>.kubeconfig)
#   KNOGGIN_IMAGE       the local image to build and push (knoggin:test)
#   KNOGGIN_SKIP_BUILD  1: push KNOGGIN_IMAGE as it is
#   KIND_EXPERIMENTAL_DOCKER_NETWORK  kind's Docker network (kind)
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
name=${KIND_CLUSTER:-knoggin-test}
registry=${KIND_REGISTRY:-knoggin-registry}
port=${KIND_REGISTRY_PORT:-5001}
kubeconfig=${KIND_KUBECONFIG:-$root/target/kind/$name.kubeconfig}
image=${KNOGGIN_IMAGE:-knoggin:test}
network=${KIND_EXPERIMENTAL_DOCKER_NETWORK:-kind}
context=kind-$name

case "$name" in
    knoggin-test | knoggin-test-*) ;;
    *) echo "kind-up: KIND_CLUSTER must be knoggin-test or knoggin-test-<suffix>" >&2; exit 2 ;;
esac

# kind v0.33.0's node image for Kubernetes 1.37.0, amd64 and arm64.
node_image=kindest/node:v1.37.0@sha256:a1ed56cfb0e7b93589bdf97c8cd566405a265939e3620fc4f5de89adff580ae5
# registry 3.1.2.
registry_image=registry:3.1.2@sha256:82f6ff4a7f982960c8aa51617fea3aabc485df6e55cce80d22deb1de36f1bc3c
# Calico v3.33.1's manifest, checked by SHA-256 (it names its images by tag).
calico_url=https://raw.githubusercontent.com/projectcalico/calico/v3.33.1/manifests/calico.yaml
calico_sha256=3368e62807b949438842e31f46c9b6df741731b4c755d0a622dd062b2cb20495

say() { echo "kind-up: $*" >&2; }
k() { kubectl --kubeconfig "$kubeconfig" --context "$context" "$@"; }
sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }

mkdir -p "$(dirname "$kubeconfig")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

if [ "$(docker inspect -f '{{.State.Running}}' "$registry" 2>/dev/null || true)" != true ]; then
    say "starting the registry $registry on 127.0.0.1:$port"
    docker run -d --restart=always -p "127.0.0.1:$port:5000" --network bridge \
        --name "$registry" "$registry_image" >/dev/null
fi

if ! kind get clusters 2>/dev/null | grep -qx "$name"; then
    say "creating the cluster $name"
    # Calico replaces the default network plugin; 192.168.0.0/16 is its default pool.
    cat > "$tmp/cluster.yaml" <<EOF
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
networking:
  disableDefaultCNI: true
  podSubnet: 192.168.0.0/16
nodes:
  - role: control-plane
EOF
    kind create cluster --name "$name" --image "$node_image" --kubeconfig "$kubeconfig" \
        --config "$tmp/cluster.yaml" --wait 0s >&2
fi
kind get kubeconfig --name "$name" > "$kubeconfig"
chmod 600 "$kubeconfig"

# The build machine shares its cores with other work.
if [ "$(uname -s)" = Darwin ]; then
    docker update --cpus 2 --memory 6g --memory-swap 6g "$name-control-plane" >/dev/null
fi

# The node pulls localhost:<port>/... from the registry container (kind's documented
# recipe; node images from v0.27.0 read /etc/containerd/certs.d).
for node in $(kind get nodes --name "$name"); do
    docker exec "$node" mkdir -p "/etc/containerd/certs.d/localhost:$port"
    printf '[host."http://%s:5000"]\n' "$registry" |
        docker exec -i "$node" cp /dev/stdin "/etc/containerd/certs.d/localhost:$port/hosts.toml"
done
if [ "$(docker inspect -f "{{json (index .NetworkSettings.Networks \"$network\")}}" "$registry")" = null ]; then
    docker network connect "$network" "$registry"
fi
k apply -f - >&2 <<EOF
apiVersion: v1
kind: ConfigMap
metadata:
  name: local-registry-hosting
  namespace: kube-public
data:
  localRegistryHosting.v1: |
    host: "localhost:$port"
    help: "https://kind.sigs.k8s.io/docs/user/local-registry/"
EOF

say "installing Calico"
curl -fsSL --retry 5 --retry-all-errors --retry-delay 2 -o "$tmp/calico.yaml" "$calico_url"
if [ "$(sha256 "$tmp/calico.yaml")" != "$calico_sha256" ]; then
    say "the Calico manifest does not match its checksum"
    exit 1
fi
k apply --server-side -f "$tmp/calico.yaml" >/dev/null
k -n kube-system rollout status daemonset/calico-node --timeout=600s >&2
k wait --for=condition=Ready node --all --timeout=300s >&2

if [ "${KNOGGIN_SKIP_BUILD:-}" != 1 ]; then
    say "building $image"
    docker build -f "$root/deploy/Dockerfile" --build-arg SKIP_MODEL=1 \
        ${CARGO_BUILD_JOBS:+--build-arg "CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS"} \
        -t "$image" "$root" >&2
fi
tag=localhost:$port/knoggin:${image##*:}
docker tag "$image" "$tag"
docker push "$tag" > "$tmp/push.log"
digest=$(grep -o 'digest: sha256:[0-9a-f]\{64\}' "$tmp/push.log" | head -n 1 | cut -d' ' -f2)
if [ -z "$digest" ]; then
    say "no digest in the push output"
    cat "$tmp/push.log" >&2
    exit 1
fi

echo "KNOGGIN_KIND_KUBECONFIG=$kubeconfig"
echo "KNOGGIN_KIND_IMAGE=localhost:$port/knoggin@$digest"
