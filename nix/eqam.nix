# What the server runs on the EQAM-420B itself: `pokeword.bflt`, the Nios II program of the
# program-table patch (crates/tb-eqam/src/table_patch, tools/tablepatch/pokeword.S), built
# here and embedded by the server as TB_POKEWORD, like the kernel images.
#
#   nios2Binutils  the assembler and linker for the unit's CPU. The Nios II target was removed
#                  from binutils after 2.42, so this is that release, built for nios2-elf.
#   pokeword       pokeword.bflt, by tools/tablepatch/build.py, which also checks it: the
#                  disassembly (one store, followed by the cache flushes; no call) and every
#                  state of the tool in the Nios II emulator against a fake victim.
{ pkgs, root }:
let
  inherit (pkgs) lib;
  fs = lib.fileset;
  nios2Binutils = pkgs.stdenv.mkDerivation {
    pname = "binutils-nios2-elf";
    version = "2.42";
    src = pkgs.fetchurl {
      url = "mirror://gnu/binutils/binutils-2.42.tar.xz";
      sha256 = "f6e4d41fd5fc778b06b7891457b3620da5ecea1006c6a4a41ae998109f85a800";
    };
    nativeBuildInputs = [
      pkgs.bison
      pkgs.texinfo
      pkgs.perl
    ];
    buildInputs = [ pkgs.zlib ];
    configureFlags = [
      "--target=nios2-elf"
      "--disable-nls"
      "--disable-werror"
      "--disable-gdb"
      "--disable-gprofng"
      "--disable-sim"
      "--with-system-zlib"
    ];
    enableParallelBuilding = true;
    doCheck = false;
  };
  pokeword =
    pkgs.runCommand "pokeword"
      {
        nativeBuildInputs = [ pkgs.python3 ];
        src = fs.toSource {
          inherit root;
          fileset = fs.unions [
            (root + "/tools/tablepatch/pokeword.S")
            (root + "/tools/tablepatch/build.py")
            (root + "/tools/tablepatch/apply.py")
            (root + "/tools/tablepatch/nios2emu.py")
          ];
        };
        NIOS2_BIN = "${nios2Binutils}/bin";
      }
      ''
        mkdir -p $out
        python3 -I $src/tools/tablepatch/build.py $out/pokeword.bflt | tail -1
      '';
in
{
  inherit nios2Binutils pokeword;
}
