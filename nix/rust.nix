# breakbulk configuration of the Cargo workspace (one derivation per Cargo unit).
# `kernels` is nix/kernels.nix, passed through mkRepository's specialArgs.
{
  pkgs,
  root,
  breakbulk,
  kernels,
  proofs,
  eqam,
  player,
  ui,
  ...
}:
let
  toolchain = pkgs.rust-bin.fromRustupToolchainFile (root + "/rust-toolchain.toml");
  # libav for tb-decode (see packages.ffmpeg-sys-the-third below).
  ffmpeg = pkgs.ffmpeg-headless;
in
{
  workspaces.default = {
    path = ".";
    toolchain = {
      rustc = toolchain;
      cargo = toolchain;
    };
    fmt.enable = true;
    imports = [
      (breakbulk.variants.clippy {
        args = [
          "-D"
          "warnings"
        ];
      })
    ];
    memberDefaults.test.runner = breakbulk.testRunners.nextest { };
    # The sandbox has no ffmpeg, no card, no user namespaces: a test that needs one of them
    # says it was skipped there; anywhere else it fails (TB_ALLOW_SKIP unset).
    memberDefaults.test.env.TB_ALLOW_SKIP = "1";
    # The bench plan (release profile, so its units are the products'): the GPU adapter's
    # protocol-cost bench, run on the card by `nix run .#gpu-bench`. In `nix flake check` it
    # runs once with --test, which measures nothing.
    variants.default.benches = [ "tb-device-gpu" ];
    # The tests of the reference adapter once more, with the kernels built with
    # AddressSanitizer (kernels.refLibAsan, linked by the crate's feature `asan`).
    variants.asan = {
      packages = [ "tb-device-ref" ];
      tests = [ "tb-device-ref" ];
      features = [ "asan" ];
      checks.products = false;
    };
  };

  # The proofs (nix/verus.nix): the same Cargo workspace once more, planned with the compiler
  # Verus is built against and compiled through Verus's driver, one unit per crate. A crate
  # whose Cargo.toml says `[package.metadata.verus] verify = true` is verified, and imports
  # the proofs of the verified crates it depends on (their .vir files, kept beside their
  # metadata); every other crate is only checked. The check
  # `proofs/<triple>/variant-verus/check` builds every unit, so `nix flake check` fails when
  # a proof does. A crate with proofs is added to `packages` here.
  workspaces.proofs = {
    path = ".";
    toolchain = {
      rustc = proofs.rust;
      cargo = proofs.rust;
    };
    # nothing is built with this compiler but the proofs
    variants.default.packages = false;
    variants.verus = {
      mode = "check";
      packages = [
        "tb-pool"
        "tb-m2v-rate"
        "tb-mux"
        "tb-statmux"
      ];
      rustcWrapper = "${proofs.driver}";
      sideFiles = [ ".vir" ];
    };
  };

  # The kernel builds enter the Rust units as store paths in the environment of the one
  # package that reads each.
  packages.tb-kernel-abi.env.TB_ABI_LAYOUT = kernels.abiLayout;
  # The program the server uploads to the modulator and runs there (nix/eqam.nix).
  packages.tb-eqam.env.TB_POKEWORD = "${eqam.pokeword}/pokeword.bflt";
  packages.tb-device-ref = {
    env = {
      TB_KERNELS_REF = kernels.refLib;
      TB_KERNELS_REF_ASAN = kernels.refLibAsan;
    };
    # For the runs of the variant `asan` (and harmless in the others): the sanitizer's runtime
    # is linked, not preloaded, so it is not the first library loaded; the fiber stacks of the
    # launcher live until the process ends, by design.
    test.env.ASAN_OPTIONS = "verify_asan_link_order=0:detect_leaks=0:abort_on_error=1";
  };
  packages.tb-device-gpu = {
    env = {
      TB_KERNEL_IMAGE_CUDA = "${kernels.deviceImage}/tb_kernels.ptx";
      TB_KERNEL_SYMBOLS_CUDA = "${kernels.deviceImage}/tb_kernels.sym";
      TB_KERNEL_IMAGE_HIP = "${kernels.deviceImageHip}/tb_kernels.hsaco";
      TB_KERNEL_SYMBOLS_HIP = "${kernels.deviceImageHip}/tb_kernels.sym";
    };
    # tests/plumbing.rs needs a card and its driver. Its tests are `#[ignore]`d, so the run
    # in `nix flake check` (and a bare `cargo test`) builds the binary and runs nothing; on the
    # machine with the card it runs outside the sandbox as the test app
    # default/x86_64-unknown-linux-gnu/tb-device-gpu/test/plumbing with --include-ignored
    # (alias: nix run .#gpu-plumbing; its tests are `cuda::...` and `hip::...`, one set per
    # runtime, so a filter picks the vendor of the machine).
    # benches/protocol.rs has no libtest harness, which nextest cannot list.
    bench.runner = breakbulk.testRunners.direct;
  };
  # The VA-API drivers of the decoder worker off NixOS (tb-decoder-client: after NixOS's own in
  # LIBVA_DRIVERS_PATH; the host's are built against libraries Nix's loader does not find).
  packages.tb-decoder-client.env.TB_VA_DRIVERS = "${pkgs.mesa}/lib/dri";
  # The HLS input's HTTP client is built with the system's root certificates, and its tests
  # build it (against listeners on 127.0.0.1). The sandbox has no /etc/ssl.
  # The virtual tuner's files ([tuner] player_dir by default; flake.nix builds them).
  packages.totalblonder.env.TB_PLAYER_DIR = "${player}";
  # The web UI's files ([control] ui_dir by default; flake.nix copies them, SPEC §13.8).
  packages.totalblonder.env.TB_UI_DIR = "${ui}";
  packages.totalblonder.test.env.SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
  # ingest.rs's caption test reads the player's MPEG-2 capture (include_bytes!).
  packages.totalblonder.test.sourceScope = [ ../crates/tb-player/src/testdata/server_mpeg2_captions.ts ];
  # libav for tb-decode. The -sys crate's build script finds the libraries with pkg-config and
  # runs bindgen on their headers (bindgenHook: libclang and the C include paths). ffmpeg-headless
  # of this nixpkgs is built with nv-codec-headers: `--enable-nvdec --enable-cuvid`, `ffmpeg
  # -hwaccels` lists cuda (the spike's C++ used pkgs.ffmpeg of the same nixpkgs revision: the same
  # libraries plus the desktop outputs). The driver's libraries (libnvcuvid.so.1, libcuda.so.1)
  # are loaded by name at run time and are not in the closure.
  packages.ffmpeg-sys-the-third = {
    nativeInputs = p: [
      p.pkg-config
      p.rustPlatform.bindgenHook
    ];
    inputs = p: [ p.ffmpeg-headless ];
  };
  # libx264 for tb-encworker, the sandboxed H.264 encoder and the only unit that links it
  # (GPL-2.0-or-later: the crate's license says so). The build script finds it with pkg-config
  # and runs bindgen on x264.h (bindgenHook: libclang and the C include paths); x264's
  # parameter structure changes between its builds, so its layout comes from this header.
  # The worker's tests spawn the binary itself (sandboxed, best effort in the build sandbox).
  packages.tb-encworker = {
    nativeInputs = p: [
      p.pkg-config
      p.rustPlatform.bindgenHook
    ];
    inputs = p: [ p.x264 ];
  };
  # tb-decode declares AVCUDADeviceContext itself (libavutil/hwcontext_cuda.h needs NVIDIA's
  # headers, so bindgen does not see it). This compiles static assertions on the declaration
  # against that header, with the nv-codec-headers this ffmpeg was built with.
  checks."tb-decode/cuda-layout" =
    pkgs.runCommandCC "tb-decode-cuda-layout"
      {
        src = root + "/crates/tb-decode/shim/cuda_layout.c";
        buildInputs = [
          ffmpeg
        ]
        ++ builtins.filter (i: pkgs.lib.hasPrefix "nv-codec-headers" (i.pname or "")) ffmpeg.buildInputs;
      }
      ''
        $CC -std=c11 -Wall -Werror -fsyntax-only $src
        touch $out
      '';
  # tb-avworker declares more of the same kind for the pictures that stay on the card:
  # AVCUDADeviceContext again, AVVAAPIFramesContext (libavutil/hwcontext_vaapi.h needs libva's
  # headers) and the libva records it sets a surface attribute with. Static assertions against
  # the headers of this ffmpeg and of the libva it was built with.
  checks."tb-avworker/hw-layout" =
    pkgs.runCommandCC "tb-avworker-hw-layout"
      {
        src = root + "/crates/tb-avworker/shim/hw_layout.c";
        buildInputs = [
          ffmpeg
        ]
        ++ builtins.filter (
          i:
          pkgs.lib.hasPrefix "nv-codec-headers" (i.pname or "") || pkgs.lib.hasPrefix "libva" (i.pname or "")
        ) ffmpeg.buildInputs;
      }
      ''
        $CC -std=c11 -Wall -Werror -fsyntax-only $src
        touch $out
      '';
  # The CUDA kernels live in this crate's directory but are built by nix/kernels.nix, not by
  # Cargo: keep them out of the crate's source view so a kernel edit does not rebuild every
  # crate that depends on the ABI.
  packages.tb-kernel-abi.sources.noKernels =
    { default, root, packageDir, ... }:
    pkgs.lib.fileset.difference default (root + "/${packageDir}/kernels");
}
