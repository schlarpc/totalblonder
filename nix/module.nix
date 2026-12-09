# services.totalblonder: the server as a hardened systemd unit (SPEC §17, M6).
#
# The decoder worker (tb-avworker) and the H.264 encoder worker (tb-encworker) confine
# themselves further inside their own namespaces, so the unit must leave user, mount, PID,
# network, IPC and UTS namespaces available to them (RestrictNamespaces stays off); everything
# else is shut.
{
  packages,
  # The flake's revision, reported as service.version.
  rev ? "unknown",
}:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.totalblonder;
  toml = pkgs.formats.toml { };
  system = pkgs.stdenv.hostPlatform.system;
  # Where systemd puts the credential `eqam` (LoadCredential below).
  credentialPath = "/run/credentials/totalblonder.service/eqam";
  # [telemetry] from the module's options, under what `settings` says (settings win).
  telemetry = {
    telemetry =
      lib.filterAttrs (_: v: v != null) {
        logs_url = cfg.telemetry.logs;
        metrics_url = cfg.telemetry.metrics;
        instance_name = config.networking.hostName;
      }
      // lib.optionalAttrs (cfg.telemetry.logs != null || cfg.telemetry.metrics != null) {
        enabled = true;
      }
      // {
        resource."service.version" = cfg.telemetry.version;
      };
  };
  # The lineup's top-level tables (docs/SPEC.md §13.5.1): in the lineup file, never in the
  # host file the module writes.
  lineupTables = [
    "carrier"
    "defaults"
    "input"
    "guide"
    "statmux"
    "overload"
    "rating_system"
    "modulator_plan"
  ];
  isLineup = k: lib.elem k lineupTables;
  # The host file as written: `settings`, or `configFile` read at evaluation. Everything below
  # (credentials, telemetry, the GPU's nodes) is derived from it the same way, whichever of
  # the two gives it. Nothing is derived from the lineup: in "api" mode it is the server's.
  written =
    if cfg.configFile != null then builtins.fromTOML (builtins.readFile cfg.configFile) else cfg.settings;
  lineupKeysInHost = lib.filter isLineup (lib.attrNames written);
  # The lineup the module has: `lineup.seed` read at evaluation, or `lineup.settings`.
  lineupWritten =
    if cfg.lineup.seed != null then builtins.fromTOML (builtins.readFile cfg.lineup.seed) else cfg.lineup.settings;
  # The seed file: `lineup.seed` as it is (comments and all), or `lineup.settings` generated;
  # none when neither gives a lineup.
  seedFile =
    if cfg.lineup.seed != null then
      cfg.lineup.seed
    else if cfg.lineup.settings != { } then
      toml.generate "totalblonder-lineup-seed.toml" cfg.lineup.settings
    else
      null;
  apiMode = cfg.lineup.owner == "api";
  # Where the server keeps the lineup in "api" mode: its state directory.
  lineupPath = "/var/lib/totalblonder/lineup.toml";
  # The control API's token (docs/SPEC.md §13.1): made by the server at its first start, in
  # the state directory (the unit has no home directory, so the server's default, under
  # $HOME/.config, is not one). `sudo cat` it to sign in.
  tokenPath = "/var/lib/totalblonder/api-token";
  # modulator.credentials_file filled in when the credential is given through
  # deviceCredentialsFile and the [modulator] table does not name one.
  withCredentials =
    if
      cfg.deviceCredentialsFile != null
      && written ? modulator
      && !(written.modulator ? credentials_file)
    then
      lib.recursiveUpdate written { modulator.credentials_file = credentialPath; }
    else
      written;
  # [listen]: the RTMP and SRT listeners and the UDP inputs' ports, which the firewall opens
  # and the server holds every input to (docs/SPEC.md §13.5.1); [lineup]: where the lineup is
  # ("api"), or the lineup joined into the one file ("nix").
  hostExtra = {
    listen = {
      rtmp = "0.0.0.0:${toString cfg.inputPorts.rtmp}";
      srt = "0.0.0.0:${toString cfg.inputPorts.srt}";
      udp_ports = cfg.inputPorts.udp;
    };
  }
  // lib.optionalAttrs apiMode {
    lineup = {
      file = lineupPath;
      file_dirs = cfg.lineup.fileDirs;
    }
    // lib.optionalAttrs (seedFile != null) { seed = "${seedFile}"; };
  };
  # (under what the host file says: a `control.token_file` of its own wins)
  tokenDefault = {
    control.token_file = tokenPath;
  };
  settings =
    lib.recursiveUpdate (lib.recursiveUpdate (lib.recursiveUpdate tokenDefault telemetry) withCredentials) hostExtra
    // lib.optionalAttrs (!apiMode) lineupWritten;
  # The file the unit runs, checked at build time: `totalblonder --check` refuses whatever the
  # server would refuse about its values, and depends on nothing but the file (in "api" mode
  # with the seed: the lineup file is not in the sandbox, and --check reads the seed then).
  configFile =
    let
      raw = toml.generate "totalblonder-unchecked.toml" settings;
    in
    pkgs.runCommand "totalblonder.toml" { } ''
      ${lib.getExe' cfg.package "totalblonder"} --config ${raw} --check
      cp ${raw} $out
    '';
  # Where the unit reads it: a stable path (environment.etc), so that the unit's own text does
  # not change with the configuration.
  configPath = "/etc/totalblonder/config.toml";
  # TasksMax: a bound, not a derivation (the lineup is not known at evaluation in "api" mode):
  # what the largest plant the modulator takes needs by the server's own count
  # (`check::tasks_needed`: 16 carriers of 6 programs, each with a live and a standby input
  # decoded on the GPU, every program H.264, 8 interfaces: 15,452). The server compares a
  # plan's need with the unit's limit at start and at every reload, and refuses one that
  # does not fit.
  # (the HTTP server's runtime: 18 threads at most, whatever the listeners and viewers)
  tasksDefault = 16384;
  # The GPU's device nodes: NVIDIA's (CUDA, NVDEC), or AMD's (HIP through /dev/kfd, VA-API and
  # HIP through the DRM render nodes).
  # (unset, with the server's kind "auto": both, and the server uses the card it finds; nodes
  # a host does not have are not there to open. Until 2026-12-08 NVIDIA's alone, and an AMD
  # host had to say so twice, here and in tuning.gpu.kind.)
  kind = settings.tuning.gpu.kind or "auto";
  vendors =
    if cfg.gpuVendor != null then
      [ cfg.gpuVendor ]
    else if kind == "hip" then
      [ "amd" ]
    else if kind == "cuda" then
      [ "nvidia" ]
    else
      [
        "nvidia"
        "amd"
      ];
  gpuDevices = lib.concatMap (
    v:
    {
      nvidia = [
        "/dev/nvidiactl rw"
        "/dev/nvidia0 rw"
        "/dev/nvidia-uvm rw"
        "/dev/nvidia-uvm-tools rw"
        "/dev/nvidia-modeset rw"
      ];
      amd = [
        "/dev/kfd rw"
        "char-drm rw"
      ];
    }
    .${v}
  ) vendors;
  # The control API's one listener (docs/SPEC.md §13.1): the port of `[control] bind`, the
  # server's default when the host file names none; none while `[control] enabled = false`.
  control = written.control or { };
  controlPorts = lib.optional (control.enabled or true) (
    lib.toInt (lib.last (lib.splitString ":" (control.bind or "0.0.0.0:8090")))
  );
in
{
  options.services.totalblonder = {
    enable = lib.mkEnableOption "the totalblonder MPTS server";
    package = lib.mkOption {
      type = lib.types.package;
      default = packages.${pkgs.stdenv.hostPlatform.system}.totalblonder;
      description = "The server package.";
    };
    settings = lib.mkOption {
      type = toml.type;
      default = { };
      description = ''
        The host file, as the TOML file takes it (crates/totalblonder/totalblonder.example.toml
        lists every key; docs/SPEC.md §13.5.1 says which are the host's): what the machine is
        and how it is reached. The lineup's tables (`carrier`, `defaults`, `input`, `guide`,
        `statmux`, `overload`, `rating_system`, `modulator_plan`) are not set here but in
        `lineup`. Checked at build time (`totalblonder --check`), with the seed. Ignored when
        `configFile` is set.
      '';
    };
    lineup = {
      owner = lib.mkOption {
        type = lib.types.enum [
          "api"
          "nix"
        ];
        default = "api";
        description = ''
          Who owns the lineup (docs/SPEC.md §13.5.4).

          `"api"`: the server keeps it in its state directory
          (`/var/lib/totalblonder/lineup.toml`) and the control API changes it. `seed` or
          `settings` is only the lineup a new install starts from: `nixos-rebuild switch`
          never touches the lineup file, and a seed that differs from the lineup in use is
          said in the reload's report, which the switch prints. To take a new seed, PUT it to
          the API (`curl -X PUT -H 'Content-Type: application/toml' --data-binary
          @/etc/totalblonder/lineup-seed.toml http://127.0.0.1:8090/api/lineup`). To get the
          API's changes into the flake: `totalblonder --config /etc/totalblonder/config.toml
          --lineup > lineup.toml`, then point `seed` at it.

          `"nix"`: the lineup is joined into the one file in /etc, as `settings` is; the
          control API reads it and refuses every change.
        '';
      };
      seed = lib.mkOption {
        type = lib.types.nullOr lib.types.path;
        default = null;
        example = lib.literalExpression "./totalblonder-lineup.toml";
        description = ''
          The lineup as a TOML file (what `--lineup` and `GET /api/lineup.toml` print),
          used as it is, comments and all. Takes the place of `settings`.
        '';
      };
      settings = lib.mkOption {
        type = toml.type;
        default = { };
        description = "The lineup as an attribute set, when `seed` is not given.";
      };
      fileDirs = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        example = [ "/srv/totalblonder" ];
        description = ''
          `[lineup] file_dirs`: the only directories a path of the lineup may name (a file
          input and its subtitle files, the schedule file, a carrier's file destination). Whoever
          reaches the control API can change the lineup; this bounds what it can make the
          server read or write. With none, the lineup names no path.
        '';
      };
    };
    inputPorts = {
      rtmp = lib.mkOption {
        type = lib.types.port;
        default = 1935;
        description = ''
          The TCP port of the server's one RTMP listener (`[listen] rtmp`), which serves every
          `[[input.rtmp]]`, told apart by application and stream key. Opened in the firewall
          with `openFirewall`.
        '';
      };
      srt = lib.mkOption {
        type = lib.types.port;
        default = 9000;
        description = ''
          The UDP port of the server's one SRT listener (`[listen] srt`), which serves every
          `[[input.srt]]`, told apart by stream id (the input's id).
        '';
      };
      udp = lib.mkOption {
        type = lib.types.listOf lib.types.port;
        default = lib.range 5000 5009;
        defaultText = lib.literalExpression "lib.range 5000 5009";
        example = lib.literalExpression "lib.range 5000 5099";
        description = ''
          The UDP ports `[[input.udp]]` may listen on, one input each (`[listen] udp_ports`):
          the server refuses any other, so an input added through the control API cannot
          listen where the firewall is shut, and the web UI gives a new UDP input the first
          one free. Ten by default; `[ ]` allows no UDP input.
        '';
      };
    };
    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = ''
        A host file to use instead of `settings`. It is read when the system is evaluated,
        and then treated exactly as `settings` would be: the credential, telemetry and GPU
        derivations, and the build-time check.
      '';
    };
    deviceCredentialsFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        A file with the modulator's Administrator user name and password on two lines, and the
        read-only (Guest) account's on lines 3 and 4: the supervisor polls as the Guest and
        logs in as the Administrator only to write. It is passed to the unit as the systemd
        credential `eqam`. `modulator.credentials_file` points at it unless the [modulator]
        table names another file. The Administrator's lines are also the telnet and FTP login
        of the program-table patch (`modulator.program_table.patch`, on by default).
      '';
    };
    gpu = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Give the unit the GPU's device nodes (see `gpuVendor`).";
    };
    gpuVendor = lib.mkOption {
      type = lib.types.nullOr (
        lib.types.enum [
          "nvidia"
          "amd"
        ]
      );
      default = null;
      description = ''
        Whose device nodes the unit gets: NVIDIA's (`/dev/nvidia*`) or AMD's (`/dev/kfd` and
        the DRM nodes, with the `render` and `video` groups). `null`: by
        `settings.tuning.gpu.kind`, AMD's for "hip", NVIDIA's for "cuda", and both for
        "auto" (the default), where the server uses the card it finds.
      '';
    };
    workerPackage = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = packages.${system}.tb-avworker or null;
      description = "The sandboxed decoder worker (`tb-avworker`); `null` for none (no live inputs).";
    };
    encoderWorkerPackage = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = packages.${system}.tb-encworker or null;
      description = ''
        The sandboxed H.264 encoder worker (`tb-encworker`, libx264, GPL-2.0-or-later); `null`
        for none (no program with `codec = "h264"`).
      '';
    };
    tasksMax = lib.mkOption {
      type = lib.types.nullOr lib.types.ints.positive;
      default = null;
      description = ''
        `TasksMax=` of the unit: the most threads and processes of the server and its decoder
        workers together. The server's own threads (docs/SERVER.md §4) are four, one per
        carrier, one per interface and two per live input (its socket and its decoder), plus
        those of the GPU driver and of telemetry; a decoder worker has at most 8 tasks (64
        when it decodes on the GPU), by its own limit; an H.264 encoder worker 16. systemd's
        default is 15 % of the kernel's limit of process ids, which bounds nothing. `null`
        (the default): 16384, what the largest plant the modulator takes needs. The server
        counts what a plan needs and refuses, at start and at a reload, one that needs more
        than the unit allows (`--check --env` says both numbers).
      '';
    };
    memoryMax = lib.mkOption {
      type = lib.types.str;
      default = "75%";
      description = ''
        `MemoryMax=` of the unit (the server, its decoder workers and their shared memory):
        an absolute size, or a share of the machine's memory. Past it the kernel kills inside
        the unit, a decoder worker first (workers mark themselves as the preferred victim),
        instead of the whole machine running out. Each software worker is also held to 4 GiB
        of address space and 1 GiB of frame memory by the server. The default is a share of
        the machine, not a multiple of the server's size, because the documentation has no
        measured size of the server: read `process_resident_bytes` on the host
        (docs/SERVER.md, the metrics queries) and set a size with headroom above it.
      '';
    };
    telemetry = {
      logs = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "https://monitoring.example:9428/insert/opentelemetry/v1/logs";
        description = ''
          The OTLP/HTTP logs URL, whole (`[telemetry] logs_url`; telemetry is then enabled):
          log lines and wide events, among
          them one per carrier, service, input and the process every 10 s. VictoriaLogs takes
          them at `/insert/opentelemetry/v1/logs`, a collector at `/v1/logs`. `null`: not
          exported (wide events then go to the journal).
        '';
      };
      metrics = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "https://monitoring.example:9428/opentelemetry/v1/metrics";
        description = ''
          The OTLP/HTTP metrics URL, whole (`[telemetry] metrics_url`; telemetry is then
          enabled): every series of
          `/api/metrics`. VictoriaMetrics takes them at `/opentelemetry/v1/metrics`, a collector
          at `/v1/metrics`. `null`: not exported.
        '';
      };
      version = lib.mkOption {
        type = lib.types.str;
        default = rev;
        description = "The `service.version` resource attribute: by default the flake's revision.";
      };
    };
    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Open the firewall for `inputPorts` (TCP for RTMP, UDP for SRT and UDP; HLS pulls and
        needs none), and the control API's TCP port (the port of the host file's
        `control.bind`, 8090 by default), which serves the web UI, the guide and viewing.
      '';
    };
    firewallInterfaces = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      example = [ "lan" ];
      description = ''
        With `openFirewall`: the interfaces the ports are opened on. `null` opens them on
        every interface, and that includes the ones that face the modulator: an `input.udp`
        takes datagrams from any sender, so a machine on those networks could then be an input.
        Name the interfaces the encoders are on.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = lineupKeysInHost == [ ];
        message = "services.totalblonder: ${lib.concatStringsSep ", " lineupKeysInHost} belong in the lineup (services.totalblonder.lineup.seed or lineup.settings), not in the host file (docs/SPEC.md §13.5.1)";
      }
      {
        assertion = cfg.lineup.seed == null || cfg.lineup.settings == { };
        message = "services.totalblonder.lineup: give seed or settings, not both";
      }
      {
        assertion = lib.all (k: isLineup k) (lib.attrNames lineupWritten);
        message = "services.totalblonder.lineup: only the lineup's tables (${lib.concatStringsSep ", " lineupTables})";
      }
    ];
    networking.firewall = lib.mkIf cfg.openFirewall (
      let
        ports = {
          allowedTCPPorts = [ cfg.inputPorts.rtmp ] ++ controlPorts;
          allowedUDPPorts = [ cfg.inputPorts.srt ] ++ cfg.inputPorts.udp;
        };
      in
      if cfg.firewallInterfaces == null then
        ports
      else
        { interfaces = lib.genAttrs cfg.firewallInterfaces (_: ports); }
    );
    # The checked file at a stable path: the unit names the path, and only the link changes
    # when the configuration does.
    environment.etc."totalblonder/config.toml".source = configFile;
    # The seed at a path to name in a PUT (the host file names its store path).
    environment.etc."totalblonder/lineup-seed.toml" = lib.mkIf (apiMode && seedFile != null) {
      source = seedFile;
    };
    systemd.services.totalblonder = {
      description = "totalblonder MPTS server";
      # A new configuration, and nothing else of the unit, reloads the server (SIGHUP's
      # transaction, docs/SPEC.md §13.4) instead of restarting it.
      reloadTriggers = [ configFile ];
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      serviceConfig = {
        # The configuration at a path that stays the same (below), so a change of it alone is
        # a reload (reloadTriggers), not a restart.
        ExecStart = "${lib.getExe' cfg.package "totalblonder"} --config ${configPath}";
        # A reload asks the server and waits for its report: one the server refuses (a key
        # that needs a restart) or finds invalid fails the reload, so `nixos-rebuild switch`
        # says so, and the server goes on with the plan it had (docs/GUIDE.md, "Reloading
        # the configuration"). `--reload` finds the server by the file's path (its reload
        # socket), not by `[control]` in the file: it is the same command when the control
        # API moves or is off, so such a change is a reload too, not a new unit.
        ExecReload = "${lib.getExe' cfg.package "totalblonder"} --config ${configPath} --reload";
        Restart = "always";
        RestartSec = 1;
        # A stop's SIGTERM goes to the server alone, which ends its workers in order (each
        # encoder codes what it holds and closes its stream, each carrier ends with its
        # streams); whatever is left once it has exited is killed. With the default
        # (control-group) every worker had the signal at the server's moment and died of it
        # (the workers now ignore it as well, tb-sandbox).
        KillMode = "mixed";
        DynamicUser = true;
        StateDirectory = "totalblonder";
        LoadCredential = lib.optional (cfg.deviceCredentialsFile != null) "eqam:${cfg.deviceCredentialsFile}";
        # The CUDA adapter pins its host arena. (The decoder workers do not inherit this: the
        # sandbox sets their RLIMIT_MEMLOCK to 0.)
        LimitMEMLOCK = "infinity";
        # The sender, the muxes, the video hub and audio ask for SCHED_FIFO (priorities 20
        # to 40), so the decoders cannot make them wake late.
        LimitRTPRIO = 50;
        # The unit as a whole: threads and memory of the server and its workers. Inside it
        # each worker has its own limits (tasks, address space, scheduling below the server),
        # set by the sandbox; there is no cgroup per worker.
        TasksMax = if cfg.tasksMax != null then cfg.tasksMax else tasksDefault;
        MemoryMax = cfg.memoryMax;
        # Hardening.
        NoNewPrivileges = true;
        CapabilityBoundingSet = "";
        AmbientCapabilities = "";
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        # A decoder worker that decodes on the card mounts a /proc of its own PID namespace
        # (CUDA names its threads through /proc/self/task). The kernel refuses that mount in a
        # user namespace when the /proc it can see has anything mounted over part of it
        # ("VFS: Mount too revealing"), and these three options each mount over part of /proc
        # (/proc/sys and the like, /proc/kmsg, /proc/sys/kernel/hostname). With them every
        # worker ended before its Hello (nixark, 2026-12-04 to 12-06). The unit holds no
        # capability, so it can write no sysctl, read no /proc/kmsg and set no hostname
        # either way; the kernel log's syslog(2) stays shut by the filter below.
        ProtectKernelTunables = !cfg.gpu;
        ProtectKernelModules = true;
        ProtectKernelLogs = !cfg.gpu;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = !cfg.gpu;
        ProtectProc = "invisible";
        SystemCallFilter = lib.optionals cfg.gpu [ "~syslog" ];
        LockPersonality = true;
        RestrictSUIDSGID = true;
        RemoveIPC = true;
        SystemCallArchitectures = "native";
        RestrictAddressFamilies = [
          "AF_INET"
          "AF_INET6"
          "AF_UNIX"
          "AF_NETLINK"
        ];
        UMask = "0077";
        PrivateDevices = !cfg.gpu;
        DeviceAllow = lib.optionals cfg.gpu gpuDevices;
        # AMD's nodes belong to these groups (NVIDIA's are world-accessible)
        SupplementaryGroups = lib.optionals (cfg.gpu && lib.elem "amd" vendors) [
          "render"
          "video"
        ];
      };
      environment =
        # NVIDIA: the kernel image is PTX, which the driver compiles for the card when it is
        # loaded (about 2 s) and keeps in this cache; without a place to keep it (the unit has
        # no home directory) every start would compile again, before the carriers begin.
        lib.optionalAttrs (cfg.gpu && lib.elem "nvidia" vendors) {
          CUDA_CACHE_PATH = "%S/totalblonder/cuda-cache";
        }
        // lib.optionalAttrs (cfg.workerPackage != null) {
          TB_AVWORKER = lib.getExe' cfg.workerPackage "tb-avworker";
        }
        // lib.optionalAttrs (cfg.encoderWorkerPackage != null) {
          TB_ENCWORKER = lib.getExe' cfg.encoderWorkerPackage "tb-encworker";
        };
    };
  };
}
