# ==================================================================================================
# oxide-code Packages
# ==================================================================================================

{
  pkgs,
  rustPlatform,
  version,
  src,
  externalPluginPackages ? { },
}:
let
  mkPackage =
    {
      pname,
      description,
      buildInputs ? [ ],
    }:
    rustPlatform.buildRustPackage {
      inherit
        pname
        version
        src
        buildInputs
        ;
      cargoLock.lockFile = ../Cargo.lock;
      cargoBuildFlags = [
        "-p"
        pname
      ];
      nativeBuildInputs = pkgs.lib.optionals (buildInputs != [ ]) [ pkgs.pkg-config ];
      # Tests run in CI via cargo test.
      doCheck = false;
      meta = {
        inherit description;
        homepage = "https://github.com/hakulab/oxide-code";
        license = pkgs.lib.licenses.mit;
        mainProgram = pname;
      };
    };

  plugins = import ./plugins.nix pkgs.lib;

  extraBuildInputs = {
    ox-plugin-mcp = [ pkgs.aws-lc ];
    ox-plugin-stats = [ pkgs.sqlite ];
  };

  ox = mkPackage {
    pname = "ox";
    description = "Minimal Rust core AI coding agent harness";
    buildInputs = [
      pkgs.aws-lc
      pkgs.sqlite
    ];
  };

  workspacePlugins = pkgs.lib.filterAttrs (_: plugin: !plugin.external) plugins;

  workspacePluginPackages = pkgs.lib.mapAttrs (
    pname: plugin:
    mkPackage {
      inherit pname;
      inherit (plugin) description;
      buildInputs = extraBuildInputs.${pname} or [ ];
    }
  ) workspacePlugins;

  pluginPackages = workspacePluginPackages // externalPluginPackages;

  ox-resources =
    pkgs.runCommand "ox-resources-${version}"
      {
        meta = {
          description = "Bundled official resource package for oxide-code";
          homepage = "https://github.com/hakulab/oxide-code";
          license = pkgs.lib.licenses.mit;
        };
      }
      ''
        mkdir -p $out/share/ox/packages
        cp -r ${pkgs.lib.cleanSource ../packages/default} $out/share/ox/packages/default
      '';

  runtimeDeps = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.bubblewrap ];

  wrapperArgs = [
    "--prefix PATH : $out/bin"
    "--prefix XDG_DATA_DIRS : $out/share"
  ]
  ++ pkgs.lib.optional (runtimeDeps != [ ]) "--suffix PATH : ${pkgs.lib.makeBinPath runtimeDeps}";

  oxWithPlugins = pkgs.symlinkJoin {
    name = "ox-${version}";
    paths = [
      ox
      ox-resources
    ]
    ++ builtins.attrValues pluginPackages;
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    postBuild = ''
      wrapProgram $out/bin/ox \
        ${pkgs.lib.concatStringsSep " \\\n  " wrapperArgs}
    '';
    meta = ox.meta // {
      description = "oxide-code with bundled official plugins and resources";
    };
  };
in
{
  default = oxWithPlugins;
  inherit ox ox-resources;
}
// pluginPackages
