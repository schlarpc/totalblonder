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
  # The configuration as written: `settings`, or `configFile` read at evaluation. Everything
  # below (credentials, telemetry, the firewall, the GPU's nodes, TasksMax) is derived from it
  # the same way, whichever of the two gives it.
  written =
    if cfg.configFile != null then builtins.fromTOML (builtins.readFile cfg.configFile) else cfg.settings;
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
  settings = lib.recursiveUpdate telemetry withCredentials;
  # The file the unit runs, checked at build time: `totalblonder --check` refuses whatever the
  # server would refuse about its values, and depends on nothing but the file.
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
  # The control API serves `POST /api/reload` unless the file turns it off.
  controlEnabled = (settings.control.enabled or true) != false;
  # TasksMax: the server's threads (docs/SERVER.md §4: four, one per carrier, one per interface,
  # two per input a program uses), a decoder worker's limit (64 tasks decoding on the GPU, 8 in
  # software) for each group of inputs_per_worker inputs, an H.264 encoder worker per H.264
  # program (16), and 128 for the GPU driver and telemetry.
  # (a program's keys as it inherits them: its own, its carrier's, [defaults])
  defaults = settings.defaults or { };
  programs = lib.concatMap (
    c:
    map (p: {
      live = p ? live_input;
      standby = p ? standby_input || c ? standby_input || defaults ? standby_input;
      codec = p.video.codec or c.video.codec or defaults.video.codec or "mpeg2";
    }) (c.program or [ ])
  ) (settings.carrier or [ ]);
  inputUsers = lib.length (lib.filter (p: p.live) programs) + lib.length (lib.filter (p: p.standby) programs);
  perWorker = settings.tuning.decode.inputs_per_worker or 1;
  workers = (inputUsers + perWorker - 1) / perWorker;
  workerTasks = if (settings.input.decode or "gpu") == "cpu" then 8 else 64;
  h264 = lib.length (lib.filter (p: p.codec == "h264") programs);
  tasksNeeded =
    4
    + lib.length (settings.carrier or [ ])
    + lib.length (settings.output.interface or [ ])
    + 2 * inputUsers
    + workers * workerTasks
    + 16 * h264
    + 128;
  # The GPU's device nodes: NVIDIA's (CUDA, NVDEC), or AMD's (HIP through /dev/kfd, VA-API and
  # HIP through the DRM render nodes).
  vendor =
    if cfg.gpuVendor != null then
      cfg.gpuVendor
    else if (settings.tuning.gpu.kind or "auto") == "hip" then
      "amd"
    else
      "nvidia";
  gpuDevices =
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
    .${vendor};
  # The listeners' ports, for openFirewall: [[input.rtmp]] binds (TCP), [[input.udp]] and
  # [[input.srt]] binds (UDP).
  inputs = settings.input or { };
  portOf = i: lib.toInt (lib.last (lib.splitString ":" i.bind));
  portsOf = kind: map portOf (inputs.${kind} or [ ]);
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
        The configuration, as the TOML file takes it
        (crates/totalblonder/totalblonder.example.toml lists every key). It is checked at
        build time (`totalblonder --check`). Ignored when `configFile` is set. Table versions
        and source ids are kept in the unit's state directory unless `state.file` says
        otherwise.
      '';
    };
    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = ''
        A configuration file to use instead of `settings`. It is read when the system is
        evaluated, and then treated exactly as `settings` would be: the credential, telemetry,
        firewall, GPU and TasksMax derivations, and the build-time check.
      '';
    };
    deviceCredentialsFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        A file with the modulator's Administrator user name and password on two lines (a
        read-only account may follow on lines 3 and 4), passed to the unit as the systemd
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
        the DRM nodes, with the `render` and `video` groups). `null`: AMD when
        `settings.tuning.gpu.kind` is "hip", else NVIDIA (the server itself finds the card
        it has: kind "auto").
      '';
    };
    calibrateBeforeStart = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Before each start, time the GPU kernels that have a choice (the transform kernel's
        thread blocks, the motion kernels' sums) off the air when the
        state file holds no choice for this card, driver, build of the kernels and set of
        formats (`ExecStartPre`: `totalblonder --calibrate --if-missing`; docs/SPEC.md §5.6).
        Such a start then takes 2 to 5 s longer (after a new driver, card or server build);
        every other start asks the GPU runtime for the card's identity first, which costs
        the runtime's initialization (0.07 s on an RX 7900 XTX, HIP). A failed timing never
        stops the start. Off by default: the check is paid at every restart, and without it
        the server runs the kernels measured fastest on the card of its kind (RTX 2000 Ada,
        RX 7900 XTX) and says so (`gpu_transform_blocks_timed 0`). Without this option, time
        it by hand while the server is stopped: `totalblonder --config FILE --calibrate`.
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
        when it decodes on the GPU), by its own limit. Sixteen carriers, eight interfaces and
        twenty-four inputs come to about 500. systemd's default is 15 % of the kernel's
        limit of process ids, which bounds nothing. `null` (the default): derived from the
        configuration (with an H.264 encoder worker of 16 tasks per H.264 program and 128 for
        the driver and telemetry), at least 1024. A value must be at least what the
        configuration needs; an assertion says how much.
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
        Open the firewall for the inputs in `settings`: the TCP port of each `input.rtmp` and
        the UDP port of each `input.udp` and `input.srt` (`input.hls` pulls, and needs none). The control API is never opened: it has no
        authentication.
      '';
    };
    firewallInterfaces = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      example = [ "lan" ];
      description = ''
        With `openFirewall`: the interfaces the input ports are opened on. `null` opens them on
        every interface, and that includes the ones that face the modulator: an `input.udp`
        takes datagrams from any sender, so a machine on those networks could then be an input.
        Name the interfaces the encoders are on.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.tasksMax == null || cfg.tasksMax >= tasksNeeded;
        message = "services.totalblonder.tasksMax = ${toString cfg.tasksMax} is below the ${toString tasksNeeded} tasks the configuration needs (or set it to null)";
      }
    ];
    networking.firewall = lib.mkIf cfg.openFirewall (
      let
        ports = {
          allowedTCPPorts = portsOf "rtmp";
          allowedUDPPorts = portsOf "udp" ++ portsOf "srt";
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
        # The transform kernel's sizes timed off the air when none are kept for this card
        # and build (`-`: a failed timing never keeps the server off the air).
        ExecStartPre = lib.optional cfg.calibrateBeforeStart "-${lib.getExe' cfg.package "totalblonder"} --config ${configPath} --calibrate --if-missing";
        # A reload asks the server through its control API and waits for its report: one the
        # server refuses (a key that needs a restart) or finds invalid fails the reload, so
        # `nixos-rebuild switch` says so, and the server goes on with the plan it had
        # (docs/GUIDE.md, "Reloading the configuration"). Without the control API, SIGHUP,
        # whose outcome is only in the log.
        ExecReload =
          if controlEnabled then
            "${lib.getExe' cfg.package "totalblonder"} --config ${configPath} --reload"
          else
            "${pkgs.coreutils}/bin/kill -HUP $MAINPID";
        Restart = "always";
        RestartSec = 1;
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
        TasksMax = if cfg.tasksMax != null then cfg.tasksMax else lib.max 1024 tasksNeeded;
        MemoryMax = cfg.memoryMax;
        # Hardening.
        NoNewPrivileges = true;
        CapabilityBoundingSet = "";
        AmbientCapabilities = "";
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = true;
        ProtectProc = "invisible";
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
        SupplementaryGroups = lib.optionals (cfg.gpu && vendor == "amd") [
          "render"
          "video"
        ];
      };
      environment =
        # NVIDIA: the kernel image is PTX, which the driver compiles for the card when it is
        # loaded (about 2 s) and keeps in this cache; without a place to keep it (the unit has
        # no home directory) every start would compile again, before the carriers begin.
        lib.optionalAttrs (cfg.gpu && vendor == "nvidia") {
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
