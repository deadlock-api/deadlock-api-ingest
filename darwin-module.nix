# nix-darwin module: runs the watcher as a launch agent of `system.primaryUser`, the user
# whose Steam it reads. Memory reading and self-update don't exist on macOS.
{ config, lib, ... }:

let
  cfg = config.services.deadlock-api-ingest;
in
{
  options.services.deadlock-api-ingest = {
    enable = lib.mkEnableOption "Deadlock API Ingest service";

    package = lib.mkOption {
      type = lib.types.package;
      defaultText = lib.literalExpression "deadlock-api-ingest.packages.\${system}.default";
      description = "The deadlock-api-ingest package to use";
    };

    gc = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Ask Steam's Game Coordinator for missing match salts while Deadlock is closed,
        using the saved Steam sessions on this Mac (see the README).
      '';
    };

    steamAccounts = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "my_login_name" ];
      description = ''
        Only use these Steam accounts (login name, 64-bit Steam ID or account id) for Game
        Coordinator requests; other accounts' saved sessions are not read. Empty means every
        account on the Mac with a saved session (`--steam-account`).
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    # `deadlock-api-ingest --gui` and `--own-matches`, and the status window app.
    environment.systemPackages = [ cfg.package ];

    launchd.user.agents.deadlock-api-ingest = {
      serviceConfig = {
        # The label install-macos.sh and the status window use, so the window finds this agent.
        Label = "com.deadlock-api.deadlock-api-ingest";
        ProgramArguments = [
          "${cfg.package}/bin/deadlock-api-ingest"
        ] ++ lib.optional (!cfg.gc) "--no-gc"
          # The CLI rejects --steam-account next to --no-gc.
          ++ lib.optionals cfg.gc (lib.concatMap (account: [ "--steam-account" account ]) cfg.steamAccounts);
        RunAtLoad = true;
        # Restarted when it fails, not after a clean exit (e.g. when another copy already runs).
        KeepAlive.SuccessfulExit = false;
        ThrottleInterval = 10;
      };
      managedBy = "services.deadlock-api-ingest.enable";
    };
  };
}
