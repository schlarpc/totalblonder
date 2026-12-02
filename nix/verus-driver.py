"""The rustc wrapper of the `verus` variant (nix/rust.nix, workspace `proofs`): what `cargo
verus` does for each crate, done where the crate is compiled.

usage: verus-driver.py VERUS RUSTC ARGS...   (breakbulk starts it as Cargo starts a
`build.rustc-wrapper`: once per crate, with the crate's CARGO_* variables set)

`cargo verus verify` runs `cargo check` with Verus's driver as the wrapper and tells the
driver about every package through environment variables it computes from `cargo metadata`
(Verus, source/cargo-verus/src/subcommands.rs, `make_cargo_plan`; the driver's side is
source/rust_verify/src/cargo_verus.rs). The variables are keyed by the package's name,
version and a hash of its manifest path, and in a breakbulk unit that path is a store path
of the package's source: so they are computed here, from the same source of truth `cargo
verus` reads, the package's `[package.metadata.verus]`:

  verify              the crate is verified (with `is-vstd`: Verus's own library, built with
                      its proofs trusted, as `cargo verus` does without --verify-deps)
  is-builtin, is-builtin-macros   Verus's support crates
  is-core, no-vstd    passed on

A verified crate imports the proofs of every verified crate it depends on: the driver looks
for `<crate file>.vir` beside each `--extern` and in the dependency directories, which is
where breakbulk puts a dependency's side files. Every other crate goes to rustc unchanged."""
import hashlib
import os
import re
import sys
import tomllib

SEP = "__VERUS_DRIVER_ARGS_SEP__"


def pack(args):
    return "".join(SEP + a for a in args)


def imports(argv):
    """Names of the crates among the dependencies that have proofs (a .vir beside them)."""
    names = set()
    it = iter(argv)
    for a in it:
        if a == "--extern":
            a = "--extern=" + next(it, "")
        if a.startswith("--extern="):
            spec = a[len("--extern="):]
            if "=" in spec:
                name, path = spec.split("=", 1)
                if os.path.exists(os.path.splitext(path)[0] + ".vir"):
                    names.add(name.rsplit(":", 1)[-1])
            continue
        if a == "-L":
            a = "-L" + next(it, "")
        if a.startswith("-Ldependency="):
            d = a[len("-Ldependency="):]
            if os.path.isdir(d):
                for f in os.listdir(d):
                    m = re.fullmatch(r"lib(.+)-[0-9a-f]+\.vir", f)
                    if m:
                        names.add(m.group(1))
    return sorted(names)


def main():
    verus, argv = sys.argv[1], sys.argv[2:]
    env = dict(os.environ)
    env["__VERUS_DRIVER_VIA_CARGO__"] = "1"
    env["RUSTC_BOOTSTRAP"] = "1"
    # (the driver's names of these two begin with a space)
    env[" __VERUS_DRIVER_ARGS__"] = pack(["--VIA-CARGO", "compile-when-not-primary-package"])
    name, version, mdir = (env.get(k) for k in ("CARGO_PKG_NAME", "CARGO_PKG_VERSION", "CARGO_MANIFEST_DIR"))
    if name and version and mdir:
        manifest = mdir + os.sep + "Cargo.toml"
        try:
            with open(manifest, "rb") as f:
                meta = tomllib.load(f).get("package", {}).get("metadata", {}).get("verus", {})
        except OSError:
            meta = {}
        pid = f"{name}-{version}-{hashlib.sha256(manifest.encode()).hexdigest()[:12]}"
        if meta.get("is-builtin"):
            env[" __VERUS_DRIVER_IS_BUILTIN_" + pid] = "1"
        if meta.get("is-builtin-macros"):
            env[" __VERUS_DRIVER_IS_BUILTIN_MACROS_" + pid] = "1"
        if meta.get("verify"):
            env["__VERUS_DRIVER_VERIFY_" + pid] = "1"
            args = []
            if meta.get("is-core"):
                args.append("--is-core")
            if meta.get("is-vstd"):
                args += ["--is-vstd", "--no-verify"]
            if meta.get("no-vstd"):
                args.append("--no-vstd")
            for n in imports(argv):
                args += ["--VIA-CARGO", "import-dep-if-present=" + n]
            if args:
                env[" __VERUS_DRIVER_ARGS_FOR_" + pid] = pack(args)
    os.execve(verus, [verus] + argv, env)


main()
