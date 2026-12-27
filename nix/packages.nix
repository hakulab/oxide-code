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
      nativeBuildInputs ? [ ],
      postFixup ? "",
    }:
    rustPlatform.buildRustPackage {
      inherit
        pname
        version
        src
        buildInputs
        postFixup
        ;
      cargoLock.lockFile = ../Cargo.lock;
      cargoBuildFlags = [
        "-p"
        pname
      ];
      nativeBuildInputs =
        pkgs.lib.optionals (buildInputs != [ ]) [ pkgs.pkg-config ] ++ nativeBuildInputs;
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
    ox-plugin-auth-openai = [ pkgs.aws-lc ];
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
    nativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
      pkgs.makeBinaryWrapper
    ];
    postFixup = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
      wrapProgram $out/bin/ox --suffix PATH : ${pkgs.lib.makeBinPath [ pkgs.bubblewrap ]}
    '';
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
        --prefix PATH : $out/bin \
        --prefix XDG_DATA_DIRS : $out/share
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
