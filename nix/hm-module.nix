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
        mkOx = import ./mk-ox.nix;

        plugins = import ./plugins.nix lib;
        officialPlugins = lib.mapAttrs' (_: plugin: lib.nameValuePair plugin.shortName plugin) plugins;

        defaultPluginPackages = lib.concatLists (
          lib.mapAttrsToList (
            name: plugin: lib.optional cfg.defaultPlugins.${name} selfPkgs.${plugin.package}
          ) officialPlugins
        );

        defaultResourcePackages = lib.genAttrs selfPkgs.ox-resources.packageNames (
          name: "${selfPkgs.ox-resources}/share/ox/packages/${name}"
        );

        bundledResourcePackages =
          lib.optionalAttrs cfg.defaultResources.enable defaultResourcePackages // cfg.resourcePackages;

        finalPackage = mkOx {
          inherit pkgs;
          ox = cfg.package;
          plugins = defaultPluginPackages ++ cfg.plugins;
          resourcePackages = bundledResourcePackages;
          inherit (cfg) extraWrapperArgs;
        };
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
            description = "Core oxide-code package to wrap and install.";
          };

          defaultPlugins = lib.mapAttrs (
            _name: plugin:
            lib.mkOption {
              type = lib.types.bool;
              default = true;
              description = "Whether to bundle `${plugin.package}` on `ox`'s `PATH`: ${plugin.description}.";
            }
          ) officialPlugins;

          plugins = lib.mkOption {
            type = lib.types.listOf lib.types.package;
            default = [ ];
            example = lib.literalExpression "[ pkgs.my-ox-plugin ]";
            description = "Extra plugin packages to add to `ox`'s `PATH`.";
          };

          defaultResources.enable = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = "Whether to bundle the official resource packages on `ox`'s `XDG_DATA_DIRS`.";
          };

          resourcePackages = lib.mkOption {
            type = lib.types.attrsOf lib.types.path;
            default = { };
            example = lib.literalExpression ''
              {
                hakula-languages = "''${inputs.plugins}/plugins/hakula-languages";
              }
            '';
            description = "Extra resource packages to bundle on `ox`'s `XDG_DATA_DIRS` under `share/ox/packages/<name>`.";
          };

          extraWrapperArgs = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [ ];
            description = "Extra arguments passed to `makeWrapper` when wrapping `ox`.";
          };

          finalPackage = lib.mkOption {
            type = lib.types.package;
            readOnly = true;
            default = finalPackage;
            description = "Final wrapped oxide-code package with enabled plugins, resource packages, and wrapper arguments.";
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
          home.packages = [ cfg.finalPackage ];

          xdg.configFile."ox/config.toml" = lib.mkIf (cfg.settings != { }) {
            source = toml.generate "ox-config.toml" cfg.settings;
          };
        };
      }
    )
  ];
}
