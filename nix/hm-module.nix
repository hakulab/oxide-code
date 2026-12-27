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

        plugins = import ./plugins.nix lib;
        officialPlugins = lib.mapAttrs' (_: plugin: lib.nameValuePair plugin.shortName plugin) plugins;

        defaultPluginPackages = lib.concatLists (
          lib.mapAttrsToList (
            name: plugin: lib.optional cfg.defaultPlugins.${name} selfPkgs.${plugin.package}
          ) officialPlugins
        );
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

          defaultPlugins = lib.mapAttrs (
            _name: plugin:
            lib.mkOption {
              type = lib.types.bool;
              default = true;
              description = "Whether to install `${plugin.package}`: ${plugin.description}.";
            }
          ) officialPlugins;

          defaultResources.enable = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = "Whether to install the bundled resource packages into `$XDG_DATA_HOME/ox/packages/`.";
          };

          resourcePackages = lib.mkOption {
            type = lib.types.attrsOf lib.types.path;
            default = { };
            example = lib.literalExpression ''
              {
                rust = "''${inputs.plugins}/plugins/rust";
              }
            '';
            description = "Extra resource packages to link into `$XDG_DATA_HOME/ox/packages/<name>`.";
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

          xdg.dataFile =
            lib.optionalAttrs cfg.defaultResources.enable (
              lib.listToAttrs (
                map
                  (name: {
                    name = "ox/packages/${name}";
                    value = {
                      source = "${selfPkgs.ox-resources}/share/ox/packages/${name}";
                      recursive = true;
                    };
                  })
                  [
                    "default"
                    "essentials"
                  ]
              )
            )
            // lib.mapAttrs' (
              name: source:
              lib.nameValuePair "ox/packages/${name}" {
                inherit source;
                recursive = true;
              }
            ) cfg.resourcePackages;
        };
      }
    )
  ];
}
