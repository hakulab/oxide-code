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

  ox = mkPackage {
    pname = "ox";
    description = "Minimal Rust core AI coding agent harness";
    buildInputs = [
      pkgs.aws-lc
      pkgs.sqlite
    ];
  };

  ox-plugin-compaction = mkPackage {
    pname = "ox-plugin-compaction";
    description = "Conversation compaction plugin for oxide-code";
  };

  ox-plugin-mcp = mkPackage {
    pname = "ox-plugin-mcp";
    description = "MCP bridge plugin for oxide-code";
    buildInputs = [ pkgs.aws-lc ];
  };

  ox-plugin-stats = mkPackage {
    pname = "ox-plugin-stats";
    description = "Usage statistics (/stats) plugin for oxide-code";
    buildInputs = [ pkgs.sqlite ];
  };

  ox-plugin-statusline = mkPackage {
    pname = "ox-plugin-statusline";
    description = "Bundled statusline renderer plugin for oxide-code";
  };

  oxWithPlugins = pkgs.symlinkJoin {
    name = "ox-${version}";
    paths = [
      ox
      ox-plugin-compaction
      ox-plugin-mcp
      ox-plugin-stats
      ox-plugin-statusline
    ];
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
  inherit
    ox
    ox-plugin-compaction
    ox-plugin-mcp
    ox-plugin-stats
    ox-plugin-statusline
    ;
}
