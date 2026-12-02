# Verus (https://github.com/verus-lang/verus), the verifier of crates/tb-pool's proofs, and the
# check that runs it. nixpkgs has no Verus, and Verus is built against one exact Rust compiler
# (its `rust_verify` links that compiler's librustc_driver), which is not the workspace's
# (rust-toolchain.toml). So this takes the project's release build and the compiler it names
# (`version.json` of the release: "toolchain"), each by hash, and puts them together: nothing of
# it enters the server's build, which compiles the same source with the workspace's compiler.
{ pkgs, root }:
let
  inherit (pkgs) lib;
  version = "0.2026.11.29.f823b28";
  rustVersion = "1.100.0";
  target = "x86_64-unknown-linux-gnu";
  release = pkgs.fetchurl {
    url = "https://github.com/verus-lang/verus/releases/download/release/${version}/verus-${version}-x86-linux.zip";
    sha256 = "1cb9ec46bb68674a46697f1abb50b2471eda7bd91604cc5fca616821678acb16";
  };
  rustc = pkgs.fetchurl {
    url = "https://static.rust-lang.org/dist/rustc-${rustVersion}-${target}.tar.xz";
    sha256 = "f1d0b1dec81dab6f523cd098507763487b0d4bd7fd2c87582f154128719be03b";
  };
  rustStd = pkgs.fetchurl {
    url = "https://static.rust-lang.org/dist/rust-std-${rustVersion}-${target}.tar.xz";
    sha256 = "4591b6486594ded52ecd6135db95bf9355bbd3ca7a380888b141528bbcf9a5d4";
  };
  verus = pkgs.stdenv.mkDerivation {
    pname = "verus";
    inherit version;
    dontUnpack = true;
    nativeBuildInputs = [
      pkgs.autoPatchelfHook
      pkgs.makeWrapper
      pkgs.unzip
    ];
    buildInputs = [
      pkgs.stdenv.cc.cc.lib
      pkgs.zlib
    ];
    installPhase = ''
      mkdir -p $out/toolchain $out/libexec $out/bin
      tar xf ${rustc}
      cp -r rustc-${rustVersion}-${target}/rustc/bin rustc-${rustVersion}-${target}/rustc/lib $out/toolchain/
      tar xf ${rustStd}
      cp -r rust-std-${rustVersion}-${target}/rust-std-${target}/lib/rustlib/${target}/lib \
        $out/toolchain/lib/rustlib/${target}/
      unzip -q ${release}
      cp -r verus-x86-linux $out/libexec/verus
      chmod +x $out/libexec/verus/rust_verify $out/libexec/verus/z3
      # `rust_verify` is the verifier itself (the release's `verus` only finds a rustup
      # toolchain and runs it); the compiler's libraries are found by its run path.
      patchelf --add-rpath $out/toolchain/lib $out/libexec/verus/rust_verify
      makeWrapper $out/libexec/verus/rust_verify $out/bin/verus \
        --set VERUS_Z3_PATH $out/libexec/verus/z3 \
        --prefix LD_LIBRARY_PATH : $out/toolchain/lib
    '';
    # the launcher and the cargo front end want rustup; neither is used
    preFixup = ''
      rm -f $out/libexec/verus/verus $out/libexec/verus/cargo-verus
    '';
    meta = {
      mainProgram = "verus";
      description = "Verus, a verifier for Rust (release build), with the compiler it is built against";
      homepage = "https://github.com/verus-lang/verus";
      license = lib.licenses.mit;
      platforms = [ "x86_64-linux" ];
      sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
    };
  };
  src = lib.fileset.toSource {
    root = root + "/crates/tb-pool";
    fileset = root + "/crates/tb-pool/src";
  };
in
{
  inherit verus;
  # Every proof of crates/tb-pool, checked: the same files the server compiles.
  checks.tb-pool-verus = pkgs.runCommand "tb-pool-verus" { nativeBuildInputs = [ verus ]; } ''
    verus --crate-type=lib --crate-name tb_pool ${src}/src/lib.rs 2>&1 | tee log
    grep -q 'verification results:: [1-9][0-9]* verified, 0 errors' log
    cp log $out
  '';
}
