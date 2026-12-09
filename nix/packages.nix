# ==================================================================================================
# oxide-code Packages
# ==================================================================================================

{
  pkgs,
  rustPlatform,
  version,
  src,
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

  pluginPackages = pkgs.lib.mapAttrs (
    pname: plugin:
    mkPackage {
      inherit pname;
      inherit (plugin) description;
      buildInputs = extraBuildInputs.${pname} or [ ];
    }
  ) plugins;

  oxWithPlugins = pkgs.symlinkJoin {
    name = "ox-${version}";
    paths = [ ox ] ++ builtins.attrValues pluginPackages;
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    postBuild = ''
      wrapProgram $out/bin/ox --prefix PATH : $out/bin
    '';
    meta = ox.meta // {
      description = "oxide-code with bundled official plugins";
    };
  };
in
{
  default = oxWithPlugins;
  inherit ox;
}
// pluginPackages
