# ==================================================================================================
# oxide-code Home Manager Module
# ==================================================================================================

self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.oxide-code;
  toml = pkgs.formats.toml { };
in
{
  # ------------------------------------------------------------------------------------------------
  # Options
  # ------------------------------------------------------------------------------------------------
  options.programs.oxide-code = {
    enable = lib.mkEnableOption "oxide-code (ox)";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.ox;
      defaultText = lib.literalExpression "inputs.oxide-code.packages.\${pkgs.stdenv.hostPlatform.system}.ox";
      description = "The oxide-code package to install.";
    };

    plugins = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
      example = lib.literalExpression "[ pkgs.ox-plugin-mcp ]";
      description = "Extra plugin packages to install alongside oxide-code.";
    };

    settings = lib.mkOption {
      inherit (toml) type;
      default = { };
      example = lib.literalExpression ''
        {
          default_model = "gemini-4-neon";
          providers.google.kind = "google";
          models.gemini-4-neon = {
            provider = "google";
            model = "gemini-4-neon";
          };
        }
      '';
      description = "Configuration written to `$XDG_CONFIG_HOME/ox/config.toml`.";
    };
  };

  # ------------------------------------------------------------------------------------------------
  # Config
  # ------------------------------------------------------------------------------------------------
  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ] ++ cfg.plugins;

    xdg.configFile."ox/config.toml" = lib.mkIf (cfg.settings != { }) {
      source = toml.generate "ox-config.toml" cfg.settings;
    };
  };
}
