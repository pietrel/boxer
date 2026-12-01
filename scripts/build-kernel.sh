#!/usr/bin/env bash
set -euo pipefail

# Build a minimal uncompressed x86_64 Linux kernel (`vmlinux`) for Boxer microVMs.
#
# Usage:
#   ./scripts/build-kernel.sh [output_path]
#
# Environment overrides:
#   KERNEL_VERSION=6.12.9   Linux tarball version to download
#   BUILD_DIR=/tmp/boxer-k  Working directory for kernel source and build artifacts

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

KERNEL_VERSION="${KERNEL_VERSION:-6.12.9}"
MAJOR_SERIES="${KERNEL_VERSION%%.*}.x"
OUT_PATH="${1:-${REPO_ROOT}/vmlinux}"
BUILD_DIR="${BUILD_DIR:-${REPO_ROOT}/target/kernel-build}"
CONFIG_FRAGMENT="${REPO_ROOT}/kernel/microvm-x86_64.config"

TARBALL="linux-${KERNEL_VERSION}.tar.xz"
URL="https://cdn.kernel.org/pub/linux/kernel/v${MAJOR_SERIES}/${TARBALL}"

echo "==> Checking host kernel build prerequisites..."
for tool in curl tar make gcc flex bison bc; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
        echo "Error: required build tool '${tool}' not found in PATH." >&2
        echo "Install kernel build dependencies (e.g., gcc make flex bison bc elfutils-libelf-devel openssl-devel perl)." >&2
        exit 1
    fi
done

mkdir -p "${BUILD_DIR}"
cd "${BUILD_DIR}"

if [ ! -f "${TARBALL}" ]; then
    echo "==> Downloading Linux ${KERNEL_VERSION} from ${URL}..."
    curl -fL --retry 3 -o "${TARBALL}.part" "${URL}"
    mv "${TARBALL}.part" "${TARBALL}"
fi

SRC_DIR="${BUILD_DIR}/linux-${KERNEL_VERSION}"
if [ ! -d "${SRC_DIR}" ]; then
    echo "==> Extracting ${TARBALL}..."
    tar -xf "${TARBALL}"
fi

cd "${SRC_DIR}"

echo "==> Generating minimal x86_64 microVM .config..."
make ARCH=x86_64 allnoconfig
./scripts/kconfig/merge_config.sh -m .config "${CONFIG_FRAGMENT}"
make ARCH=x86_64 olddefconfig

JOBS="$(nproc 2>/dev/null || echo 4)"
echo "==> Compiling uncompressed vmlinux using ${JOBS} parallel jobs..."
make ARCH=x86_64 -j"${JOBS}" vmlinux

mkdir -p "$(dirname "${OUT_PATH}")"
cp -f "${SRC_DIR}/vmlinux" "${OUT_PATH}"

echo "==> Built uncompressed kernel: ${OUT_PATH}"
ls -lh "${OUT_PATH}"
file "${OUT_PATH}" || true
