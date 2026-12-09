{
  description = "totalblonder: MPEG transport-stream server for an EQAM-420B, and its CUDA MPEG-2 encoder";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # One derivation per Cargo unit. Not following our nixpkgs: breakbulk's own tools then stay
    # the same when nixpkgs is updated (breakbulk docs, "Following your nixpkgs").
    breakbulk.url = "github:schlarpc/breakbulk";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      breakbulk,
      rust-overlay,
    }:
    let
      system = "x86_64-linux";
      inherit (nixpkgs) lib;
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
        # The CUDA toolkit is unfree. Allowed here, by license, for this flake only; no global
        # setting is needed on any machine.
        config.allowUnfreePredicate =
          pkg:
          lib.all (l: (l.free or false) || (l.shortName or "") == "CUDA EULA") (
            lib.toList (pkg.meta.license or [ ])
          );
      };
      kernels = import ./nix/kernels.nix {
        inherit pkgs;
        root = ./.;
      };
      # The program the server runs on the modulator, and the assembler for its CPU.
      eqam = import ./nix/eqam.nix {
        inherit pkgs;
        root = ./.;
      };
      # Verus and the driver of the `proofs` workspace's `verus` variant (nix/rust.nix).
      proofs = import ./nix/verus.nix {
        inherit pkgs;
        root = ./.;
      };
      # The browser tuner's WebAssembly core (nix/wasm.nix), a repository of its own so that
      # the server's package can carry the player (TB_PLAYER_DIR) without a cycle.
      repoWasm = breakbulk.lib.mkRepository {
        inherit pkgs;
        root = self;
        modules = [ ./nix/wasm.nix ];
      };
      # The player's files as the server serves them (crates/tb-player/web and the module).
      player = pkgs.runCommand "totalblonder-player" { } ''
        mkdir -p $out
        cp ${./crates/tb-player/web}/* $out/
        cp ${repoWasm.workspaces.default.target.wasm32-unknown-unknown.packages.tb-player}/lib/tb_player.wasm $out/
      '';
      # The web UI's files as the control API serves them under /ui/ (crates/totalblonder/ui:
      # plain HTML, CSS and JavaScript modules, nothing to build; SPEC §13.8).
      ui = pkgs.runCommand "totalblonder-ui" { } ''
        mkdir -p $out
        cp ${./crates/totalblonder/ui}/* $out/
      '';
      repo = breakbulk.lib.mkRepository {
        inherit pkgs;
        root = self;
        modules = [
          ./nix/rust.nix
          { checks = kernels.checks; }
        ];
        specialArgs = { inherit kernels proofs eqam player ui; };
      };
      ws = repo.workspaces.default;
      gate = import ./nix/gate.nix {
        inherit pkgs lib;
        inherit (kernels) cuda nvflags;
        root = ./.;
        tb-m2venc = ws.packages.tb-m2venc;
        tb-pipe = ws.packages.tb-pipe;
        tb-m2v-verify = ws.packages.tb-m2v-verify;
        tb-m2v-decode = ws.packages.tb-m2v-decode;
      };
      verify = import ./nix/verify.nix {
        inherit pkgs lib;
        root = ./.;
        tb-m2venc = ws.packages.tb-m2venc;
        tb-m2v-verify = ws.packages.tb-m2v-verify;
      };
      tsverify = import ./nix/ts-verify.nix {
        inherit pkgs lib;
        root = ./.;
        tb-ts-verify = ws.packages.tb-ts-verify;
      };
      triple = pkgs.stdenv.hostPlatform.rust.rustcTarget;
      script = name: text: {
        type = "app";
        program = lib.getExe (pkgs.writeShellScriptBin name text);
        meta.description = name;
      };
    in
    {
      # Every sandbox-safe check: each product, each test binary's run (nextest), doctests,
      # clippy with warnings denied, rustfmt, and the kernel builds.
      checks.${system} = repo.flake.checks // gate.checks // verify.checks // tsverify.checks // {
        # the virtual tuner's WebAssembly core builds (nix/wasm.nix)
        inherit player;
        # the web UI's modules parse (node --check), with the files the control API serves
        ui-syntax = pkgs.runCommand "ui-syntax" { nativeBuildInputs = [ pkgs.nodejs ]; } ''
          for f in ${ui}/*.js; do
            node --input-type=module --check < "$f"
          done
          touch $out
        '';
        # what the line-up editor sends passes its tests (crates/totalblonder/ui-tests,
        # node --test)
        ui-js =
          let
            src = lib.fileset.toSource {
              root = ./crates/totalblonder;
              fileset = lib.fileset.unions [
                ./crates/totalblonder/ui
                ./crates/totalblonder/ui-tests
              ];
            };
          in
          pkgs.runCommand "ui-js" { nativeBuildInputs = [ pkgs.nodejs ]; } ''
            node --test ${src}/ui-tests/*.test.mjs
            touch $out
          '';
        # the player's modules parse, and its audio ring and clock arithmetic pass their tests
        # (crates/tb-player/web-tests, node --test)
        player-js =
          let
            src = lib.fileset.toSource {
              root = ./crates/tb-player;
              fileset = lib.fileset.unions [
                ./crates/tb-player/web
                ./crates/tb-player/web-tests
              ];
            };
          in
          pkgs.runCommand "player-js" { nativeBuildInputs = [ pkgs.nodejs ]; } ''
            for f in ${src}/web/*.js; do
              node --input-type=module --check < "$f"
            done
            node --test ${src}/web-tests/*.test.mjs
            touch $out
          '';
        # docs/SPEC.md §13.4 carries the table of what a reload does with each key, as the
        # server classifies them (`reload::keys::KEYS`).
        reload-classes =
          let
            spec = "${
              lib.fileset.toSource {
                root = ./.;
                fileset = ./docs/SPEC.md;
              }
            }/docs/SPEC.md";
          in
          pkgs.runCommand "reload-classes" { } ''
            ${ws.packages.totalblonder}/bin/totalblonder --reload-classes-md > generated.md
            sed -n '/^<!-- generated: totalblonder --reload-classes-md -->$/,/^<!-- end generated -->$/p' ${spec} \
              | sed '1d;$d' > committed.md
            cmp generated.md committed.md
            touch $out
          '';
        # The NixOS module evaluates to a unit with the expected command line; the credential
        # is wired into [modulator], AMD cards get their nodes and groups, the inputs' ports open.
        module-eval =
          let
            eval =
              tb:
              (lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    boot.isContainer = true;
                    system.stateVersion = "26.05";
                    services.totalblonder = { enable = true; } // tb;
                  }
                ];
              }).config;
            plain = eval { settings.tuning.gpu.kind = "ref"; };
            device = {
              enabled = true;
              url = "http://192.0.2.1";
            };
            devicePlan = {
              level_dbmv = 40;
              rf_module = map (ch: { first_rf_channel = ch; }) [ 2 10 6 140 ];
            };
            # The same host file given as a file: credentials and the GPU's nodes follow from
            # it as from `settings`; the firewall from inputPorts.
            fileCfg = (pkgs.formats.toml { }).generate "tb-test.toml" {
              tuning.gpu.kind = "hip";
              modulator = device;
              input_secrets.a = "k";
            };
            fromFile = eval {
              configFile = fileCfg;
              lineup.settings = {
                modulator_plan = devicePlan;
                input.rtmp = [ { id = "a"; } ];
              };
              inputPorts.rtmp = 1936;
              deviceCredentialsFile = "/run/secrets/eqam";
              openFirewall = true;
            };
            # "api" (the default): the lineup is a seed, the file is the server's
            seeded = eval {
              settings.tuning.gpu.kind = "ref";
              lineup.settings.statmux.enabled = true;
              lineup.fileDirs = [ "/srv/tb" ];
            };
            # "nix": the lineup joined into the one file
            nixOwned = eval {
              settings.tuning.gpu.kind = "ref";
              lineup.owner = "nix";
              lineup.settings.statmux.enabled = true;
            };
            # a lineup key in the host file
            misplaced = eval {
              settings = {
                tuning.gpu.kind = "ref";
                statmux.enabled = true;
              };
            };
            failing = c: lib.any (a: !a.assertion) c.assertions;
            creds = eval {
              deviceCredentialsFile = "/run/secrets/eqam";
              settings = {
                tuning.gpu.kind = "ref";
                modulator = device;
              };
              lineup.settings.modulator_plan = devicePlan;
            };
            own = eval {
              deviceCredentialsFile = "/run/secrets/eqam";
              settings = {
                tuning.gpu.kind = "ref";
                modulator = device // { credentials_file = "/etc/eqam"; };
              };
              lineup.settings.modulator_plan = devicePlan;
            };
            amd = eval { settings.tuning.gpu.kind = "hip"; };
            # the token in a file of the host file's own
            ownToken = eval {
              settings = {
                tuning.gpu.kind = "ref";
                control.token_file = "/etc/tb-token";
              };
            };
            tel = eval {
              settings.tuning.gpu.kind = "ref";
              telemetry.logs = "https://192.0.2.2/insert/opentelemetry/v1/logs";
            };
            telOwn = eval {
              settings.tuning.gpu.kind = "ref";
              telemetry.logs = "https://192.0.2.2/insert/opentelemetry/v1/logs";
              settings.telemetry.logs_url = "http://127.0.0.1:4318/v1/logs";
            };
            open = eval {
              openFirewall = true;
              inputPorts.udp = [ 5004 ];
              settings = {
                tuning.gpu.kind = "ref";
                input_secrets.a = "k";
              };
              lineup.settings.input = {
                rtmp = [ { id = "a"; } ];
                udp = [ { id = "b"; bind = "[::]:5004"; } ];
                srt = [ { id = "d"; } ];
              };
            };
            # the control API's one listener: its port opened, the default's or the file's
            moved = eval {
              openFirewall = true;
              settings = {
                tuning.gpu.kind = "ref";
                control.bind = "0.0.0.0:8093";
              };
            };
            # no card: no decoder worker mounts a /proc, so the unit keeps the options that
            # mount over parts of /proc
            noGpu = eval {
              gpu = false;
              settings.tuning.gpu.kind = "ref";
            };
            svc = c: c.systemd.services.totalblonder.serviceConfig;
            conf = c: c.environment.etc."totalblonder/config.toml".source;
            noControl = eval {
              settings = {
                tuning.gpu.kind = "ref";
                control.enabled = false;
              };
            };
            check = cond: msg: lib.optionalString (!cond) "echo FAIL: ${msg}; exit 1";
          in
          pkgs.runCommand "module-eval" { } ''
            echo ${lib.escapeShellArg (svc plain).ExecStart} | grep -q -- '--config /etc/totalblonder/config.toml$'
            echo ${lib.escapeShellArg "${conf plain}"} | grep -q -- '^/nix/store/.*totalblonder.toml$'
            ${check (plain.systemd.services.totalblonder.reloadTriggers == [ (conf plain) ]) "a new configuration reloads"}
            echo ${lib.escapeShellArg (svc plain).ExecReload} | grep -q -- '--config /etc/totalblonder/config.toml --reload$'
            echo ${lib.escapeShellArg (svc noControl).ExecReload} | grep -q -- '--config /etc/totalblonder/config.toml --reload$'
            grep -q 'token_file = "/var/lib/totalblonder/api-token"' ${conf plain}
            grep -q 'token_file = "/etc/tb-token"' ${conf ownToken}
            grep -q 'credentials_file = "/run/credentials/totalblonder.service/eqam"' ${conf creds}
            grep -q 'credentials_file = "/etc/eqam"' ${conf own}
            ! grep -q credentials_file ${conf plain}
            grep -q 'logs_url = "https://192.0.2.2/insert/opentelemetry/v1/logs"' ${conf tel}
            grep -q 'enabled = true' ${conf tel}
            grep -q '"service.version" = ' ${conf tel}
            grep -q 'logs_url = "http://127.0.0.1:4318/v1/logs"' ${conf telOwn}
            ! grep -q '^logs_url' ${conf plain}
            ${check (lib.elem "/dev/kfd rw" (svc amd).DeviceAllow) "AMD: /dev/kfd"}
            ${check (lib.elem "render" (svc amd).SupplementaryGroups) "AMD: render group"}
            ${check (lib.elem "/dev/nvidia0 rw" (svc plain).DeviceAllow) "NVIDIA nodes by default"}
            ${check (lib.elem "/dev/kfd rw" (svc plain).DeviceAllow) "and AMD's: the server finds the card"}
            ${check (!lib.elem "/dev/nvidia0 rw" (svc amd).DeviceAllow) "kind hip: AMD's alone"}
            ${check (lib.elem 1935 open.networking.firewall.allowedTCPPorts) "RTMP port"}
            ${check (lib.elem 5004 open.networking.firewall.allowedUDPPorts) "TS/UDP port"}
            ${check (lib.elem 9000 open.networking.firewall.allowedUDPPorts) "SRT port"}
            ${check (!lib.elem 1935 plain.networking.firewall.allowedTCPPorts) "closed by default"}
            ${check (lib.elem 8090 open.networking.firewall.allowedTCPPorts) "the control API's default port"}
            ${check (lib.elem 8093 moved.networking.firewall.allowedTCPPorts) "the control API's port, from bind"}
            ${check (!lib.elem 8090 moved.networking.firewall.allowedTCPPorts) "not the default's when bind moves it"}
            ${check (!lib.elem 8090 plain.networking.firewall.allowedTCPPorts) "the control API closed without openFirewall"}
            grep -q 'credentials_file = "/run/credentials/totalblonder.service/eqam"' ${conf fromFile}
            ${check (lib.elem "/dev/kfd rw" (svc fromFile).DeviceAllow) "configFile: AMD nodes"}
            ${check (lib.elem 1936 fromFile.networking.firewall.allowedTCPPorts) "configFile: RTMP port"}
            ${check ((svc plain).TasksMax == 16384) "TasksMax: the bound of the largest plant"}
            ${check (!(svc plain).ProtectKernelTunables && !(svc plain).ProtectKernelLogs && !(svc plain).ProtectHostname) "a card: nothing mounted over /proc, a decoder worker mounts its own"}
            ${check (lib.elem "~syslog" (svc plain).SystemCallFilter) "a card: the syslog system call still shut"}
            ${check ((svc noGpu).ProtectKernelTunables && (svc noGpu).ProtectKernelLogs && (svc noGpu).ProtectHostname) "no card: the /proc options kept"}
            grep -q 'rtmp = "0.0.0.0:1935"' ${conf open}
            grep -q 'udp_ports = \[5004\]' ${conf open}
            grep -q 'udp_ports = \[5000, 5001, 5002, 5003, 5004, 5005, 5006, 5007, 5008, 5009\]' ${conf plain}
            grep -q 'file = "/var/lib/totalblonder/lineup.toml"' ${conf seeded}
            grep -q 'seed = "/nix/store/' ${conf seeded}
            grep -q 'file_dirs = \["/srv/tb"\]' ${conf seeded}
            ! grep -q '^\[statmux\]' ${conf seeded}
            grep -q '^enabled = true' ${seeded.environment.etc."totalblonder/lineup-seed.toml".source}
            ! grep -q '^seed' ${conf plain}
            grep -q '^\[statmux\]' ${conf nixOwned}
            ! grep -q '^\[lineup\]' ${conf nixOwned}
            ${check (failing misplaced) "a lineup key in settings is refused"}
            ${check (!failing seeded && !failing open) "no assertion fails"}
            echo ${lib.escapeShellArg plain.systemd.services.totalblonder.environment.TB_AVWORKER} | grep -q tb-avworker
            echo ${lib.escapeShellArg plain.systemd.services.totalblonder.environment.TB_ENCWORKER} | grep -q tb-encworker
            touch $out
          '';
      };

      # services.totalblonder (nix/module.nix).
      nixosModules.default = import ./nix/module.nix {
        packages = self.packages;
        rev = self.shortRev or self.dirtyShortRev or "unknown";
      };

      packages.${system} = repo.flake.packages // {
        default = ws.packages.totalblonder;
        # the virtual tuner's page, scripts and WebAssembly (served at /player/, SPEC §13.6)
        inherit player;
        # the web UI's files (served by the control API at /ui/, SPEC §13.8)
        inherit ui;
        # pokeword.bflt, the program of the modulator's program-table patch (nix/eqam.nix)
        pokeword = eqam.pokeword;
        kernels-device = kernels.deviceImage;
        # The same kernels as an sm_89 cubin: the listing of tools/gate/ncu_lines.py
        kernels-device-cubin = kernels.deviceCubin;
        kernels-device-hip = kernels.deviceImageHip;
        kernels-ref = kernels.refLib;
        abi-header = kernels.abiHeader;
        gate-tools = gate.tools;
        # The verifier of the workspace's proofs, as the `verus` variant runs it (nix/verus.nix)
        verus = proofs.verus;
        gpucomp = gate.gpucomp;
        # Nsight Systems and Compute of the pinned toolkit (tools/gate/nsys_*.sh, tools/gate/ncu_profile.sh)
        nsys = kernels.cuda.nsight_systems;
        ncu = kernels.cuda.nsight_compute;
        # The disassembler, for the line table of the device image (tools/gate/ncu_lines.py)
        nvdisasm = kernels.cuda.cuda_nvdisasm;
      };

      apps.${system} = repo.flake.apps // gate.apps // verify.apps // {
        # GPU tests: run on the machine with the card (nixark). They are test apps of
        # breakbulk under their long names; these are the short ones.
        gpu-plumbing = script "gpu-plumbing" ''
          exec ${repo.apps."default/${triple}/tb-device-gpu/test/plumbing".program} --include-ignored --nocapture "$@"
        '';
        # The protocol-cost bench of the CUDA adapter (release build), on the card.
        gpu-bench = script "gpu-bench" ''
          exec ${
            ws.target.${triple}.variants.default.benches.tb-device-gpu."bench/protocol"
          }/bin/protocol "$@"
        '';
        # Regenerate the committed copy of the kernel ABI header.
        abi-header = script "abi-header" ''
          set -euo pipefail
          install -m 644 ${kernels.abiHeader} crates/tb-kernel-abi/kernels/tb_kernel_abi.h
          echo "wrote crates/tb-kernel-abi/kernels/tb_kernel_abi.h"
        '';
      };

      devShells.${system}.default = ws.devShell.overrideAttrs (old: {
        nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [
          pkgs.cargo-nextest
          pkgs.rust-cbindgen
        ];
      });
    };
}
