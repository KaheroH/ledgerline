# NixOS module: a timer that runs `ledgerline sync` as one user, so the TUI (run by that user,
# locally or over ssh) always opens on fresh data. The database and access URL stay in the
# user's XDG directories unless overridden.
self:
{ config, lib, pkgs, ... }:
let
  cfg = config.services.ledgerline;
in
{
  options.services.ledgerline = {
    enable = lib.mkEnableOption "ledgerline SimpleFIN sync timer";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "ledgerline.packages.\${system}.default";
      description = "The ledgerline package; also added to the user's PATH.";
    };

    user = lib.mkOption {
      type = lib.types.str;
      description = "User whose database is synced and who runs the TUI.";
    };

    schedule = lib.mkOption {
      type = lib.types.str;
      default = "*-*-* 06:00:00";
      description = "systemd OnCalendar expression for the sync.";
    };

    accessUrlFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = "/run/secrets/ledgerline-access-url";
      description = ''
        File holding the SimpleFIN access URL (for example a sops-nix secret owned by the user).
        null means the file `ledgerline claim` writes: ~/.config/ledgerline/access-url.
        The TUI's sync key reads the same variable, so set it in the user's session too if used.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    users.users.${cfg.user}.packages = [ cfg.package ];
    environment.sessionVariables = lib.mkIf (cfg.accessUrlFile != null) {
      LEDGERLINE_ACCESS_URL_FILE = toString cfg.accessUrlFile;
    };

    systemd.services.ledgerline-sync = {
      description = "Sync bank transactions into ledgerline";
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      environment = lib.optionalAttrs (cfg.accessUrlFile != null) {
        LEDGERLINE_ACCESS_URL_FILE = toString cfg.accessUrlFile;
      };
      serviceConfig = {
        Type = "oneshot";
        User = cfg.user;
        ExecStart = "${lib.getExe cfg.package} sync";
        # Runs as the user so the database and logs land in their XDG dirs; nothing else needed.
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectSystem = "strict";
        ReadWritePaths = [ "/home/${cfg.user}" ];
        ProtectKernelTunables = true;
        ProtectControlGroups = true;
        RestrictSUIDSGID = true;
      };
    };

    systemd.timers.ledgerline-sync = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.schedule;
        Persistent = true;
        RandomizedDelaySec = "15m";
      };
    };
  };
}
