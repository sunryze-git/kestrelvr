self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib)
    literalExpression
    mkEnableOption
    mkIf
    mkOption
    types
    ;
  cfg = config.services.kestrelvr;
  manifest = "share/openxr/1/openxr_kestrel.json";

  settingValue = value: if lib.isBool value then (if value then "on" else "off") else toString value;
  declaredSettings = lib.filterAttrs (_: value: value != null) cfg.settings;
  applySettings = pkgs.writeShellScript "kestrel-server-settings" (
    "set -e\n"
    + lib.concatStrings (
      lib.mapAttrsToList (key: value: ''
        ${lib.getExe cfg.package} config set ${
          lib.escapeShellArgs [
            key
            (settingValue value)
          ]
        }
      '') declaredSettings
    )
  );

  tcpPort =
    if cfg.settings.listen == null then
      9770
    else
      lib.toInt (lib.last (lib.splitString ":" cfg.settings.listen));
  udpPort = cfg.settings.udp-port;
in
{
  options.services.kestrelvr = {
    enable = mkEnableOption "KestrelVR, which streams OpenXR and OpenVR games to a standalone VR headset";

    package = mkOption {
      type = types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = literalExpression "kestrelvr.packages.\${pkgs.stdenv.hostPlatform.system}.default";
      description = "The KestrelVR package.";
    };

    autoStart = mkOption {
      type = types.bool;
      default = true;
      description = "Whether to start `kestrel-server` with each login.";
    };

    openFirewall = mkEnableOption ''
      the ports headsets connect to: TCP for the `listen` setting, UDP for `udp-port`, and UDP 5353
      for mDNS unless `advertise` is false
    '';

    defaultRuntime = mkEnableOption ''
      KestrelVR as the system's default OpenXR runtime, in `/etc/xdg/openxr/1/active_runtime.json`.
      A user-level `~/.config/openxr/1/active_runtime.json` still takes precedence; `kestrel runtime
      make-default` and WiVRn's server write that file
    '';

    steam.importOXRRuntimes = mkEnableOption ''
      Steam's container finding the host's OpenXR runtime, by setting
      `PRESSURE_VESSEL_IMPORT_OPENXR_1_RUNTIMES` for the session. It takes effect at the next login
    '';

    settings = mkOption {
      description = ''
        Settings of `kestrel config`, applied with `kestrel config set` each time `kestrel-server`
        starts. A changed value takes effect at the next start of the service. Settings left out or
        null keep the value set with `kestrel config` or the dashboard. Booleans become `on` and
        `off`.
      '';
      default = { };
      example = literalExpression ''
        {
          name = "Desk";
          advertise = true;
          finger-tracking = true;
        }
      '';
      type = types.submodule {
        freeformType = types.attrsOf (
          types.nullOr (
            types.oneOf [
              types.bool
              types.int
              types.str
            ]
          )
        );
        options = {
          listen = mkOption {
            type = types.nullOr types.str;
            default = null;
            example = "0.0.0.0:9770";
            description = "TCP address headsets connect to. Null leaves it at the server's value, 0.0.0.0:9770 by default.";
          };
          udp-port = mkOption {
            type = types.nullOr types.port;
            default = 9771;
            description = ''
              UDP port of the stream. The server's own default, 0, picks a free port for each session,
              which a firewall cannot allow in.
            '';
          };
          advertise = mkOption {
            type = types.nullOr types.bool;
            default = null;
            description = "Whether to advertise the PC to headsets over mDNS.";
          };
        };
      };
    };
  };

  config = mkIf cfg.enable {
    assertions = [
      {
        assertion = !cfg.openFirewall || (udpPort != null && udpPort != 0);
        message = "services.kestrelvr.openFirewall needs a fixed services.kestrelvr.settings.udp-port; with 0 or null each session can pick a new port.";
      }
    ];

    environment.systemPackages = [ cfg.package ];
    environment.pathsToLink = [ "/share/openxr" ];
    environment.sessionVariables = mkIf cfg.steam.importOXRRuntimes {
      PRESSURE_VESSEL_IMPORT_OPENXR_1_RUNTIMES = "1";
    };
    environment.etc."xdg/openxr/1/active_runtime.json" = mkIf cfg.defaultRuntime {
      source = "${cfg.package}/${manifest}";
    };

    systemd.packages = [ cfg.package ];
    systemd.user.services.kestrel-server = {
      wantedBy = mkIf cfg.autoStart [ "default.target" ];
      unitConfig.ConditionUser = "!@system";
      # `kestrel runtime make-default` links to this path. The store path it resolves to changes
      # with each upgrade of the package.
      environment.KESTREL_RUNTIME_MANIFEST = "/run/current-system/sw/${manifest}";
      serviceConfig.ExecStartPost = mkIf (declaredSettings != { }) [ "${applySettings}" ];
    };

    networking.firewall = mkIf cfg.openFirewall {
      allowedTCPPorts = [ tcpPort ];
      allowedUDPPorts = [ udpPort ] ++ lib.optional (cfg.settings.advertise != false) 5353;
    };
  };
}
