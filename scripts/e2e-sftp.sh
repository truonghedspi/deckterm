#!/usr/bin/env bash
# End-to-end test of the remote file explorer backend (SFTP pool + cache +
# atomic save) against a real OpenSSH server (internal-sftp) in a container.
# Works with podman or docker; podman is preferred when both are available.
#
#   scripts/e2e-sftp.sh                     # build image, run container, run E2E
#   DECKTERM_E2E_PORT=2224 scripts/e2e-sftp.sh
#   DECKTERM_CONTAINER_ENGINE=docker scripts/e2e-sftp.sh
#
# Uses port 2223 by default (2222 is reserved for the tmux E2E). Host-key pins
# go to target/e2e-known_hosts so your real ~/.ssh/known_hosts is untouched.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PORT="${DECKTERM_E2E_PORT:-2223}"
IMAGE="deckterm-ec2-sim"

ENGINE="${DECKTERM_CONTAINER_ENGINE:-}"
if [[ -z "$ENGINE" ]]; then
    if command -v podman >/dev/null 2>&1 && podman info >/dev/null 2>&1; then
        ENGINE=podman
    elif command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
        ENGINE=docker
    else
        echo "error: no working container engine (podman or docker)" >&2
        echo "hint: 'podman machine start' (macOS) or start Docker Desktop" >&2
        exit 1
    fi
fi
echo "==> container engine: $ENGINE"

echo "==> building $IMAGE"
"$ENGINE" build -t "$IMAGE" "$ROOT/docker/ec2-sim"

echo "==> starting container on 127.0.0.1:$PORT"
CID="$("$ENGINE" run -d -p "127.0.0.1:${PORT}:22" "$IMAGE")"
cleanup() { "$ENGINE" rm -f "$CID" >/dev/null 2>&1 || true; }
trap cleanup EXIT

# Wait for sshd to accept TCP connections.
READY=0
for _ in $(seq 1 30); do
    if (exec 3<>"/dev/tcp/127.0.0.1/${PORT}") 2>/dev/null; then
        exec 3>&- 3<&-
        READY=1
        break
    fi
    sleep 1
done
if [[ "$READY" != "1" ]]; then
    echo "error: sshd did not come up on 127.0.0.1:$PORT" >&2
    "$ENGINE" logs "$CID" >&2 || true
    exit 1
fi

echo "==> running sftp_explorer_e2e test"
cd "$ROOT"
DECKTERM_E2E_HOST=127.0.0.1 \
DECKTERM_E2E_PORT="$PORT" \
DECKTERM_E2E_USER=ubuntu \
DECKTERM_E2E_PASSWORD=secret \
DECKTERM_KNOWN_HOSTS="$ROOT/target/e2e-known_hosts" \
    cargo test --test sftp_explorer_e2e -- --ignored --nocapture

# Prove the pool kept a single SSH connection: sshd logs one "Accepted" line
# per authenticated connection.
ACCEPTED="$("$ENGINE" logs "$CID" 2>&1 | grep -c "Accepted password" || true)"
echo "==> sshd authenticated connections during the test: $ACCEPTED"
if [[ "$ACCEPTED" != "1" ]]; then
    echo "error: expected exactly 1 SSH connection (persistent SFTP pool), got $ACCEPTED" >&2
    exit 1
fi

echo "==> OK"
