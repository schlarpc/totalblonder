# Verus (https://github.com/verus-lang/verus), the verifier of the workspace's proofs, for
# breakbulk's `verus` variant (nix/rust.nix, workspace `proofs`).
#
# nixpkgs has no Verus, and Verus is built against one exact Rust compiler (its `rust_verify`
# links that compiler's librustc_driver). So this takes the project's release build by hash
# and runs it on that compiler from rust-overlay, which is also the toolchain of the `proofs`
# workspace: the driver and the units it compiles have one sysroot, as breakbulk requires of a
# rustc wrapper. The server is built by the `default` workspace with rust-toolchain.toml's
# compiler from the same sources, the proofs erased by Verus's macro.
#
# One pin: `version` below. The compiler is the one the release names (checked when the
# driver is built), and `vstd` in Cargo.lock must be the library of the same release (checked
# when this file is evaluated).
{ pkgs, root }:
let
  inherit (pkgs) lib;
  version = "0.2026.11.29.f823b28";
  rustVersion = "1.100.0";
  release = pkgs.fetchurl {
    url = "https://github.com/verus-lang/verus/releases/download/release/${version}/verus-${version}-x86-linux.zip";
    sha256 = "1cb9ec46bb68674a46697f1abb50b2471eda7bd91604cc5fca616821678acb16";
  };
  # The compiler Verus was built against, and the `proofs` workspace's toolchain.
  rust = pkgs.rust-bin.stable.${rustVersion}.minimal;
  # vstd is published with each release as 0.0.0-<year>-<month>-<day>-<time>.
  date = lib.concatStringsSep "-" (lib.sublist 1 3 (lib.splitString "." version));
  locked = (lib.importTOML (root + "/Cargo.lock")).package;
  vstd = lib.findFirst (p: p.name == "vstd") null locked;
  vstdOk =
    vstd != null && lib.hasPrefix "0.0.0-${date}-" vstd.version
    || throw "nix/verus.nix: Verus ${version} checks the proofs, but Cargo.lock has vstd ${vstd.version or "(none)"}: the library must be the release's (0.0.0-${date}-…). Change both together.";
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
      rust
    ];
    installPhase = ''
      mkdir -p $out/libexec $out/bin
      unzip -q ${release}
      cp -r verus-x86-linux $out/libexec/verus
      chmod +x $out/libexec/verus/rust_verify $out/libexec/verus/z3
      grep -q '"toolchain": "${rustVersion}-' $out/libexec/verus/version.json \
        || { echo "this Verus release is not built against Rust ${rustVersion}:"; cat $out/libexec/verus/version.json; exit 1; }
      # `rust_verify` is the verifier itself (the release's `verus` only finds a rustup
      # toolchain and runs it). It finds the compiler's libraries, and from them the sysroot,
      # in the toolchain.
      patchelf --add-rpath ${rust}/lib $out/libexec/verus/rust_verify
      makeWrapper $out/libexec/verus/rust_verify $out/bin/verus \
        --set VERUS_Z3_PATH $out/libexec/verus/z3 \
        --prefix LD_LIBRARY_PATH : ${rust}/lib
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
  # What breakbulk starts for every crate of the `verus` variant: `cargo verus`'s settings for
  # the crate, then the driver (nix/verus-driver.py).
  driver = pkgs.writeShellScript "verus-driver" ''
    exec ${pkgs.python3}/bin/python3 -I ${./verus-driver.py} ${verus}/bin/verus "$@"
  '';
in
assert vstdOk;
{
  inherit verus rust driver;
}
