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

  workspacePlugins = pkgs.lib.filterAttrs (_: plugin: !(plugin.external or false)) plugins;

  workspacePluginPackages = pkgs.lib.mapAttrs (
    pname: plugin:
    mkPackage {
      inherit pname;
      inherit (plugin) description;
      buildInputs = extraBuildInputs.${pname} or [ ];
    }
  ) workspacePlugins;

  pluginPackages = workspacePluginPackages // externalPluginPackages;

  ox-skills =
    pkgs.runCommand "ox-skills-${version}"
      {
        meta = {
          description = "Bundled official skills for oxide-code";
          homepage = "https://github.com/hakulab/oxide-code";
          license = pkgs.lib.licenses.mit;
        };
      }
      ''
        mkdir -p $out/share/ox
        cp -r ${pkgs.lib.cleanSource ../skills} $out/share/ox/skills
      '';

  oxWithPlugins = pkgs.symlinkJoin {
    name = "ox-${version}";
    paths = [
      ox
      ox-skills
    ]
    ++ builtins.attrValues pluginPackages;
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    postBuild = ''
      wrapProgram $out/bin/ox \
        --prefix PATH : $out/bin \
        --prefix XDG_DATA_DIRS : $out/share
    '';
    meta = ox.meta // {
      description = "oxide-code with bundled official plugins and skills";
    };
  };
in
{
  default = oxWithPlugins;
  inherit ox ox-skills;
}
// pluginPackages
