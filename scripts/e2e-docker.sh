#!/usr/bin/env bash
# End-to-end test of the remote tmux manager against a real EC2 stand-in:
# a Docker container running OpenSSH + tmux. Requires Docker.
#
#   scripts/e2e-docker.sh            # build image, run container, run E2E test
#
# Uses port 2222 by default (override DECKTERM_E2E_PORT). Host-key pins go to
# target/e2e-known_hosts so your real ~/.ssh/known_hosts is untouched.
set -euo pipefail

if ! command -v docker >/dev/null 2>&1; then
    echo "error: docker not found in PATH" >&2
    exit 1
fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PORT="${DECKTERM_E2E_PORT:-2222}"
IMAGE="deckterm-ec2-sim"

echo "==> building $IMAGE"
docker build -t "$IMAGE" "$ROOT/docker/ec2-sim"

echo "==> starting container on 127.0.0.1:$PORT"
CID="$(docker run -d -p "127.0.0.1:${PORT}:22" "$IMAGE")"
cleanup() { docker rm -f "$CID" >/dev/null 2>&1 || true; }
trap cleanup EXIT

# Wait for sshd to accept TCP connections.
for _ in $(seq 1 30); do
    if (exec 3<>"/dev/tcp/127.0.0.1/${PORT}") 2>/dev/null; then
        exec 3>&- 3<&-
        break
    fi
    sleep 1
done

echo "==> running tmux_ec2_docker E2E test"
cd "$ROOT"
DECKTERM_E2E_HOST=127.0.0.1 \
DECKTERM_E2E_PORT="$PORT" \
DECKTERM_E2E_USER=ubuntu \
DECKTERM_E2E_PASSWORD=secret \
DECKTERM_KNOWN_HOSTS="$ROOT/target/e2e-known_hosts" \
    cargo test --test tmux_e2e_docker -- --ignored --nocapture

echo "==> OK"
