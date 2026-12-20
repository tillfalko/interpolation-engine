# Convenience entry so `nix-build` works standalone against your channel's nixpkgs:
#
#   nix-build                                    # without TTS and edit pairs
#   nix-build --arg audioSupport true            # with audio-blob playback
#   nix-build --arg editPairsSupport true        # with --edit-pairs-file
#   nix-build --arg ttsSupport true \            # with TTS (needs an NVIDIA GPU, unfree CUDA)
#     --arg config '{ allowUnfree = true; cudaSupport = true; }'
#
# For NixOS configuration.nix, use the package directly instead:
#
#   environment.systemPackages = [ (pkgs.callPackage /path/to/this/repo/package.nix { }) ];
#   # With TTS and edit pairs:
#   environment.systemPackages = [
#     (pkgs.callPackage /path/to/this/repo/package.nix { ttsSupport = true; editPairsSupport = true; })
#   ];
#   # ...TTS needs `nixpkgs.config.allowUnfree = true;` and `nixpkgs.config.cudaSupport = true;`.
#
# (See package.nix for the requirements.)
{ config ? { }
, pkgs ? import <nixpkgs> { inherit config; }
, audioSupport ? false
, ttsSupport ? false
, editPairsSupport ? false
}:

pkgs.callPackage ./package.nix { inherit audioSupport ttsSupport editPairsSupport; }
