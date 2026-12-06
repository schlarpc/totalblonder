# The browser tuner's WebAssembly core (crates/tb-player): the same Cargo workspace planned
# for wasm32-unknown-unknown with the project's compiler plus that target's standard library,
# as a repository of its own (flake.nix), so that the server's package can take the result
# (TB_PLAYER_DIR) without a cycle. A plain core module (preset null: no wasm-bindgen, no
# wasm-opt): the player calls its C ABI from plain JavaScript. SIMD128 is a target feature on
# stable Rust; every browser with WebAssembly SIMD (Chrome 91, Firefox 89, Safari 16.4) runs it.
# Single-threaded: threads would need the atomics feature and a standard library rebuilt with
# it (-Zbuild-std, nightly), with SharedArrayBuffer (the page is cross-origin isolated
# already); not needed at the measured speeds (docs/SPEC.md §13.6).
{ pkgs, root, ... }:
let
  toolchain = (pkgs.rust-bin.fromRustupToolchainFile (root + "/rust-toolchain.toml")).override {
    targets = [ "wasm32-unknown-unknown" ];
  };
in
{
  workspaces.default = {
    path = ".";
    toolchain = {
      rustc = toolchain;
      cargo = toolchain;
    };
    targets.wasm32-unknown-unknown = {
      variantDefaults = {
        packages = [ "tb-player" ];
        tests = false;
      };
    };
    defaultTarget = "wasm32-unknown-unknown";
  };
  targets.wasm32-unknown-unknown = {
    preset = null;
    rustflags = [
      "-C"
      "target-feature=+simd128"
    ];
  };
}
