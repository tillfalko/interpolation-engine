# interpolation-engine as a native glibc package (callPackage-style).
#
# Options (all off by default):
#   audioSupport     playing audio blobs through `speak` (crate feature `audio`). No GPU needed.
#   ttsSupport       speech synthesis for `speak` and chat voice output (crate feature `tts`, which
#                    includes `audio`). Needs an NVIDIA GPU: synthesis runs on CUDA. Build with a
#                    nixpkgs that has `config.cudaSupport = true` and `config.allowUnfree = true`;
#                    `config.cudaCapabilities` picks the GPU architectures compiled for.
#   editPairsSupport the `--edit-pairs-file` option (crate feature `edit-pairs`).
#
# Requires rustc >= 1.88 (nixos-unstable and other recent channels satisfy it; nixos-25.05 ships
# rustc 1.86 — there, pass a newer `rustPlatform`, e.g. from rust-overlay).
#
# With ttsSupport, the engine runs Breeze TTS 2 in-process through libbreeze, the C library of
# Breeze-TTS-2.cpp, which it loads at run time from BREEZE_LIB_PATH (set by the wrapper below).
# libbreeze is its own derivation, so rebuilding the engine never recompiles its CUDA code. The
# model (a 6.3 GB GGUF) is downloaded into the user's cache on first use.

{ lib
, stdenv
, rustPlatform
, fetchFromGitHub
, pkg-config
, nasm
, perl
, cmake
, ninja
, makeWrapper
, autoAddDriverRunpath
, cudaPackages
, cacert
, audioSupport ? false
, ttsSupport ? false
, editPairsSupport ? false
}:

let
  # Breeze-TTS-2.cpp's C API library at a pinned commit, with the engine's patch: plain cloning from
  # an empty instruction, a reusable encoded voice, and ggml's log routed to the host.
  libbreeze = stdenv.mkDerivation {
    pname = "libbreeze";
    version = "0-unstable-2026-11-15";

    src = fetchFromGitHub {
      owner = "HoppouAI";
      repo = "Breeze-TTS-2.cpp";
      rev = "155e60818433ea6322367aff8f8436ba790f6fbe";
      fetchSubmodules = true;
      hash = "sha256-niKzijE0kyCWTjzHQ4FKdTj683PexO+vTqKHNx4VvLY=";
    };

    patches = [ ./implementation/breeze/breeze-tts-2-cpp.patch ];

    nativeBuildInputs = [ cmake ninja cudaPackages.cuda_nvcc autoAddDriverRunpath ];
    buildInputs = with cudaPackages; [ cuda_cccl cuda_cudart libcublas ];

    # ggml is linked into libbreeze.so (no separate libggml*.so to install); OpenMP is off because
    # the GPU does the work and ggml's own thread pool covers the CPU side.
    cmakeFlags = [
      (lib.cmakeBool "BREEZE_CUDA" true)
      (lib.cmakeBool "BREEZE_VULKAN" false)
      (lib.cmakeBool "BREEZE_BUILD_SHARED" true)
      (lib.cmakeBool "BREEZE_BUILD_CLI" false)
      (lib.cmakeBool "BREEZE_BUILD_SERVER" false)
      (lib.cmakeBool "BUILD_SHARED_LIBS" false)
      (lib.cmakeBool "CMAKE_POSITION_INDEPENDENT_CODE" true)
      (lib.cmakeBool "GGML_OPENMP" false)
      (lib.cmakeFeature "CMAKE_CUDA_ARCHITECTURES" cudaPackages.flags.cmakeCudaArchitecturesString)
    ];

    ninjaFlags = [ "breeze" ];

    installPhase = ''
      runHook preInstall
      install -Dm755 libbreeze.so $out/lib/libbreeze.so
      runHook postInstall
    '';
  };
in
rustPlatform.buildRustPackage {
  pname = "interpolation-engine";
  version = "0.1.0";

  # Just the crate, excluding the multi-GB `target/` build dir.
  src = lib.cleanSourceWith {
    src = ./implementation;
    filter = path: type: baseNameOf path != "target" && lib.cleanSourceFilter path type;
  };

  cargoLock.lockFile = ./implementation/Cargo.lock;

  buildNoDefaultFeatures = true;
  buildFeatures = lib.optionals ttsSupport [ "tts" ]
    ++ lib.optionals (audioSupport && !ttsSupport) [ "audio" ]
    ++ lib.optionals editPairsSupport [ "edit-pairs" ];

  # Native builders: nasm (rav1e/ravif via `image`), perl (ring), pkg-config/cmake (various -sys);
  # mimalloc/onig build C with the stdenv cc. makeWrapper for the runtime env below.
  nativeBuildInputs = [ pkg-config nasm perl cmake makeWrapper ];

  # Give reqwest/rustls a CA bundle for HTTPS. With ttsSupport, also point the binary at the
  # libbreeze it loads (it is not linked).
  postInstall = ''
    wrapProgram $out/bin/interpolation-engine \
      --set-default SSL_CERT_FILE ${cacert}/etc/ssl/certs/ca-bundle.crt${lib.optionalString ttsSupport " \\\n      --set BREEZE_LIB_PATH ${libbreeze}/lib/libbreeze.so"}
  '';

  # Tests need the network / a terminal; skip them in the build sandbox.
  doCheck = false;

  meta = {
    description = "interpolation-engine (.ie DSL interpreter)";
    platforms = lib.platforms.linux;
    mainProgram = "interpolation-engine";
  };
}
