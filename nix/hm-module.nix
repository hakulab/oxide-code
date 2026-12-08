# ==================================================================================================
# oxide-code Home Manager Module
# ==================================================================================================

self: {
  _class = "homeManager";
  key = "oxide-code-home-manager-module";
  imports = [
    (
      {
        config,
        lib,
        pkgs,
        ...
      }:
      let
        cfg = config.programs.oxide-code;
        selfPkgs = self.packages.${pkgs.stdenv.hostPlatform.system};
        toml = pkgs.formats.toml { };

        defaultPluginPackages =
          lib.optional cfg.defaultPlugins.compaction selfPkgs.ox-plugin-compaction
          ++ lib.optional cfg.defaultPlugins.mcp selfPkgs.ox-plugin-mcp
          ++ lib.optional cfg.defaultPlugins.stats selfPkgs.ox-plugin-stats
          ++ lib.optional cfg.defaultPlugins.statusline selfPkgs.ox-plugin-statusline;
      in
      {
        # ------------------------------------------------------------------------------------------
        # Options
        # ------------------------------------------------------------------------------------------
        options.programs.oxide-code = {
          enable = lib.mkEnableOption "oxide-code (ox)";

          package = lib.mkOption {
            type = lib.types.package;
            default = selfPkgs.ox;
            defaultText = lib.literalExpression "inputs.oxide-code.packages.\${pkgs.stdenv.hostPlatform.system}.ox";
            description = "The oxide-code package to install.";
          };

          defaultPlugins = {
            compaction = lib.mkOption {
              type = lib.types.bool;
              default = true;
              description = "Whether to install the official compaction plugin (`ox-plugin-compaction`).";
            };

            mcp = lib.mkOption {
              type = lib.types.bool;
              default = true;
              description = "Whether to install the official MCP bridge plugin (`ox-plugin-mcp`).";
            };

            stats = lib.mkOption {
              type = lib.types.bool;
              default = true;
              description = "Whether to install the official usage statistics plugin (`ox-plugin-stats`).";
            };

            statusline = lib.mkOption {
              type = lib.types.bool;
              default = true;
              description = "Whether to install the official statusline plugin (`ox-plugin-statusline`).";
            };
          };

          plugins = lib.mkOption {
            type = lib.types.listOf lib.types.package;
            default = [ ];
            example = lib.literalExpression "[ pkgs.my-ox-plugin ]";
            description = "Extra plugin packages to install alongside oxide-code.";
          };

          settings = lib.mkOption {
            inherit (toml) type;
            default = { };
            example = lib.literalExpression ''
              {
                default_model = "gemini-4-neon";
                providers.google.wire = "google";
                models.gemini-4-neon = {
                  provider = "google";
                  model = "gemini-4-neon";
                };
              }
            '';
            description = "Configuration written to `$XDG_CONFIG_HOME/ox/config.toml`.";
          };
        };

        # ------------------------------------------------------------------------------------------
        # Config
        # ------------------------------------------------------------------------------------------
        config = lib.mkIf cfg.enable {
          home.packages = [ cfg.package ] ++ defaultPluginPackages ++ cfg.plugins;

          xdg.configFile."ox/config.toml" = lib.mkIf (cfg.settings != { }) {
            source = toml.generate "ox-config.toml" cfg.settings;
          };
        };
      }
    )
  ];
}
