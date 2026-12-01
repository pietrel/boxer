#!/usr/bin/env bash
set -euo pipefail

# Start the Boxer web example in the background on http://127.0.0.1:8080.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

KERNEL="${KERNEL:-}"
ROOTFS="${ROOTFS:-${REPO_ROOT}/web.ext4}"
BOXER_BIN="${BOXER_BIN:-${REPO_ROOT}/target/release/boxer}"
HOST_PORT="${HOST_PORT:-8080}"
CONTAINER_NAME="${CONTAINER_NAME:-web}"

KERNEL_ARGS=()
if [ -n "${KERNEL}" ]; then
    KERNEL_ARGS=(--kernel "${KERNEL}")
fi

if [ ! -x "${BOXER_BIN}" ]; then
    BOXER_BIN="${REPO_ROOT}/target/debug/boxer"
fi

if [ ! -f "${ROOTFS}" ]; then
    echo "Rootfs '${ROOTFS}' not found. Building it first..."
    "${BOXER_BIN}" build "${SCRIPT_DIR}" "${KERNEL_ARGS[@]}" -o "${ROOTFS}"
fi

ID="$("${BOXER_BIN}" run "${KERNEL_ARGS[@]}" --name "${CONTAINER_NAME}" --rootfs "${ROOTFS}" -p "${HOST_PORT}:8080")"
echo "Started container '${CONTAINER_NAME}' (${ID}) at http://127.0.0.1:${HOST_PORT}"
echo "Inspect: ${BOXER_BIN} ps"
echo "Exec:    ${BOXER_BIN} exec ${CONTAINER_NAME} uname -a"
echo "Stop:    ${BOXER_BIN} stop ${CONTAINER_NAME}"
