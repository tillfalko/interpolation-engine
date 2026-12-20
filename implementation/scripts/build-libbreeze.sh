#!/usr/bin/env bash
# Builds libbreeze.so, the Breeze TTS 2 runtime the engine loads at run time (BREEZE_LIB_PATH), from
# Breeze-TTS-2.cpp at a pinned commit with breeze/breeze-tts-2-cpp.patch applied. The CUDA runtime
# and cuBLAS are linked in statically, so the result needs only the NVIDIA driver to run.
#
# usage: scripts/build-libbreeze.sh [OUT_DIR]      (default: target/libbreeze)
# needs: git, cmake, ninja or make, and a CUDA toolkit with nvcc and the static cudart/cuBLAS
#        archives. On Debian with NVIDIA's repository:
#          apt-get install cmake ninja-build cuda-nvcc-12-8 cuda-cudart-dev-12-8 libcublas-dev-12-8 cuda-cccl-12-8
# env:   CUDA_ARCHS  GPU architectures to compile for (default 86, the RTX 30 series)
set -euo pipefail

REPO=https://github.com/HoppouAI/Breeze-TTS-2.cpp
COMMIT=155e60818433ea6322367aff8f8436ba790f6fbe
here="$(cd "$(dirname "$0")/.." && pwd)"
out="$(realpath -m "${1:-$here/target/libbreeze}")"
src="$out/src"

nvcc=$(command -v nvcc || ls /usr/local/cuda/bin/nvcc 2>/dev/null || true)
[ -n "$nvcc" ] || { echo "nvcc not found: install a CUDA toolkit (see the header of $0)" >&2; exit 1; }
generator=$(command -v ninja >/dev/null && echo Ninja || echo "Unix Makefiles")

if [ "$(git -C "$src" rev-parse HEAD 2>/dev/null)" != "$COMMIT" ]; then
  rm -rf "$src"
  git init -q "$src"
  git -C "$src" fetch -q --depth 1 "$REPO" "$COMMIT"
  git -C "$src" checkout -q FETCH_HEAD
  git -C "$src" submodule -q update --init --depth 1
fi
git -C "$src" checkout -q -- .
git -C "$src" apply "$here/breeze/breeze-tts-2-cpp.patch"

cmake -S "$src" -B "$out/build" -G "$generator" \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_CUDA_COMPILER="$nvcc" \
  -DCMAKE_CUDA_ARCHITECTURES="${CUDA_ARCHS:-86}" \
  -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
  -DBUILD_SHARED_LIBS=OFF \
  -DGGML_STATIC=ON \
  -DGGML_OPENMP=OFF \
  -DBREEZE_CUDA=ON -DBREEZE_VULKAN=OFF \
  -DBREEZE_BUILD_SHARED=ON -DBREEZE_BUILD_CLI=OFF -DBREEZE_BUILD_SERVER=OFF
cmake --build "$out/build" --target breeze -j "$(nproc)"
cp "$out/build/libbreeze.so" "$out/libbreeze.so"
echo "built $out/libbreeze.so"
echo "run the engine with BREEZE_LIB_PATH=$out/libbreeze.so"
